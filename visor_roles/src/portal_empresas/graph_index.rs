//! Ultra-fast Structure-of-Arrays (SoA) company directory + CSR ownership graph.
//!
//! Designed for 1.7M+ Chilean companies and 232K+ ownership edges:
//! - Contiguous flat byte arenas (`name_arena`, `display_arena`) — zero per-row heap allocs.
//! - Bitmask filtering on `region_id` / `rubro_id` / `flags` before inspecting text bytes.
//! - Nodes pre-sorted by `(tramo_ventas DESC, n_trabajadores DESC, degree DESC, rut_num ASC)`
//!   so parallel chunk scans yield top-relevance results with zero global sorting.
//! - `rut_sorted` binary search (`O(log N)`) for exact and prefix RUT queries.
//! - Bidirectional CSR adjacency (`in_*` = socios, `out_*` = participaciones) in `O(degree)`.
//! - Versioned binary cache (`PCHG` v1) validated against SQLite size & mtime.

use crate::portal_empresas::models::{
    compute_dv, fix_utf8_mojibake, format_rut_u32, normalize_ascii_upper, SearchFilter,
};
use rusqlite::{Connection, OpenFlags};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

#[allow(dead_code)]
pub const DEFAULT_CACHE_PATH: &str = "data/portal_chile_graph.bin";
pub const CACHE_MAGIC: [u8; 4] = *b"PCHG";
pub const CACHE_VERSION: u32 = 1;

pub const FLAG_COMPANY: u8 = 1 << 0;
pub const FLAG_VIGENTE: u8 = 1 << 1;
pub const FLAG_HAS_SOCIOS: u8 = 1 << 2;
pub const FLAG_HAS_PARTICIPACIONES: u8 = 1 << 3;
pub const FLAG_HAS_EDGES: u8 = FLAG_HAS_SOCIOS | FLAG_HAS_PARTICIPACIONES;

pub const PCT_NONE: u16 = u16::MAX;
pub const NO_REGION: u8 = u8::MAX;
pub const NO_RUBRO: u8 = u8::MAX;
pub const NO_COMUNA: u16 = u16::MAX;

#[derive(Debug, Clone)]
pub struct GraphIndex {
    // Metadata dictionaries
    pub regions: Vec<String>,
    pub rubros: Vec<String>,
    pub comunas: Vec<String>,

    // Contiguous UTF-8 / ASCII arenas (length = node_count + 1 for offsets)
    pub name_arena: Vec<u8>,
    pub name_offsets: Vec<u32>,
    pub display_arena: Vec<u8>,
    pub display_offsets: Vec<u32>,

    // SoA node attributes (length = node_count)
    pub rut_num: Vec<u32>,
    pub dv: Vec<u8>,
    pub ultimo_anio: Vec<u16>,
    pub tramo_ventas: Vec<u8>,
    pub tramo_capital: Vec<u8>,
    pub n_trabajadores: Vec<u32>,
    pub region_id: Vec<u8>,
    pub rubro_id: Vec<u8>,
    pub comuna_id: Vec<u16>,
    pub flags: Vec<u8>,

    // Sorted (rut_num, node_id) for O(log N) exact/prefix RUT lookup
    pub rut_sorted: Vec<(u32, u32)>,

    // Incoming CSR: socios / dueños de un nodo (socio -> sociedad)
    pub in_offsets: Vec<u32>,
    pub in_neighbors: Vec<u32>,
    pub in_pct_x100: Vec<u16>,

    // Outgoing CSR: empresas donde este nodo figura como socio
    pub out_offsets: Vec<u32>,
    pub out_neighbors: Vec<u32>,
    pub out_pct_x100: Vec<u16>,

    // Quick-access connected hub companies for one-click exploration
    pub sample_hubs: Vec<u32>,
}

impl GraphIndex {
    #[inline]
    pub fn node_count(&self) -> usize {
        self.rut_num.len()
    }

    #[inline]
    pub fn edge_count(&self) -> usize {
        self.in_neighbors.len()
    }

    #[inline]
    pub fn display_name(&self, id: u32) -> &str {
        let i = id as usize;
        let start = self.display_offsets.get(i).copied().unwrap_or(0) as usize;
        let end = self.display_offsets.get(i + 1).copied().unwrap_or(0) as usize;
        self.display_arena
            .get(start..end)
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
    }

    #[allow(dead_code)]
    #[inline]
    pub fn norm_name(&self, id: u32) -> &[u8] {
        let i = id as usize;
        let start = self.name_offsets.get(i).copied().unwrap_or(0) as usize;
        let end = self.name_offsets.get(i + 1).copied().unwrap_or(0) as usize;
        self.name_arena.get(start..end).unwrap_or(&[])
    }

    #[inline]
    pub fn rut_formatted(&self, id: u32) -> String {
        let i = id as usize;
        let rut = self.rut_num.get(i).copied().unwrap_or(0);
        let dv = self.dv.get(i).copied().unwrap_or(0);
        format_rut_u32(rut, dv)
    }

    #[allow(dead_code)]
    #[inline]
    pub fn region_name(&self, id: u32) -> &str {
        let rid = self.region_id.get(id as usize).copied().unwrap_or(NO_REGION);
        if rid == NO_REGION {
            ""
        } else {
            self.regions.get(rid as usize).map(|s| s.as_str()).unwrap_or("")
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub fn rubro_name(&self, id: u32) -> &str {
        let rid = self.rubro_id.get(id as usize).copied().unwrap_or(NO_RUBRO);
        if rid == NO_RUBRO {
            ""
        } else {
            self.rubros.get(rid as usize).map(|s| s.as_str()).unwrap_or("")
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub fn comuna_name(&self, id: u32) -> &str {
        let cid = self.comuna_id.get(id as usize).copied().unwrap_or(NO_COMUNA);
        if cid == NO_COMUNA {
            ""
        } else {
            self.comunas.get(cid as usize).map(|s| s.as_str()).unwrap_or("")
        }
    }

    #[inline]
    pub fn is_company(&self, id: u32) -> bool {
        self.flags.get(id as usize).copied().unwrap_or(0) & FLAG_COMPANY != 0
    }

    #[inline]
    pub fn is_vigente(&self, id: u32) -> bool {
        self.flags.get(id as usize).copied().unwrap_or(0) & FLAG_VIGENTE != 0
    }

    #[inline]
    pub fn in_degree(&self, id: u32) -> usize {
        let i = id as usize;
        if i + 1 >= self.in_offsets.len() {
            return 0;
        }
        (self.in_offsets[i + 1] - self.in_offsets[i]) as usize
    }

    #[inline]
    pub fn out_degree(&self, id: u32) -> usize {
        let i = id as usize;
        if i + 1 >= self.out_offsets.len() {
            return 0;
        }
        (self.out_offsets[i + 1] - self.out_offsets[i]) as usize
    }

    #[inline]
    pub fn degree(&self, id: u32) -> usize {
        self.in_degree(id) + self.out_degree(id)
    }

    /// Iterate direct owners/partners (socios) of `id` in `O(degree)`.
    pub fn socios(&self, id: u32) -> impl Iterator<Item = (u32, Option<f32>)> + '_ {
        let i = id as usize;
        let (start, end) = if i + 1 < self.in_offsets.len() {
            (self.in_offsets[i] as usize, self.in_offsets[i + 1] as usize)
        } else {
            (0, 0)
        };
        self.in_neighbors[start..end]
            .iter()
            .zip(self.in_pct_x100[start..end].iter())
            .map(|(&n, &p)| (n, decode_pct(p)))
    }

    /// Iterate companies where `id` participates as owner/partner in `O(degree)`.
    pub fn participaciones(&self, id: u32) -> impl Iterator<Item = (u32, Option<f32>)> + '_ {
        let i = id as usize;
        let (start, end) = if i + 1 < self.out_offsets.len() {
            (self.out_offsets[i] as usize, self.out_offsets[i + 1] as usize)
        } else {
            (0, 0)
        };
        self.out_neighbors[start..end]
            .iter()
            .zip(self.out_pct_x100[start..end].iter())
            .map(|(&n, &p)| (n, decode_pct(p)))
    }

    /// O(log N) lookup by numeric RUT.
    pub fn find_by_rut(&self, rut: u32) -> Option<u32> {
        let pos = self.rut_sorted.binary_search_by_key(&rut, |&(r, _)| r).ok()?;
        self.rut_sorted.get(pos).map(|&(_, id)| id)
    }

    /// High-speed reactive search returning `(top_node_ids, total_matches)`.
    ///
    /// - Numeric RUT queries use binary search over `rut_sorted` (`O(log N)`).
    /// - Text queries pre-filter using single-cycle bitmasks and scan flat arenas in parallel
    ///   using `std::thread::scope`, checking `cancel` cooperatively.
    pub fn search(&self, filter: &SearchFilter, cancel: &AtomicBool) -> (Vec<u32>, usize) {
        let n = self.node_count();
        if n == 0 || filter.limit == 0 || cancel.load(Ordering::Relaxed) {
            return (Vec::new(), 0);
        }

        let q = filter.query.trim();
        let mut digits_buf = Vec::with_capacity(12);
        let mut is_rut_query = !q.is_empty();
        for ch in q.chars() {
            if ch.is_ascii_digit() {
                digits_buf.push(ch as u8);
            } else if ch == '.' || ch == '-' || ch == ' ' || ch == 'k' || ch == 'K' {
                // ignore separators / DV
            } else {
                is_rut_query = false;
                break;
            }
        }
        // Strip DV if user typed hyphen (e.g. `76019328-3` -> `76019328`)
        if is_rut_query {
            if let Some((left, _)) = q.split_once('-') {
                digits_buf.clear();
                for ch in left.chars() {
                    if ch.is_ascii_digit() {
                        digits_buf.push(ch as u8);
                    }
                }
            }
        }

        if is_rut_query && digits_buf.len() >= 2 {
            return self.search_rut_prefix(&digits_buf, filter, cancel);
        }

        // Empty query: instant linear slice from pre-sorted relevance order
        if q.is_empty() {
            let mut hits = Vec::with_capacity(filter.limit.min(256));
            let mut total = 0usize;
            for id in 0..n {
                if (id & 4095) == 0 && cancel.load(Ordering::Relaxed) {
                    return (Vec::new(), 0);
                }
                if self.matches_filters(id, filter) {
                    total += 1;
                    if hits.len() < filter.limit {
                        hits.push(id as u32);
                    }
                    // For empty query we don't need exact millions count past cap
                    if total >= 25_000 && hits.len() >= filter.limit {
                        break;
                    }
                }
            }
            return (hits, total);
        }

        // Normalize text query into uppercase ASCII token byte slices
        // Sort longest-first so the most selective token rejects non-matches immediately
        let norm_q = normalize_ascii_upper(q);
        let mut tokens: Vec<&[u8]> = norm_q
            .split_ascii_whitespace()
            .filter(|t| !t.is_empty())
            .map(|s| s.as_bytes())
            .collect();
        tokens.sort_unstable_by(|a, b| b.len().cmp(&a.len()));

        if tokens.is_empty() {
            return (Vec::new(), 0);
        }

        // Parallel scan across CPU cores via `std::thread::scope`
        let n_threads = std::thread::available_parallelism()
            .map(|p| p.get().clamp(1, 8))
            .unwrap_or(4);
        let chunk_size = (n + n_threads - 1) / n_threads;

        let partials: Vec<(Vec<u32>, usize)> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(n_threads);
            for t_idx in 0..n_threads {
                let start = t_idx * chunk_size;
                if start >= n {
                    break;
                }
                let end = (start + chunk_size).min(n);
                let tokens_ref = &tokens;
                handles.push(scope.spawn(move || {
                    let mut local_hits = Vec::with_capacity(filter.limit.min(64));
                    let mut local_total = 0usize;
                    let first_tok = tokens_ref[0];
                    for id in start..end {
                        if (id & 4095) == 0 && cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        if !self.matches_filters(id, filter) {
                            continue;
                        }
                        let hay_start = self.name_offsets[id] as usize;
                        let hay_end = self.name_offsets[id + 1] as usize;
                        let hay = &self.name_arena[hay_start..hay_end];
                        if !contains_subslice(hay, first_tok) {
                            continue;
                        }
                        let mut ok = true;
                        for &tok in &tokens_ref[1..] {
                            if !contains_subslice(hay, tok) {
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            local_total += 1;
                            if local_hits.len() < filter.limit {
                                local_hits.push(id as u32);
                            }
                        }
                    }
                    (local_hits, local_total)
                }));
            }
            handles
                .into_iter()
                .filter_map(|h| h.join().ok())
                .collect()
        });

        if cancel.load(Ordering::Relaxed) {
            return (Vec::new(), 0);
        }

        // Chunks are already in ascending `node_id` order (pre-sorted by relevance!)
        let mut hits = Vec::with_capacity(filter.limit.min(256));
        let mut total = 0usize;
        for (local_hits, local_total) in partials {
            total += local_total;
            let remain = filter.limit.saturating_sub(hits.len());
            if remain > 0 {
                hits.extend(local_hits.into_iter().take(remain));
            }
        }
        (hits, total)
    }

    fn search_rut_prefix(
        &self,
        digits: &[u8],
        filter: &SearchFilter,
        cancel: &AtomicBool,
    ) -> (Vec<u32>, usize) {
        let Ok(prefix_str) = std::str::from_utf8(digits) else {
            return (Vec::new(), 0);
        };
        let Ok(prefix_val) = prefix_str.parse::<u32>() else {
            return (Vec::new(), 0);
        };

        let cap = filter.limit.max(1);
        // Max-heap acotado a `cap` elementos: conserva los `node_id` más bajos (= mayor relevancia) en O(1) RAM
        let mut top_heap: std::collections::BinaryHeap<u32> =
            std::collections::BinaryHeap::with_capacity(cap + 1);
        let mut total = 0usize;
        let mut seen_exact: Option<u32> = None;

        let mut push_hit = |id: u32| {
            total += 1;
            if top_heap.len() < cap {
                top_heap.push(id);
            } else if let Some(&worst) = top_heap.peek() {
                if id < worst {
                    top_heap.pop();
                    top_heap.push(id);
                }
            }
        };

        // 1. Exact match via O(log N) binary search
        if let Ok(pos) = self.rut_sorted.binary_search_by_key(&prefix_val, |&(r, _)| r) {
            let id = self.rut_sorted[pos].1;
            if self.matches_filters(id as usize, filter) {
                seen_exact = Some(id);
                push_hit(id);
            }
        }

        // 2. Prefix numeric ranges (e.g. 76019 -> [760190..760200], [7601900..7602000], ...)
        let mut lo = prefix_val.saturating_mul(10);
        let mut hi = prefix_val.saturating_add(1).saturating_mul(10);
        for _ in 0..7 {
            if cancel.load(Ordering::Relaxed) {
                return (Vec::new(), 0);
            }
            if lo == 0 || lo > 999_999_999 {
                break;
            }
            let start_idx = self.rut_sorted.partition_point(|&(r, _)| r < lo);
            let end_idx = self.rut_sorted.partition_point(|&(r, _)| r < hi);
            for (step, &(_, id)) in self.rut_sorted[start_idx..end_idx].iter().enumerate() {
                if (step & 4095) == 0 && cancel.load(Ordering::Relaxed) {
                    return (Vec::new(), 0);
                }
                if Some(id) != seen_exact && self.matches_filters(id as usize, filter) {
                    push_hit(id);
                }
            }
            match (lo.checked_mul(10), hi.checked_mul(10)) {
                (Some(nlo), Some(nhi)) => {
                    lo = nlo;
                    hi = nhi;
                }
                _ => break,
            }
        }

        let matched = top_heap.into_sorted_vec();
        (matched, total)
    }

    #[inline]
    fn matches_filters(&self, id: usize, filter: &SearchFilter) -> bool {
        let f = self.flags[id];
        if filter.only_with_edges && (f & FLAG_HAS_EDGES) == 0 {
            return false;
        }
        if filter.only_vigente && (f & FLAG_VIGENTE) == 0 {
            return false;
        }
        if self.tramo_ventas[id] < filter.min_tramo {
            return false;
        }
        if filter.region_mask != 0 {
            let rid = self.region_id[id];
            if rid >= 32 || (filter.region_mask & (1u32 << rid)) == 0 {
                return false;
            }
        }
        if filter.rubro_mask != 0 {
            let rid = self.rubro_id[id];
            if rid >= 32 || (filter.rubro_mask & (1u32 << rid)) == 0 {
                return false;
            }
        }
        if filter.has_any_comuna() {
            let cid = self.comuna_id[id] as usize;
            if !filter.has_comuna(cid) {
                return false;
            }
        }
        true
    }

    /// Construye `GraphIndex` desde `portal_chile.db` en una sola pasada con cero `String` por fila.
    pub fn build_from_sqlite(
        db_path: &Path,
        mut progress: impl FnMut(&str, f32),
    ) -> Result<Self, String> {
        use rusqlite::types::ValueRef;

        progress("Abriendo base local de empresas...", 0.05);
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("No se pudo abrir la base de empresas: {}", e))?;

        let _ = conn.execute_batch(
            "PRAGMA mmap_size = 536870912; PRAGMA cache_size = -128000; PRAGMA temp_store = MEMORY;",
        );

        #[derive(Clone, Copy)]
        struct RawNode {
            rut: u32,
            dv: u8,
            disp_off: u32,
            disp_len: u16,
            norm_off: u32,
            norm_len: u16,
            ultimo_anio: u16,
            tramo_ventas: u8,
            tramo_capital: u8,
            n_trabajadores: u32,
            region_id: u8,
            rubro_id: u8,
            comuna_id: u16,
            flags: u8,
            in_deg: u32,
            out_deg: u32,
        }

        #[inline]
        fn read_rut_val(v: ValueRef<'_>) -> Option<u32> {
            match v {
                ValueRef::Integer(i) if i > 0 && i <= u32::MAX as i64 => Some(i as u32),
                ValueRef::Text(b) => {
                    let mut acc = 0u64;
                    let mut any = false;
                    for &c in b {
                        if c.is_ascii_digit() {
                            any = true;
                            acc = acc.saturating_mul(10).saturating_add((c - b'0') as u64);
                        }
                    }
                    (any && acc > 0 && acc <= u32::MAX as u64).then_some(acc as u32)
                }
                _ => None,
            }
        }

        #[inline]
        fn read_text_ref(v: ValueRef<'_>) -> &[u8] {
            match v {
                ValueRef::Text(b) => b,
                _ => &[],
            }
        }

        #[inline]
        fn trim_bytes(mut b: &[u8]) -> &[u8] {
            while let Some(&f) = b.first() {
                if f <= b' ' { b = &b[1..]; } else { break; }
            }
            while let Some(&l) = b.last() {
                if l <= b' ' { b = &b[..b.len() - 1]; } else { break; }
            }
            b
        }

        let mut raw_nodes: Vec<RawNode> = Vec::with_capacity(1_800_000);
        let mut rut_to_raw: HashMap<u32, u32> = HashMap::with_capacity(1_850_000);
        let mut tmp_disp_arena: Vec<u8> = Vec::with_capacity(52 * 1024 * 1024);
        let mut tmp_norm_arena: Vec<u8> = Vec::with_capacity(50 * 1024 * 1024);

        let mut regions: Vec<String> = Vec::new();
        let mut region_map: HashMap<String, u8> = HashMap::new();
        let mut rubros: Vec<String> = Vec::new();
        let mut rubro_map: HashMap<String, u8> = HashMap::new();
        let mut comunas: Vec<String> = Vec::new();
        let mut comuna_map: HashMap<String, u16> = HashMap::new();

        let push_names = |raw_b: &[u8], disp_a: &mut Vec<u8>, norm_a: &mut Vec<u8>| -> (u32, u16, u32, u16) {
            let tb = trim_bytes(raw_b);
            if tb.is_empty() {
                return (0, 0, 0, 0);
            }
            if tb.is_ascii() {
                // Ruta rápida ASCII pura (~95% de razones sociales SII): 0 alocaciones en heap
                let d_off = disp_a.len() as u32;
                let d_take = tb.len().min(u16::MAX as usize);
                disp_a.extend_from_slice(&tb[..d_take]);
                let n_off = norm_a.len() as u32;
                let mut prev_sp = true;
                for &b in &tb[..d_take] {
                    if b.is_ascii_alphanumeric() {
                        norm_a.push(b.to_ascii_uppercase());
                        prev_sp = false;
                    } else if !prev_sp {
                        norm_a.push(b' ');
                        prev_sp = true;
                    }
                }
                if norm_a.len() > n_off as usize && *norm_a.last().unwrap() == b' ' {
                    norm_a.pop();
                }
                let n_len = (norm_a.len() as u32 - n_off).min(u16::MAX as u32) as u16;
                (d_off, d_take as u16, n_off, n_len)
            } else {
                let s = std::str::from_utf8(tb).unwrap_or("");
                let disp = fix_utf8_mojibake(s);
                let norm = normalize_ascii_upper(&disp);
                let db = disp.as_bytes();
                let nb = norm.as_bytes();
                let d_off = disp_a.len() as u32;
                let d_take = db.len().min(u16::MAX as usize);
                disp_a.extend_from_slice(&db[..d_take]);
                let n_off = norm_a.len() as u32;
                let n_take = nb.len().min(u16::MAX as usize);
                norm_a.extend_from_slice(&nb[..n_take]);
                (d_off, d_take as u16, n_off, n_take as u16)
            }
        };

        progress("Cargando directorio de empresas...", 0.15);
        {
            let mut stmt = conn
                .prepare(
                    "SELECT rut_digits, dv, razon_social, ultimo_anio, tramo_ventas,
                            n_trabajadores, tramo_capital_positivo, region, rubro, comuna,
                            fecha_termino_giro
                     FROM companies",
                )
                .map_err(|e| format!("No se pudo leer la lista de empresas: {}", e))?;

            let mut rows = stmt
                .query([])
                .map_err(|e| format!("No se pudo consultar la lista de empresas: {}", e))?;

            while let Some(row) = rows
                .next()
                .map_err(|e| format!("Error leyendo empresas: {}", e))?
            {
                let Some(rut) = row.get_ref(0).ok().and_then(read_rut_val) else {
                    continue;
                };
                let raw_id = raw_nodes.len() as u32;
                let std::collections::hash_map::Entry::Vacant(vac) = rut_to_raw.entry(rut) else {
                    continue;
                };
                let dv_b = trim_bytes(row.get_ref(1).ok().map(read_text_ref).unwrap_or(&[]));
                let dv = dv_b
                    .first()
                    .map(|b| b.to_ascii_uppercase())
                    .unwrap_or_else(|| compute_dv(rut) as u8);

                let razon_b = row.get_ref(2).ok().map(read_text_ref).unwrap_or(&[]);
                let (disp_off, disp_len, norm_off, norm_len) =
                    push_names(razon_b, &mut tmp_disp_arena, &mut tmp_norm_arena);

                let ultimo_anio = row.get::<_, i32>(3).unwrap_or(0).clamp(0, u16::MAX as i32) as u16;
                let tramo_ventas = row.get::<_, i32>(4).unwrap_or(0).clamp(0, 255) as u8;
                let n_trabajadores = row.get::<_, i64>(5).unwrap_or(0).clamp(0, u32::MAX as i64) as u32;
                let tramo_capital = row
                    .get::<_, Option<i32>>(6)
                    .unwrap_or(None)
                    .unwrap_or(0)
                    .clamp(0, 255) as u8;

                let reg_b = trim_bytes(row.get_ref(7).ok().map(read_text_ref).unwrap_or(&[]));
                let region_id = if reg_b.is_empty() {
                    NO_REGION
                } else if reg_b.is_ascii() {
                    let s = std::str::from_utf8(reg_b).unwrap_or("");
                    if let Some(&id) = region_map.get(s) {
                        id
                    } else if regions.len() < 32 {
                        let id = regions.len() as u8;
                        let owned = s.to_owned();
                        regions.push(owned.clone());
                        region_map.insert(owned, id);
                        id
                    } else {
                        NO_REGION
                    }
                } else {
                    let reg_s = fix_utf8_mojibake(std::str::from_utf8(reg_b).unwrap_or(""));
                    if let Some(&id) = region_map.get(&reg_s) {
                        id
                    } else if regions.len() < 32 {
                        let id = regions.len() as u8;
                        regions.push(reg_s.clone());
                        region_map.insert(reg_s, id);
                        id
                    } else {
                        NO_REGION
                    }
                };

                let rub_b = trim_bytes(row.get_ref(8).ok().map(read_text_ref).unwrap_or(&[]));
                let rubro_id = if rub_b.is_empty() {
                    NO_RUBRO
                } else if rub_b.is_ascii() {
                    let s = std::str::from_utf8(rub_b).unwrap_or("");
                    if let Some(&id) = rubro_map.get(s) {
                        id
                    } else if rubros.len() < 32 {
                        let id = rubros.len() as u8;
                        let owned = s.to_owned();
                        rubros.push(owned.clone());
                        rubro_map.insert(owned, id);
                        id
                    } else {
                        NO_RUBRO
                    }
                } else {
                    let rub_s = fix_utf8_mojibake(std::str::from_utf8(rub_b).unwrap_or(""));
                    if let Some(&id) = rubro_map.get(&rub_s) {
                        id
                    } else if rubros.len() < 32 {
                        let id = rubros.len() as u8;
                        rubros.push(rub_s.clone());
                        rubro_map.insert(rub_s, id);
                        id
                    } else {
                        NO_RUBRO
                    }
                };

                let com_b = trim_bytes(row.get_ref(9).ok().map(read_text_ref).unwrap_or(&[]));
                let comuna_id = if com_b.is_empty() {
                    NO_COMUNA
                } else if com_b.is_ascii() {
                    let s = std::str::from_utf8(com_b).unwrap_or("");
                    if let Some(&id) = comuna_map.get(s) {
                        id
                    } else if comunas.len() < (u16::MAX as usize) {
                        let id = comunas.len() as u16;
                        let owned = s.to_owned();
                        comunas.push(owned.clone());
                        comuna_map.insert(owned, id);
                        id
                    } else {
                        NO_COMUNA
                    }
                } else {
                    let com_s = fix_utf8_mojibake(std::str::from_utf8(com_b).unwrap_or(""));
                    if let Some(&id) = comuna_map.get(&com_s) {
                        id
                    } else if comunas.len() < (u16::MAX as usize) {
                        let id = comunas.len() as u16;
                        comunas.push(com_s.clone());
                        comuna_map.insert(com_s, id);
                        id
                    } else {
                        NO_COMUNA
                    }
                };

                let term_b = trim_bytes(row.get_ref(10).ok().map(read_text_ref).unwrap_or(&[]));
                let mut flags = FLAG_COMPANY;
                if term_b.is_empty() {
                    flags |= FLAG_VIGENTE;
                }

                vac.insert(raw_id);
                raw_nodes.push(RawNode {
                    rut,
                    dv,
                    disp_off,
                    disp_len,
                    norm_off,
                    norm_len,
                    ultimo_anio,
                    tramo_ventas,
                    tramo_capital,
                    n_trabajadores,
                    region_id,
                    rubro_id,
                    comuna_id,
                    flags,
                    in_deg: 0,
                    out_deg: 0,
                });
            }
        }

        // Leer relaciones de socios y crear fichas para socios persona natural
        progress("Conectando socios y participaciones...", 0.50);
        let mut raw_edges: Vec<(u32, u32, u16)> = Vec::with_capacity(240_000);
        let mut seen_edges: HashSet<(u32, u32)> = HashSet::with_capacity(240_000);

        {
            let mut stmt = conn
                .prepare("SELECT rut_sociedad, rut_socio, porcentaje FROM ownership")
                .map_err(|e| format!("No se pudo leer la red de socios: {}", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| format!("No se pudo consultar la red de socios: {}", e))?;

            while let Some(row) = rows
                .next()
                .map_err(|e| format!("Error leyendo socios: {}", e))?
            {
                let (Some(rut_soc), Some(rut_socio)) = (
                    row.get_ref(0).ok().and_then(read_rut_val),
                    row.get_ref(1).ok().and_then(read_rut_val),
                ) else {
                    continue;
                };
                if rut_soc == 0 || rut_socio == 0 || rut_soc == rut_socio {
                    continue;
                }

                let pct_x100 = match row.get::<_, Option<f64>>(2).unwrap_or(None) {
                    Some(p) if p.is_finite() && p >= 0.0 => {
                        (p.clamp(0.0, 100.0) * 100.0).round() as u16
                    }
                    _ => PCT_NONE,
                };

                let soc_id = *rut_to_raw.entry(rut_soc).or_insert_with(|| {
                    let id = raw_nodes.len() as u32;
                    let dv = compute_dv(rut_soc) as u8;
                    let label = format!("SOCIEDAD {}", format_rut_u32(rut_soc, dv));
                    let (disp_off, disp_len, norm_off, norm_len) =
                        push_names(label.as_bytes(), &mut tmp_disp_arena, &mut tmp_norm_arena);
                    raw_nodes.push(RawNode {
                        rut: rut_soc,
                        dv,
                        disp_off,
                        disp_len,
                        norm_off,
                        norm_len,
                        ultimo_anio: 0,
                        tramo_ventas: 0,
                        tramo_capital: 0,
                        n_trabajadores: 0,
                        region_id: NO_REGION,
                        rubro_id: NO_RUBRO,
                        comuna_id: NO_COMUNA,
                        flags: FLAG_COMPANY,
                        in_deg: 0,
                        out_deg: 0,
                    });
                    id
                });

                let socio_id = *rut_to_raw.entry(rut_socio).or_insert_with(|| {
                    let id = raw_nodes.len() as u32;
                    let dv = compute_dv(rut_socio) as u8;
                    let label = format!("SOCIO {}", format_rut_u32(rut_socio, dv));
                    let (disp_off, disp_len, norm_off, norm_len) =
                        push_names(label.as_bytes(), &mut tmp_disp_arena, &mut tmp_norm_arena);
                    raw_nodes.push(RawNode {
                        rut: rut_socio,
                        dv,
                        disp_off,
                        disp_len,
                        norm_off,
                        norm_len,
                        ultimo_anio: 0,
                        tramo_ventas: 0,
                        tramo_capital: 0,
                        n_trabajadores: 0,
                        region_id: NO_REGION,
                        rubro_id: NO_RUBRO,
                        comuna_id: NO_COMUNA,
                        flags: 0,
                        in_deg: 0,
                        out_deg: 0,
                    });
                    id
                });

                if seen_edges.insert((socio_id, soc_id)) {
                    raw_nodes[soc_id as usize].in_deg += 1;
                    raw_nodes[soc_id as usize].flags |= FLAG_HAS_SOCIOS;
                    raw_nodes[socio_id as usize].out_deg += 1;
                    raw_nodes[socio_id as usize].flags |= FLAG_HAS_PARTICIPACIONES;
                    raw_edges.push((socio_id, soc_id, pct_x100));
                }
            }
        }
        drop(seen_edges);
        drop(rut_to_raw);

        // Pre-ordenar por relevancia comercial (RawNode compacto de 36 B cabe en caché L1/L2)
        progress("Ordenando empresas por tamaño y relevancia...", 0.72);
        let n = raw_nodes.len();
        let mut order: Vec<u32> = (0..n as u32).collect();
        order.sort_unstable_by_key(|&i| {
            let r = &raw_nodes[i as usize];
            let deg = r.in_deg + r.out_deg;
            (
                Reverse(r.tramo_ventas),
                Reverse(r.n_trabajadores),
                Reverse(deg),
                r.rut,
            )
        });

        let mut old_to_new: Vec<u32> = vec![0; n];
        for (new_id, &old_id) in order.iter().enumerate() {
            old_to_new[old_id as usize] = new_id as u32;
        }

        progress("Guardando índice rápido de búsqueda...", 0.85);
        let mut name_arena = Vec::with_capacity(tmp_norm_arena.len());
        let mut name_offsets = Vec::with_capacity(n + 1);
        name_offsets.push(0);

        let mut display_arena = Vec::with_capacity(tmp_disp_arena.len());
        let mut display_offsets = Vec::with_capacity(n + 1);
        display_offsets.push(0);

        let mut rut_num = Vec::with_capacity(n);
        let mut dv = Vec::with_capacity(n);
        let mut ultimo_anio = Vec::with_capacity(n);
        let mut tramo_ventas = Vec::with_capacity(n);
        let mut tramo_capital = Vec::with_capacity(n);
        let mut n_trabajadores = Vec::with_capacity(n);
        let mut region_id = Vec::with_capacity(n);
        let mut rubro_id = Vec::with_capacity(n);
        let mut comuna_id = Vec::with_capacity(n);
        let mut flags = Vec::with_capacity(n);
        let mut rut_sorted = Vec::with_capacity(n);

        // Acumular offsets de adyacencia en el mismo recorrido (sin re-escanear `raw_edges`)
        let mut in_offsets = Vec::with_capacity(n + 1);
        let mut out_offsets = Vec::with_capacity(n + 1);
        let mut acc_in = 0u32;
        let mut acc_out = 0u32;

        for (new_id, &old_id) in order.iter().enumerate() {
            let r = &raw_nodes[old_id as usize];
            let ns = r.norm_off as usize;
            name_arena.extend_from_slice(&tmp_norm_arena[ns..ns + r.norm_len as usize]);
            name_offsets.push(name_arena.len() as u32);

            let ds = r.disp_off as usize;
            display_arena.extend_from_slice(&tmp_disp_arena[ds..ds + r.disp_len as usize]);
            display_offsets.push(display_arena.len() as u32);

            rut_num.push(r.rut);
            dv.push(r.dv);
            ultimo_anio.push(r.ultimo_anio);
            tramo_ventas.push(r.tramo_ventas);
            tramo_capital.push(r.tramo_capital);
            n_trabajadores.push(r.n_trabajadores);
            region_id.push(r.region_id);
            rubro_id.push(r.rubro_id);
            comuna_id.push(r.comuna_id);
            flags.push(r.flags);
            rut_sorted.push((r.rut, new_id as u32));

            in_offsets.push(acc_in);
            out_offsets.push(acc_out);
            acc_in += r.in_deg;
            acc_out += r.out_deg;
        }
        in_offsets.push(acc_in);
        out_offsets.push(acc_out);
        drop(tmp_norm_arena);
        drop(tmp_disp_arena);
        drop(raw_nodes);
        drop(order);

        rut_sorted.sort_unstable_by_key(|&(rut, _)| rut);

        let e_len = raw_edges.len();
        let mut in_neighbors = vec![0u32; e_len];
        let mut in_pct_x100 = vec![PCT_NONE; e_len];
        let mut out_neighbors = vec![0u32; e_len];
        let mut out_pct_x100 = vec![PCT_NONE; e_len];

        let mut in_cursor = in_offsets[..n].to_vec();
        let mut out_cursor = out_offsets[..n].to_vec();

        for (from_old, to_old, pct) in raw_edges {
            let from_new = old_to_new[from_old as usize];
            let to_new = old_to_new[to_old as usize];

            let ip = in_cursor[to_new as usize] as usize;
            in_neighbors[ip] = from_new;
            in_pct_x100[ip] = pct;
            in_cursor[to_new as usize] += 1;

            let op = out_cursor[from_new as usize] as usize;
            out_neighbors[op] = to_new;
            out_pct_x100[op] = pct;
            out_cursor[from_new as usize] += 1;
        }

        let mut hub_candidates: Vec<(usize, u32)> = (0..n)
            .filter_map(|i| {
                if (flags[i] & FLAG_COMPANY) == 0 || tramo_ventas[i] < 9 {
                    return None;
                }
                let deg = (in_offsets[i + 1] - in_offsets[i] + out_offsets[i + 1] - out_offsets[i]) as usize;
                if (2..=40).contains(&deg) {
                    Some((deg, i as u32))
                } else {
                    None
                }
            })
            .collect();
        hub_candidates.sort_unstable_by_key(|&(deg, id)| (Reverse(tramo_ventas[id as usize]), Reverse(deg)));
        let sample_hubs: Vec<u32> = hub_candidates.into_iter().take(6).map(|(_, id)| id).collect();

        progress("Directorio de empresas listo.", 0.96);

        Ok(Self {
            regions,
            rubros,
            comunas,
            name_arena,
            name_offsets,
            display_arena,
            display_offsets,
            rut_num,
            dv,
            ultimo_anio,
            tramo_ventas,
            tramo_capital,
            n_trabajadores,
            region_id,
            rubro_id,
            comuna_id,
            flags,
            rut_sorted,
            in_offsets,
            in_neighbors,
            in_pct_x100,
            out_offsets,
            out_neighbors,
            out_pct_x100,
            sample_hubs,
        })
    }

    /// Persist `GraphIndex` to a compact versioned binary cache file.
    pub fn save_binary(&self, path: &Path, db_size: u64, db_mtime_secs: u64) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| format!("Error creando carpeta caché: {}", e))?;
            }
        }
        let tmp_path = path.with_extension("bin.tmp");
        let file = File::create(&tmp_path).map_err(|e| format!("Error creando caché: {}", e))?;
        let mut w = BufWriter::with_capacity(4 * 1024 * 1024, file);

        w.write_all(&CACHE_MAGIC).map_err(io_err)?;
        write_u32(&mut w, CACHE_VERSION)?;
        write_u64(&mut w, db_size)?;
        write_u64(&mut w, db_mtime_secs)?;
        write_u32(&mut w, self.node_count() as u32)?;
        write_u32(&mut w, self.edge_count() as u32)?;

        write_string_vec(&mut w, &self.regions)?;
        write_string_vec(&mut w, &self.rubros)?;
        write_string_vec(&mut w, &self.comunas)?;

        write_u8_vec(&mut w, &self.name_arena)?;
        write_u32_vec(&mut w, &self.name_offsets)?;
        write_u8_vec(&mut w, &self.display_arena)?;
        write_u32_vec(&mut w, &self.display_offsets)?;

        write_u32_vec(&mut w, &self.rut_num)?;
        write_u8_vec(&mut w, &self.dv)?;
        write_u16_vec(&mut w, &self.ultimo_anio)?;
        write_u8_vec(&mut w, &self.tramo_ventas)?;
        write_u8_vec(&mut w, &self.tramo_capital)?;
        write_u32_vec(&mut w, &self.n_trabajadores)?;
        write_u8_vec(&mut w, &self.region_id)?;
        write_u8_vec(&mut w, &self.rubro_id)?;
        write_u16_vec(&mut w, &self.comuna_id)?;
        write_u8_vec(&mut w, &self.flags)?;

        write_u32(&mut w, self.rut_sorted.len() as u32)?;
        let mut pair_buf = Vec::with_capacity(self.rut_sorted.len().min(65536) * 8);
        for chunk in self.rut_sorted.chunks(65536) {
            pair_buf.clear();
            for &(r, id) in chunk {
                pair_buf.extend_from_slice(&r.to_le_bytes());
                pair_buf.extend_from_slice(&id.to_le_bytes());
            }
            w.write_all(&pair_buf).map_err(io_err)?;
        }

        write_u32_vec(&mut w, &self.in_offsets)?;
        write_u32_vec(&mut w, &self.in_neighbors)?;
        write_u16_vec(&mut w, &self.in_pct_x100)?;
        write_u32_vec(&mut w, &self.out_offsets)?;
        write_u32_vec(&mut w, &self.out_neighbors)?;
        write_u16_vec(&mut w, &self.out_pct_x100)?;
        write_u32_vec(&mut w, &self.sample_hubs)?;

        w.flush().map_err(io_err)?;
        drop(w);
        fs::rename(&tmp_path, path).map_err(|e| format!("Error finalizando caché: {}", e))?;
        Ok(())
    }

    /// Verificación instantánea (< 0.1 ms, lee solo 24 bytes) de si el índice `.bin` coincide con `portal_chile.db`.
    pub fn is_binary_cache_fresh(path: &Path, db_path: &Path) -> bool {
        if !path.exists() || !db_path.exists() {
            return false;
        }
        let Ok((db_size, db_mtime)) = db_signature(db_path) else {
            return false;
        };
        let Ok(file) = File::open(path) else {
            return false;
        };
        let mut r = BufReader::new(file);
        let mut magic = [0u8; 4];
        if r.read_exact(&mut magic).is_err() || magic != CACHE_MAGIC {
            return false;
        }
        let Ok(version) = read_u32(&mut r) else {
            return false;
        };
        if version != CACHE_VERSION {
            return false;
        }
        let Ok(saved_size) = read_u64(&mut r) else {
            return false;
        };
        let Ok(saved_mtime) = read_u64(&mut r) else {
            return false;
        };
        saved_size == db_size && saved_mtime == db_mtime
    }

    /// Load binary cache ONLY if header magic/version match and SQLite file wasn't modified.
    pub fn load_binary_if_fresh(path: &Path, db_path: &Path) -> Result<Option<Self>, String> {
        if !path.exists() {
            return Ok(None);
        }
        let (db_size, db_mtime) = db_signature(db_path)?;
        let file = File::open(path).map_err(|e| format!("Error abriendo caché: {}", e))?;
        let mut r = BufReader::with_capacity(4 * 1024 * 1024, file);

        let mut magic = [0u8; 4];
        if r.read_exact(&mut magic).is_err() || magic != CACHE_MAGIC {
            return Ok(None);
        }
        let version = read_u32(&mut r)?;
        if version != CACHE_VERSION {
            return Ok(None);
        }
        let saved_size = read_u64(&mut r)?;
        let saved_mtime = read_u64(&mut r)?;
        if saved_size != db_size || saved_mtime != db_mtime {
            return Ok(None);
        }
        let _node_count = read_u32(&mut r)?;
        let _edge_count = read_u32(&mut r)?;

        let regions = read_string_vec(&mut r)?;
        let rubros = read_string_vec(&mut r)?;
        let comunas = read_string_vec(&mut r)?;

        let name_arena = read_u8_vec(&mut r)?;
        let name_offsets = read_u32_vec(&mut r)?;
        let display_arena = read_u8_vec(&mut r)?;
        let display_offsets = read_u32_vec(&mut r)?;

        let rut_num = read_u32_vec(&mut r)?;
        let dv = read_u8_vec(&mut r)?;
        let ultimo_anio = read_u16_vec(&mut r)?;
        let tramo_ventas = read_u8_vec(&mut r)?;
        let tramo_capital = read_u8_vec(&mut r)?;
        let n_trabajadores = read_u32_vec(&mut r)?;
        let region_id = read_u8_vec(&mut r)?;
        let rubro_id = read_u8_vec(&mut r)?;
        let comuna_id = read_u16_vec(&mut r)?;
        let flags = read_u8_vec(&mut r)?;

        let sorted_len = read_u32(&mut r)? as usize;
        let mut rut_sorted = Vec::with_capacity(sorted_len);
        let mut chunk_buf = vec![0u8; 65536 * 8];
        let mut rem = sorted_len;
        while rem > 0 {
            let take = rem.min(65536);
            let slice = &mut chunk_buf[..take * 8];
            r.read_exact(slice).map_err(io_err)?;
            for c in slice.chunks_exact(8) {
                let rut = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let id = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
                rut_sorted.push((rut, id));
            }
            rem -= take;
        }

        let in_offsets = read_u32_vec(&mut r)?;
        let in_neighbors = read_u32_vec(&mut r)?;
        let in_pct_x100 = read_u16_vec(&mut r)?;
        let out_offsets = read_u32_vec(&mut r)?;
        let out_neighbors = read_u32_vec(&mut r)?;
        let out_pct_x100 = read_u16_vec(&mut r)?;
        let sample_hubs = read_u32_vec(&mut r)?;

        Ok(Some(Self {
            regions,
            rubros,
            comunas,
            name_arena,
            name_offsets,
            display_arena,
            display_offsets,
            rut_num,
            dv,
            ultimo_anio,
            tramo_ventas,
            tramo_capital,
            n_trabajadores,
            region_id,
            rubro_id,
            comuna_id,
            flags,
            rut_sorted,
            in_offsets,
            in_neighbors,
            in_pct_x100,
            out_offsets,
            out_neighbors,
            out_pct_x100,
            sample_hubs,
        }))
    }
}

pub fn db_signature(db_path: &Path) -> Result<(u64, u64), String> {
    let meta = fs::metadata(db_path)
        .map_err(|e| format!("No se pudo leer metadata de {}: {}", db_path.display(), e))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok((meta.len(), mtime))
}

#[inline]
fn decode_pct(raw: u16) -> Option<f32> {
    if raw == PCT_NONE {
        None
    } else {
        Some(raw as f32 / 100.0)
    }
}

#[inline]
fn contains_subslice(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    memchr::memmem::find(hay, needle).is_some()
}

fn io_err(e: std::io::Error) -> String {
    format!("Error leyendo índice de empresas: {}", e)
}

fn write_u32(w: &mut impl Write, v: u32) -> Result<(), String> {
    w.write_all(&v.to_le_bytes()).map_err(io_err)
}

fn write_u64(w: &mut impl Write, v: u64) -> Result<(), String> {
    w.write_all(&v.to_le_bytes()).map_err(io_err)
}

fn read_u32(r: &mut impl Read) -> Result<u32, String> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).map_err(io_err)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64(r: &mut impl Read) -> Result<u64, String> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).map_err(io_err)?;
    Ok(u64::from_le_bytes(b))
}

fn write_string_vec(w: &mut impl Write, items: &[String]) -> Result<(), String> {
    write_u32(w, items.len() as u32)?;
    for s in items {
        let b = s.as_bytes();
        write_u32(w, b.len() as u32)?;
        w.write_all(b).map_err(io_err)?;
    }
    Ok(())
}

fn read_string_vec(r: &mut impl Read) -> Result<Vec<String>, String> {
    let len = read_u32(r)? as usize;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        let slen = read_u32(r)? as usize;
        let mut buf = vec![0u8; slen];
        r.read_exact(&mut buf).map_err(io_err)?;
        let s = String::from_utf8(buf).map_err(|e| format!("UTF-8 inválido en caché: {}", e))?;
        out.push(s);
    }
    Ok(out)
}

fn write_u8_vec(w: &mut impl Write, v: &[u8]) -> Result<(), String> {
    write_u32(w, v.len() as u32)?;
    w.write_all(v).map_err(io_err)
}

fn read_u8_vec(r: &mut impl Read) -> Result<Vec<u8>, String> {
    let len = read_u32(r)? as usize;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).map_err(io_err)?;
    Ok(buf)
}

fn write_u16_vec(w: &mut impl Write, v: &[u16]) -> Result<(), String> {
    write_u32(w, v.len() as u32)?;
    let mut buf = Vec::with_capacity(v.len().min(65536) * 2);
    for chunk in v.chunks(65536) {
        buf.clear();
        for &x in chunk {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        w.write_all(&buf).map_err(io_err)?;
    }
    Ok(())
}

fn read_u16_vec(r: &mut impl Read) -> Result<Vec<u16>, String> {
    let len = read_u32(r)? as usize;
    let mut out = Vec::with_capacity(len);
    let mut buf = vec![0u8; 65536 * 2];
    let mut rem = len;
    while rem > 0 {
        let take = rem.min(65536);
        let slice = &mut buf[..take * 2];
        r.read_exact(slice).map_err(io_err)?;
        for c in slice.chunks_exact(2) {
            out.push(u16::from_le_bytes([c[0], c[1]]));
        }
        rem -= take;
    }
    Ok(out)
}

fn write_u32_vec(w: &mut impl Write, v: &[u32]) -> Result<(), String> {
    write_u32(w, v.len() as u32)?;
    let mut buf = Vec::with_capacity(v.len().min(65536) * 4);
    for chunk in v.chunks(65536) {
        buf.clear();
        for &x in chunk {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        w.write_all(&buf).map_err(io_err)?;
    }
    Ok(())
}

fn read_u32_vec(r: &mut impl Read) -> Result<Vec<u32>, String> {
    let len = read_u32(r)? as usize;
    let mut out = Vec::with_capacity(len);
    let mut buf = vec![0u8; 65536 * 4];
    let mut rem = len;
    while rem > 0 {
        let take = rem.min(65536);
        let slice = &mut buf[..take * 4];
        r.read_exact(slice).map_err(io_err)?;
        for c in slice.chunks_exact(4) {
            out.push(u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
        }
        rem -= take;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_index() -> GraphIndex {
        let names = [
            "AGROINDUSTRIAL VEAL SPA",
            "INVERSIONES LOS ANDES LIMITADA",
            "SOCIO JUAN PEREZ",
            "COMERCIAL ÑUBLE S.A.",
        ];
        let mut name_arena = Vec::new();
        let mut name_offsets = vec![0u32];
        let mut display_arena = Vec::new();
        let mut display_offsets = vec![0u32];
        for n in &names {
            let norm = normalize_ascii_upper(n);
            name_arena.extend_from_slice(norm.as_bytes());
            name_offsets.push(name_arena.len() as u32);
            display_arena.extend_from_slice(n.as_bytes());
            display_offsets.push(display_arena.len() as u32);
        }

        let rut_num = vec![76111222, 76222333, 12345678, 76333444];
        let mut rut_sorted: Vec<(u32, u32)> = rut_num
            .iter()
            .enumerate()
            .map(|(i, &r)| (r, i as u32))
            .collect();
        rut_sorted.sort_unstable_by_key(|&(r, _)| r);

        // Edges:
        // 1 (Inversiones Los Andes) -> 0 (Agroindustrial Veal) 60.5%
        // 2 (Socio Juan Perez) -> 0 (Agroindustrial Veal) 39.5%
        // 2 (Socio Juan Perez) -> 1 (Inversiones Los Andes) None
        GraphIndex {
            regions: vec!["METROPOLITANA".into(), "NUBLE".into()],
            rubros: vec!["AGRO".into(), "INVERSIONES".into(), "COMERCIO".into()],
            comunas: vec!["LAS CONDES".into(), "CHILLAN".into()],
            name_arena,
            name_offsets,
            display_arena,
            display_offsets,
            rut_num,
            dv: vec![b'1', b'2', b'5', b'3'],
            ultimo_anio: vec![2024, 2024, 0, 2022],
            tramo_ventas: vec![11, 8, 0, 5],
            tramo_capital: vec![9, 6, 0, 3],
            n_trabajadores: vec![120, 12, 0, 25],
            region_id: vec![0, 0, NO_REGION, 1],
            rubro_id: vec![0, 1, NO_RUBRO, 2],
            comuna_id: vec![0, 0, NO_COMUNA, 1],
            flags: vec![
                FLAG_COMPANY | FLAG_VIGENTE | FLAG_HAS_SOCIOS,
                FLAG_COMPANY | FLAG_VIGENTE | FLAG_HAS_SOCIOS | FLAG_HAS_PARTICIPACIONES,
                FLAG_HAS_PARTICIPACIONES,
                FLAG_COMPANY,
            ],
            rut_sorted,
            // in CSR (socios)
            in_offsets: vec![0, 2, 3, 3, 3],
            in_neighbors: vec![1, 2, 2],
            in_pct_x100: vec![6050, 3950, PCT_NONE],
            // out CSR (participaciones)
            out_offsets: vec![0, 0, 1, 3, 3],
            out_neighbors: vec![0, 0, 1],
            out_pct_x100: vec![6050, 3950, PCT_NONE],
            sample_hubs: vec![0, 1],
        }
    }

    #[test]
    fn test_csr_socios_and_participaciones() {
        let idx = sample_index();
        let socios: Vec<_> = idx.socios(0).collect();
        assert_eq!(socios, vec![(1, Some(60.5)), (2, Some(39.5))]);

        let part_juan: Vec<_> = idx.participaciones(2).collect();
        assert_eq!(part_juan, vec![(0, Some(39.5)), (1, None)]);
        assert_eq!(idx.degree(2), 2);
    }

    #[test]
    fn test_search_rut_and_text_bitmasks() {
        let idx = sample_index();
        let cancel = AtomicBool::new(false);

        // Exact RUT
        assert_eq!(idx.find_by_rut(76222333), Some(1));

        // Prefix RUT
        let (hits, total) = idx.search(
            &SearchFilter {
                query: "76222".into(),
                ..Default::default()
            },
            &cancel,
        );
        assert_eq!(total, 1);
        assert_eq!(hits, vec![1]);

        // Accent-insensitive text search
        let (hits, total) = idx.search(
            &SearchFilter {
                query: "nuble comercial".into(),
                ..Default::default()
            },
            &cancel,
        );
        assert_eq!(total, 1);
        assert_eq!(hits, vec![3]);

        // Region bitmask filter (only METROPOLITANA = bit 0)
        let (hits, _) = idx.search(
            &SearchFilter {
                region_mask: 1 << 0,
                only_with_edges: true,
                ..Default::default()
            },
            &cancel,
        );
        assert_eq!(hits, vec![0, 1]);

        // Comuna bitmask filter (CHILLAN = comuna_id 1)
        let mut comuna_filter = SearchFilter::default();
        comuna_filter.set_comuna(1, true);
        let (hits, total) = idx.search(&comuna_filter, &cancel);
        assert_eq!(total, 1);
        assert_eq!(hits, vec![3]);

        // Cancel stops search immediately
        let cancelled = AtomicBool::new(true);
        let (hits, total) = idx.search(&SearchFilter::default(), &cancelled);
        assert!(hits.is_empty());
        assert_eq!(total, 0);
    }

    #[test]
    fn test_binary_roundtrip_and_signature_check() {
        let idx = sample_index();
        let tmp_dir = std::env::temp_dir();
        let db_file = tmp_dir.join("pchg_test_dummy.db");
        let bin_file = tmp_dir.join("pchg_test_cache.bin");
        let _ = fs::write(&db_file, b"sqlite-placeholder");

        let (sz, mt) = db_signature(&db_file).expect("signature");
        idx.save_binary(&bin_file, sz, mt).expect("save binary");

        let loaded = GraphIndex::load_binary_if_fresh(&bin_file, &db_file)
            .expect("load ok")
            .expect("cache fresh");
        assert_eq!(loaded.node_count(), idx.node_count());
        assert_eq!(loaded.edge_count(), idx.edge_count());
        assert_eq!(loaded.display_name(0), idx.display_name(0));
        assert_eq!(loaded.socios(0).collect::<Vec<_>>(), idx.socios(0).collect::<Vec<_>>());

        // Corrupt magic header -> must reject cleanly (return Ok(None))
        let mut bytes = fs::read(&bin_file).expect("read bin");
        bytes[0] = b'X';
        fs::write(&bin_file, bytes).expect("write corrupt");
        let rejected = GraphIndex::load_binary_if_fresh(&bin_file, &db_file).expect("no error");
        assert!(rejected.is_none());

        let _ = fs::remove_file(&db_file);
        let _ = fs::remove_file(&bin_file);
    }

    #[test]
    fn test_real_graph_cache_loads_fast_if_present() {
        let db_path = Path::new("data/portal_chile.db");
        let bin_path = Path::new("data/portal_chile_graph.bin");
        if !db_path.exists() || !bin_path.exists() {
            return;
        }
        let t0 = std::time::Instant::now();
        let idx = GraphIndex::load_binary_if_fresh(bin_path, db_path)
            .expect("load_binary_if_fresh ok")
            .expect("portal_chile_graph.bin must match portal_chile.db signature");
        let load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "portal_chile_graph.bin loaded in {load_ms:.1} ms ({} nodes, {} edges)",
            idx.node_count(),
            idx.edge_count()
        );
        assert!(idx.node_count() > 1_000_000, "expected 1M+ nodes");
        assert!(load_ms < 5000.0, "expected fast binary load, took {load_ms:.1} ms");

        let cancel = AtomicBool::new(false);
        let t1 = std::time::Instant::now();
        let (hits, total) = idx.search(
            &SearchFilter {
                query: "INVERSIONES".into(),
                limit: 20,
                ..Default::default()
            },
            &cancel,
        );
        let search_ms = t1.elapsed().as_secs_f64() * 1000.0;
        println!("search INVERSIONES: {total} hits in {search_ms:.1} ms");
        assert!(!hits.is_empty());
        let first_rut = idx.rut_num[hits[0] as usize];
        assert_eq!(idx.find_by_rut(first_rut), Some(hits[0]));
    }
}
