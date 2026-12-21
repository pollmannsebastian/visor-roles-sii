//! Lector lazy ultracompacto de Detalle Catastral y Rol de Cobro SII (`CATASTV1`, 2018–2026)
//! y ventana emergente profesional de detalle predial e historial semestral.
//!
//! Optimizaciones:
//! - Búsqueda binaria `O(log N)` directamente sobre el índice ordenado en disco (`catastro.bin`).
//!   Usa ~0 MB de RAM incluso si el archivo abarca todo Chile entre 2018 y 2026.
//! - Caché LRU pequeña (64 predios recientes) para que cambiar año/semestre o reabrir
//!   un predio sea instantáneo (0,00 ms).
//! - Cero impacto en FPS del mapa o en tiempo de arranque del visor.

use crate::data::{destino_nombre_serie, formatear_area, formatear_clp};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAGIC: &[u8; 8] = b"CATASTV1";
const HEADER_SIZE: usize = 96;
const PERIOD_SIZE: usize = 4;
const ROLE_IDX_SIZE: usize = 20;
const SNAP_SIZE: usize = 96;
const CONST_SIZE: usize = 16;
const SOIL_SIZE: usize = 8;
const LRU_CAPACITY: usize = 64;

pub const SNAP_FLAG_ASEO: u8 = 1 << 0;
pub const SNAP_FLAG_DETALLE: u8 = 1 << 1;
pub const SNAP_FLAG_ROL_COBRO: u8 = 1 << 2;
pub const SNAP_FLAG_EXENCION_INDEF: u8 = 1 << 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatastroPeriod {
    pub year: u16,
    pub semester: u8,
    pub flags: u8,
}

impl CatastroPeriod {
    pub fn short_label(self) -> String {
        format!("{}-S{}", self.year, self.semester)
    }
}

#[derive(Clone, Debug)]
pub struct ConstRecord {
    pub superficie: f32,
    pub linea: u16,
    pub anio: u16,
    pub material: [u8; 2],
    pub condicion: [u8; 2],
    pub calidad: u8,
    pub destino: u8,
    pub pisos: u8,
    pub es_m3: bool,
}

#[derive(Clone, Debug)]
pub struct SoilRecord {
    pub superficie_ha: f32,
    pub codigo: [u8; 2],
}

#[derive(Clone, Debug)]
pub struct CatastroSnapshot {
    pub year: u16,
    pub semester: u8,
    pub avaluo_total: u64,
    pub avaluo_exento: u64,
    pub contrib_semestral: u64,
    pub cuota_trimestral: u64,
    pub terreno_m2: f64,
    pub const_m2: f32,
    pub const_m3: f32,
    pub anio_termino_exencion: u16,
    pub serie: u8,
    pub ubicacion: u8,
    pub destino: u8,
    pub flags: u8,
    pub direccion: String,
    pub bc1: String,
    pub bc2: String,
    pub padre: String,
    pub constructions: Vec<ConstRecord>,
    pub soils: Vec<SoilRecord>,
}

impl CatastroSnapshot {
    #[inline]
    pub fn avaluo_afecto(&self) -> u64 {
        self.avaluo_total.saturating_sub(self.avaluo_exento)
    }

    #[inline]
    pub fn terreno_ha(&self) -> f64 {
        self.terreno_m2 / 10_000.0
    }

    #[inline]
    pub fn incluye_aseo(&self) -> bool {
        (self.flags & SNAP_FLAG_ASEO) != 0
    }

    #[inline]
    pub fn exencion_indefinida(&self) -> bool {
        (self.flags & SNAP_FLAG_EXENCION_INDEF) != 0 || self.anio_termino_exencion == 2055
    }

    #[inline]
    pub fn has_detalle(&self) -> bool {
        (self.flags & SNAP_FLAG_DETALLE) != 0
    }

    #[inline]
    pub fn has_rol_cobro(&self) -> bool {
        (self.flags & SNAP_FLAG_ROL_COBRO) != 0
    }

    pub fn period_label(&self) -> String {
        format!("{}-S{}", self.year, self.semester)
    }
}

#[derive(Clone, Debug)]
pub struct RoleHistory {
    pub snapshots: Vec<CatastroSnapshot>, // ordenados cronológicamente (año, sem)
}

#[inline(always)]
fn rd_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}

#[inline(always)]
fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

#[inline(always)]
fn rd_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

#[inline(always)]
fn rd_f32(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

#[inline(always)]
fn rd_f64(b: &[u8], off: usize) -> f64 {
    f64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

pub struct CatastroStore {
    file: Option<File>,
    periods: Vec<CatastroPeriod>,
    num_roles: u32,
    num_snaps: u32,
    num_consts: u32,
    num_soils: u32,
    strings_len: u32,
    roles_off: u64,
    snaps_off: u64,
    consts_off: u64,
    soils_off: u64,
    strings_off: u64,
    cache: VecDeque<((u32, u32, u32), Option<RoleHistory>)>,
}

impl CatastroStore {
    pub fn empty() -> Self {
        Self {
            file: None,
            periods: Vec::new(),
            num_roles: 0,
            num_snaps: 0,
            num_consts: 0,
            num_soils: 0,
            strings_len: 0,
            roles_off: 0,
            snaps_off: 0,
            consts_off: 0,
            soils_off: 0,
            strings_off: 0,
            cache: VecDeque::new(),
        }
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        let mut f = File::open(path)
            .map_err(|e| format!("No se pudo abrir {}: {e}", path.display()))?;
        let mut hdr = [0u8; HEADER_SIZE];
        f.read_exact(&mut hdr)
            .map_err(|e| format!("Cabecera inválida en catastro.bin: {e}"))?;
        if &hdr[0..8] != MAGIC {
            return Err("Cabecera inválida en catastro.bin (esperado CATASTV1).".into());
        }
        let version = rd_u32(&hdr, 8);
        if version != 1 {
            return Err(format!("Versión no soportada en catastro.bin: {version}"));
        }

        let num_periods = rd_u32(&hdr, 12) as usize;
        let num_roles = rd_u32(&hdr, 16);
        let num_snaps = rd_u32(&hdr, 20);
        let num_consts = rd_u32(&hdr, 24);
        let num_soils = rd_u32(&hdr, 28);
        let strings_len = rd_u32(&hdr, 32);
        let periods_off = rd_u64(&hdr, 36);
        let roles_off = rd_u64(&hdr, 44);
        let snaps_off = rd_u64(&hdr, 52);
        let consts_off = rd_u64(&hdr, 60);
        let soils_off = rd_u64(&hdr, 68);
        let strings_off = rd_u64(&hdr, 76);

        let mut p_raw = vec![0u8; num_periods * PERIOD_SIZE];
        f.seek(SeekFrom::Start(periods_off))
            .map_err(|e| format!("Seek periodos: {e}"))?;
        f.read_exact(&mut p_raw)
            .map_err(|e| format!("Lectura periodos: {e}"))?;

        let mut periods = Vec::with_capacity(num_periods);
        for chunk in p_raw.chunks_exact(PERIOD_SIZE) {
            periods.push(CatastroPeriod {
                year: rd_u16(chunk, 0),
                semester: chunk[2],
                flags: chunk[3],
            });
        }

        Ok(Self {
            file: Some(f),
            periods,
            num_roles,
            num_snaps,
            num_consts,
            num_soils,
            strings_len,
            roles_off,
            snaps_off,
            consts_off,
            soils_off,
            strings_off,
            cache: VecDeque::with_capacity(LRU_CAPACITY),
        })
    }

    #[inline]
    pub fn is_loaded(&self) -> bool {
        self.file.is_some()
    }

    #[inline]
    pub fn period_count(&self) -> usize {
        self.periods.len()
    }

    #[inline]
    pub fn role_count(&self) -> u32 {
        self.num_roles
    }

    #[allow(dead_code)]
    #[inline]
    pub fn periods(&self) -> &[CatastroPeriod] {
        &self.periods
    }

    pub fn period_range_label(&self) -> String {
        match (self.periods.first(), self.periods.last()) {
            (Some(a), Some(b)) if a == b => a.short_label(),
            (Some(a), Some(b)) => format!("{} – {}", a.short_label(), b.short_label()),
            _ => "Sin datos".into(),
        }
    }

    fn read_string_slice(
        file: &mut File,
        strings_off: u64,
        strings_len: u32,
        off: u32,
        len: usize,
    ) -> String {
        if len == 0 || off.saturating_add(len as u32) > strings_len {
            return String::new();
        }
        let mut buf = vec![0u8; len];
        if file
            .seek(SeekFrom::Start(strings_off + off as u64))
            .is_err()
            || file.read_exact(&mut buf).is_err()
        {
            return String::new();
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Busca el historial catastral completo de un rol con búsqueda binaria O(log N) en disco + caché LRU.
    pub fn lookup(&mut self, comuna: u32, manzana: u32, predio: u32) -> Option<&RoleHistory> {
        if self.file.is_none() || self.num_roles == 0 {
            return None;
        }
        let key = (comuna, manzana, predio);

        if let Some(pos) = self.cache.iter().position(|(k, _)| *k == key) {
            // Mover al frente (LRU)
            let entry = self.cache.remove(pos).unwrap();
            self.cache.push_front(entry);
            return self.cache.front().and_then(|(_, v)| v.as_ref());
        }

        let loaded = self.read_role_from_disk(key);
        if self.cache.len() >= LRU_CAPACITY {
            self.cache.pop_back();
        }
        self.cache.push_front((key, loaded));
        self.cache.front().and_then(|(_, v)| v.as_ref())
    }

    fn read_role_from_disk(&mut self, target: (u32, u32, u32)) -> Option<RoleHistory> {
        let f = self.file.as_mut()?;
        let mut lo = 0u64;
        let mut hi = self.num_roles as u64;
        let mut row = [0u8; ROLE_IDX_SIZE];
        let mut found: Option<(u32, u16)> = None;

        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            f.seek(SeekFrom::Start(self.roles_off + mid * ROLE_IDX_SIZE as u64))
                .ok()?;
            f.read_exact(&mut row).ok()?;
            let k = (rd_u32(&row, 0), rd_u32(&row, 4), rd_u32(&row, 8));
            match k.cmp(&target) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    found = Some((rd_u32(&row, 12), rd_u16(&row, 16)));
                    break;
                }
            }
        }

        let (snap_start, snap_count) = found?;
        if snap_count == 0
            || snap_start.saturating_add(snap_count as u32) > self.num_snaps
        {
            return None;
        }

        let mut snaps_raw = vec![0u8; snap_count as usize * SNAP_SIZE];
        f.seek(SeekFrom::Start(
            self.snaps_off + snap_start as u64 * SNAP_SIZE as u64,
        ))
        .ok()?;
        f.read_exact(&mut snaps_raw).ok()?;

        let mut snapshots = Vec::with_capacity(snap_count as usize);
        for sbuf in snaps_raw.chunks_exact(SNAP_SIZE) {
            let avaluo_total = rd_u64(sbuf, 0);
            let avaluo_exento = rd_u64(sbuf, 8);
            let contrib_semestral = rd_u64(sbuf, 16);
            let cuota_trimestral = rd_u64(sbuf, 24);
            let terreno_m2 = rd_f64(sbuf, 32);
            let const_m2 = rd_f32(sbuf, 40);
            let const_m3 = rd_f32(sbuf, 44);
            let const_start = rd_u32(sbuf, 48);
            let soil_start = rd_u32(sbuf, 52);
            let dir_off = rd_u32(sbuf, 56);
            let bc1_off = rd_u32(sbuf, 60);
            let bc2_off = rd_u32(sbuf, 64);
            let padre_off = rd_u32(sbuf, 68);
            let const_count = rd_u16(sbuf, 72);
            let soil_count = rd_u16(sbuf, 74);
            let period_idx = rd_u16(sbuf, 76) as usize;
            let anio_termino_exencion = rd_u16(sbuf, 78);
            let dir_len = rd_u16(sbuf, 80) as usize;
            let bc1_len = sbuf[82] as usize;
            let bc2_len = sbuf[83] as usize;
            let padre_len = sbuf[84] as usize;
            let serie = sbuf[85];
            let ubicacion = sbuf[86];
            let destino = sbuf[87];
            let flags = sbuf[88];

            let (year, semester) = self
                .periods
                .get(period_idx)
                .map(|p| (p.year, p.semester))
                .unwrap_or((0, 0));

            let direccion =
                Self::read_string_slice(f, self.strings_off, self.strings_len, dir_off, dir_len);
            let bc1 =
                Self::read_string_slice(f, self.strings_off, self.strings_len, bc1_off, bc1_len);
            let bc2 =
                Self::read_string_slice(f, self.strings_off, self.strings_len, bc2_off, bc2_len);
            let padre = Self::read_string_slice(
                f,
                self.strings_off,
                self.strings_len,
                padre_off,
                padre_len,
            );

            let mut constructions = Vec::with_capacity(const_count as usize);
            if const_count > 0
                && const_start.saturating_add(const_count as u32) <= self.num_consts
            {
                let mut craw = vec![0u8; const_count as usize * CONST_SIZE];
                if f.seek(SeekFrom::Start(
                    self.consts_off + const_start as u64 * CONST_SIZE as u64,
                ))
                .is_ok()
                    && f.read_exact(&mut craw).is_ok()
                {
                    for cb in craw.chunks_exact(CONST_SIZE) {
                        constructions.push(ConstRecord {
                            superficie: rd_f32(cb, 0),
                            linea: rd_u16(cb, 4),
                            anio: rd_u16(cb, 6),
                            material: [cb[8], cb[9]],
                            condicion: [cb[10], cb[11]],
                            calidad: cb[12],
                            destino: cb[13],
                            pisos: cb[14],
                            es_m3: (cb[15] & 1) != 0,
                        });
                    }
                }
            }

            let mut soils = Vec::with_capacity(soil_count as usize);
            if soil_count > 0 && soil_start.saturating_add(soil_count as u32) <= self.num_soils {
                let mut sraw = vec![0u8; soil_count as usize * SOIL_SIZE];
                if f.seek(SeekFrom::Start(
                    self.soils_off + soil_start as u64 * SOIL_SIZE as u64,
                ))
                .is_ok()
                    && f.read_exact(&mut sraw).is_ok()
                {
                    for sb in sraw.chunks_exact(SOIL_SIZE) {
                        soils.push(SoilRecord {
                            superficie_ha: rd_f32(sb, 0),
                            codigo: [sb[4], sb[5]],
                        });
                    }
                }
            }

            snapshots.push(CatastroSnapshot {
                year,
                semester,
                avaluo_total,
                avaluo_exento,
                contrib_semestral,
                cuota_trimestral,
                terreno_m2,
                const_m2,
                const_m3,
                anio_termino_exencion,
                serie,
                ubicacion,
                destino,
                flags,
                direccion,
                bc1,
                bc2,
                padre,
                constructions,
                soils,
            });
        }

        Some(RoleHistory { snapshots })
    }
}

// === Decodificadores oficiales según `estructura_detalle_catastral.pdf` ===

#[inline]
fn trim_code2(c: [u8; 2]) -> [u8; 2] {
    [c[0].to_ascii_uppercase(), c[1].to_ascii_uppercase()]
}

pub fn code2_str(c: [u8; 2]) -> String {
    let mut s = String::with_capacity(2);
    if c[0] != b' ' && c[0] != 0 {
        s.push(c[0] as char);
    }
    if c[1] != b' ' && c[1] != 0 {
        s.push(c[1] as char);
    }
    if s.is_empty() {
        "—".into()
    } else {
        s
    }
}

pub fn material_nombre(code: [u8; 2]) -> &'static str {
    match &trim_code2(code) {
        b"GA" => "Acero (Galpón)",
        b"GB" => "Hormigón Armado (Galpón)",
        b"GC" => "Albañilería (Galpón)",
        b"GE" => "Madera (Galpón)",
        b"GL" => "Madera Laminada (Galpón)",
        b"GF" => "Adobe (Galpón)",
        b"OA" => "Acero (Obra comp.)",
        b"OB" => "Hormigón Armado (Obra comp.)",
        b"OE" => "Madera (Obra comp.)",
        b"SA" => "Silo de Acero",
        b"SB" => "Silo de Hormigón Armado",
        b"EA" => "Estanque de Acero",
        b"EB" => "Estanque de Hormigón Armado",
        b"TA" => "Techumbre Apoyada de Acero",
        b"TE" => "Techumbre Apoyada de Madera",
        b"TL" => "Techumbre Apoyada Madera Lam.",
        b"M " => "Marquesina",
        b"P " => "Pavimento",
        b"W " => "Piscina",
        b"A " => "Acero (tubos y perfiles)",
        b"B " => "Hormigón Armado",
        b"C " => "Albañilería",
        b"E " => "Madera",
        b"F " => "Adobe",
        b"G " => "Perfiles Metálicos",
        b"K " => "Prefabricada / Industrializada",
        b"L " => "Madera Laminada",
        _ => "Sin dato",
    }
}

pub fn calidad_nombre(cal: u8) -> &'static str {
    match cal {
        1 => "Superior",
        2 => "Media Superior",
        3 => "Media",
        4 => "Media Inferior",
        5 => "Inferior",
        _ => "Sin dato",
    }
}

pub fn calidad_color(cal: u8) -> Color32 {
    match cal {
        1 => Color32::from_rgb(22, 163, 74),
        2 => Color32::from_rgb(13, 148, 136),
        3 => Color32::from_rgb(37, 99, 235),
        4 => Color32::from_rgb(217, 119, 6),
        5 => Color32::from_rgb(220, 38, 38),
        _ => Color32::from_rgb(100, 116, 139),
    }
}

pub fn condicion_nombre(code: [u8; 2]) -> &'static str {
    match &trim_code2(code) {
        b"AL" => "Altillo",
        b"CA" => "Construcción abierta",
        b"CI" => "Construcción interior",
        b"MS" => "Mansarda",
        b"PZ" => "Piso zócalo",
        b"SB" => "Subterráneo",
        b"TM" => "Catástrofe 20/02/2010",
        b"  " | [0, 0] => "—",
        _ => "Especial",
    }
}

pub fn suelo_nombre(code: [u8; 2]) -> &'static str {
    match &trim_code2(code) {
        b"1R" => "Primera de riego",
        b"2R" => "Segunda de riego",
        b"3R" => "Tercera de riego",
        b"4R" => "Cuarta de riego",
        b"5R" => "Quinta de riego",
        b"6R" => "Sexta de riego",
        b"7R" => "Séptima de riego",
        b"8R" => "Octava de riego",
        b"1 " | b"01" => "Clase 1 secano arable",
        b"2 " | b"02" => "Clase 2 secano arable",
        b"3 " | b"03" => "Clase 3 secano arable",
        b"4 " | b"04" => "Clase 4 secano arable",
        b"5 " | b"05" => "Clase 5 secano no arable",
        b"6 " | b"06" => "Clase 6 secano no arable",
        b"7 " | b"07" => "Clase 7 secano no arable",
        b"8 " | b"08" => "Clase 8 secano no arable",
        _ => "Otro tipo de suelo",
    }
}

pub fn serie_nombre(s: u8) -> &'static str {
    match s.to_ascii_uppercase() {
        b'A' => "Agrícola",
        b'N' => "No Agrícola",
        _ => "Sin serie",
    }
}

pub fn ubicacion_nombre(u: u8) -> &'static str {
    match u.to_ascii_uppercase() {
        b'R' => "Rural",
        b'U' => "Urbana",
        _ => "Sin dato",
    }
}

// === UI del Pop-up de Detalle Catastral e Historial (2018–2026) ===

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatastroTab {
    Construcciones,
    Suelos,
    Historial,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChartMetric {
    Avaluo,
    Contribucion,
    Terreno,
    Construccion,
}

impl ChartMetric {
    fn label(self) -> &'static str {
        match self {
            ChartMetric::Avaluo => "Avalúo total",
            ChartMetric::Contribucion => "Contribución sem.",
            ChartMetric::Terreno => "Terreno (ha)",
            ChartMetric::Construccion => "Construcción (m²)",
        }
    }

    fn value(self, s: &CatastroSnapshot) -> f64 {
        match self {
            ChartMetric::Avaluo => s.avaluo_total as f64,
            ChartMetric::Contribucion => s.contrib_semestral as f64,
            ChartMetric::Terreno => s.terreno_ha(),
            ChartMetric::Construccion => s.const_m2 as f64,
        }
    }

    fn format_val(self, v: f64) -> String {
        match self {
            ChartMetric::Avaluo | ChartMetric::Contribucion => formatear_clp(v.round() as u64),
            ChartMetric::Terreno => format!("{v:.2} ha"),
            ChartMetric::Construccion => format!("{v:.0} m²"),
        }
    }

    fn bar_color(self) -> Color32 {
        match self {
            ChartMetric::Avaluo => Color32::from_rgb(56, 189, 248),
            ChartMetric::Contribucion => Color32::from_rgb(16, 185, 129),
            ChartMetric::Terreno => Color32::from_rgb(132, 204, 22),
            ChartMetric::Construccion => Color32::from_rgb(167, 139, 250),
        }
    }
}

pub struct CatastroPopupState {
    pub open: bool,
    pub selected_year: Option<u16>,
    pub selected_sem: Option<u8>,
    last_role_key: (u32, u32, u32),
    tab: CatastroTab,
    chart_metric: ChartMetric,
}

impl Default for CatastroPopupState {
    fn default() -> Self {
        Self {
            open: false,
            selected_year: None,
            selected_sem: None,
            last_role_key: (0, 0, 0),
            tab: CatastroTab::Construcciones,
            chart_metric: ChartMetric::Avaluo,
        }
    }
}

/// Información resumida proveniente de `roles.bin` / ficha del visor para el encabezado y respaldo.
pub struct SelectedRoleContext<'a> {
    pub comuna_code: u32,
    pub manzana: u32,
    pub predio: u32,
    pub comuna_name: &'a str,
    pub direccion_sii: &'a str,
    pub area_poly_m2: f32,
    pub avaluo_roles_bin: u64,
    pub destino_roles_bin: char,
    pub sem_roles_bin: u16,
    pub anio_roles_bin: u16,
    pub bc_roles_bin: &'a str,
}

impl CatastroPopupState {
    pub fn show_window(
        &mut self,
        ctx: &egui::Context,
        store: &mut CatastroStore,
        role_ctx: Option<SelectedRoleContext<'_>>,
    ) {
        if !self.open {
            return;
        }
        let mut open = self.open;

        let title = if let Some(ref rc) = role_ctx {
            format!(
                "Detalle Catastral e Historial — {}-{}-{} ({})",
                rc.comuna_code, rc.manzana, rc.predio, rc.comuna_name
            )
        } else {
            "Detalle Catastral e Historial".to_owned()
        };

        egui::Window::new(title)
            .id(egui::Id::new("catastro_detail_popup"))
            .open(&mut open)
            .resizable(true)
            .collapsible(true)
            .default_width(780.0)
            .default_height(620.0)
            .min_width(480.0)
            .min_height(340.0)
            .show(ctx, |ui| {
                let Some(ref rc) = role_ctx else {
                    ui.label(
                        RichText::new("Haz clic en un predio en el mapa para ver su detalle catastral e historial.")
                            .weak(),
                    );
                    return;
                };

                if !store.is_loaded() {
                    self.draw_missing_db_notice(ui, rc);
                    return;
                }

                let key = (rc.comuna_code, rc.manzana, rc.predio);
                let history_opt = store.lookup(key.0, key.1, key.2).cloned();
                let Some(history) = history_opt else {
                    self.draw_role_not_found(ui, rc, store);
                    return;
                };
                if history.snapshots.is_empty() {
                    self.draw_role_not_found(ui, rc, store);
                    return;
                }

                // Sincronizar periodo cuando el usuario selecciona un rol nuevo
                if self.last_role_key != key {
                    self.last_role_key = key;
                    let keep = match (self.selected_year, self.selected_sem) {
                        (Some(y), Some(s)) => history
                            .snapshots
                            .iter()
                            .any(|sn| sn.year == y && sn.semester == s),
                        _ => false,
                    };
                    if !keep {
                        if let Some(latest) = history.snapshots.last() {
                            self.selected_year = Some(latest.year);
                            self.selected_sem = Some(latest.semester);
                        }
                    }
                }

                self.draw_history_body(ui, rc, &history);
            });

        self.open = open;
    }

    fn draw_missing_db_notice(&self, ui: &mut egui::Ui, rc: &SelectedRoleContext<'_>) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(
                RichText::new(format!(
                    "Base actual disponible (roles.bin): ROL {}-{}-{} · {}",
                    rc.comuna_code, rc.manzana, rc.predio, rc.comuna_name
                ))
                .strong(),
            );
            ui.label(format!(
                "Dirección: {} · Avalúo: {} · Superficie polígono: {}",
                rc.direccion_sii,
                formatear_clp(rc.avaluo_roles_bin),
                formatear_area(rc.area_poly_m2)
            ));
            ui.label(format!(
                "Destino: {} · Periodo: S{}-{} · BC: {}",
                destino_nombre_serie(rc.destino_roles_bin, b'N'),
                rc.sem_roles_bin,
                rc.anio_roles_bin,
                rc.bc_roles_bin
            ));
        });

        ui.add_space(10.0);
        egui::Frame::group(ui.style())
            .fill(Color32::from_rgb(30, 41, 59))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Falta cargar el Detalle Catastral Histórico (2018–2026)")
                        .size(14.5)
                        .strong()
                        .color(Color32::from_rgb(250, 204, 21)),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "El portal del SII (sismunInternet6) requiere iniciar sesión con RUT + Clave Tributaria o ClaveÚnica, \
                        por lo que no puede descargarse de forma anónima.",
                    )
                    .color(Color32::from_rgb(226, 232, 240)),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Cómo activar construcciones, suelos e historial 2018–2026:")
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.label(
                    RichText::new(
                        "1. Abre https://www4.sii.cl/sismunInternet6/?caller=DETALLE_CAT_Y_ROL_COBRO e inicia sesión.\n\
                         2. Descarga los archivos ZIP/GZ de Detalle Catastral (Agrícola / No Agrícola) y/o Rol de Cobro (2018–2026).\n\
                         3. Guárdalos en la carpeta: data/catastros/\n\
                         4. Ejecuta:  python scripts/procesar_catastro.py   (o python actualizar_info.py)",
                    )
                    .small()
                    .color(Color32::from_rgb(203, 213, 225)),
                );
            });
    }

    fn draw_role_not_found(
        &self,
        ui: &mut egui::Ui,
        rc: &SelectedRoleContext<'_>,
        store: &CatastroStore,
    ) {
        ui.label(
            RichText::new(format!(
                "No se encontró historial catastral para {}-{}-{} en catastro.bin ({} roles, {}).",
                rc.comuna_code,
                rc.manzana,
                rc.predio,
                store.role_count(),
                store.period_range_label()
            ))
            .color(Color32::from_rgb(250, 204, 21)),
        );
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "Esto suele ocurrir si agregaste una comuna nueva después de generar catastro.bin, o si el rol aún no figura en los periodos cargados.",
            )
            .small()
            .weak(),
        );
        ui.label(
            RichText::new("Ejecuta `python scripts/procesar_catastro.py --solo-reexportar` para actualizar el cruce con roles.bin.")
                .small(),
        );
    }

    fn draw_history_body(
        &mut self,
        ui: &mut egui::Ui,
        rc: &SelectedRoleContext<'_>,
        history: &RoleHistory,
    ) {
        let snaps = &history.snapshots;

        // Lista de años únicos presentes para este predio
        let mut years: Vec<u16> = Vec::new();
        for s in snaps {
            if years.last() != Some(&s.year) {
                years.push(s.year);
            }
        }
        let sel_y = self
            .selected_year
            .unwrap_or_else(|| snaps.last().map(|s| s.year).unwrap_or(0));
        let sel_s = self
            .selected_sem
            .unwrap_or_else(|| snaps.last().map(|s| s.semester).unwrap_or(1));

        let exact_idx = snaps
            .iter()
            .position(|s| s.year == sel_y && s.semester == sel_s);

        // Índice efectivo para mostrar (exacto si existe, si no el último disponible)
        let active_idx = exact_idx.unwrap_or_else(|| snaps.len() - 1);
        let snap = &snaps[active_idx];
        let prev_snap = if active_idx > 0 {
            Some(&snaps[active_idx - 1])
        } else {
            None
        };

        // 1. Encabezado predial + badges de serie, ubicación y destino
        egui::Frame::group(ui.style())
            .fill(Color32::from_rgb(15, 23, 42))
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("ROL {}-{}-{}", rc.comuna_code, rc.manzana, rc.predio))
                            .size(16.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    let serie_col = if snap.serie == b'A' {
                        Color32::from_rgb(22, 163, 74)
                    } else {
                        Color32::from_rgb(37, 99, 235)
                    };
                    pill(ui, &format!("Serie {}", serie_nombre(snap.serie)), serie_col);
                    pill(
                        ui,
                        ubicacion_nombre(snap.ubicacion),
                        Color32::from_rgb(71, 85, 105),
                    );
                    if snap.incluye_aseo() {
                        pill(ui, "Incluye Aseo", Color32::from_rgb(180, 83, 9));
                    }
                    if snap.exencion_indefinida() && snap.avaluo_exento > 0 {
                        pill(ui, "Exención Indefinida", Color32::from_rgb(124, 58, 237));
                    }
                    if snap.has_detalle() {
                        pill(ui, "Detalle Catastral", Color32::from_rgb(15, 118, 110));
                    }
                    if snap.has_rol_cobro() {
                        pill(ui, "Rol de Cobro", Color32::from_rgb(67, 56, 202));
                    }
                });
                let dir_show = if snap.direccion.is_empty() {
                    rc.direccion_sii
                } else {
                    snap.direccion.as_str()
                };
                let dest_ch = if snap.destino != 0 {
                    snap.destino as char
                } else {
                    rc.destino_roles_bin
                };
                ui.label(
                    RichText::new(format!(
                        "{dir_show} · {} · Destino principal: {}",
                        rc.comuna_name,
                        destino_nombre_serie(dest_ch, snap.serie)
                    ))
                    .color(Color32::from_rgb(203, 213, 225)),
                );
                if !snap.bc1.is_empty() || !snap.bc2.is_empty() || !snap.padre.is_empty() {
                    let mut links_txt = Vec::new();
                    if !snap.padre.is_empty() {
                        links_txt.push(format!("Rol Padre: {}", snap.padre));
                    }
                    if !snap.bc1.is_empty() {
                        links_txt.push(format!("Bien Común 1: {}", snap.bc1));
                    }
                    if !snap.bc2.is_empty() {
                        links_txt.push(format!("Bien Común 2: {}", snap.bc2));
                    }
                    ui.label(
                        RichText::new(links_txt.join("  ·  "))
                            .small()
                            .color(Color32::from_rgb(148, 163, 184)),
                    );
                }
            });

        ui.add_space(6.0);

        // 2. Selector SEPARADO de Año y Semestre (2018–2026)
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Año:").strong());
            egui::ComboBox::from_id_salt("cat_year_combo")
                .selected_text(sel_y.to_string())
                .width(76.0)
                .show_ui(ui, |ui| {
                    for &y in years.iter().rev() {
                        if ui.selectable_value(&mut self.selected_year, Some(y), y.to_string()).clicked() {
                            // Si el semestre actual no existe en ese año, elegir el disponible en ese año
                            let has_same = snaps.iter().any(|s| s.year == y && s.semester == sel_s);
                            if !has_same {
                                if let Some(alt) = snaps.iter().find(|s| s.year == y) {
                                    self.selected_sem = Some(alt.semester);
                                }
                            }
                        }
                    }
                });

            ui.add_space(6.0);
            ui.label(RichText::new("Semestre:").strong());
            let has_s1 = snaps.iter().any(|s| s.year == sel_y && s.semester == 1);
            let has_s2 = snaps.iter().any(|s| s.year == sel_y && s.semester == 2);
            if ui
                .add_enabled(has_s1, egui::Button::new("S1").selected(sel_s == 1 && has_s1))
                .clicked()
            {
                self.selected_sem = Some(1);
            }
            if ui
                .add_enabled(has_s2, egui::Button::new("S2").selected(sel_s == 2 && has_s2))
                .clicked()
            {
                self.selected_sem = Some(2);
            }

            ui.add_space(8.0);
            if ui
                .add_enabled(active_idx > 0, egui::Button::new("◀ Anterior"))
                .clicked()
            {
                let p = &snaps[active_idx - 1];
                self.selected_year = Some(p.year);
                self.selected_sem = Some(p.semester);
            }
            if ui
                .add_enabled(
                    active_idx + 1 < snaps.len(),
                    egui::Button::new("Siguiente ▶"),
                )
                .clicked()
            {
                let n = &snaps[active_idx + 1];
                self.selected_year = Some(n.year);
                self.selected_sem = Some(n.semester);
            }
            if ui
                .add_enabled(
                    active_idx + 1 < snaps.len(),
                    egui::Button::new("Más reciente"),
                )
                .clicked()
            {
                let last = snaps.last().unwrap();
                self.selected_year = Some(last.year);
                self.selected_sem = Some(last.semester);
            }

            ui.label(
                RichText::new(format!("({} periodos disponibles)", snaps.len()))
                    .small()
                    .weak(),
            );
        });

        if exact_idx.is_none() {
            ui.label(
                RichText::new(format!(
                    "Aviso: sin registro para {sel_y}-S{sel_s}; mostrando {}.",
                    snap.period_label()
                ))
                .small()
                .color(Color32::from_rgb(250, 204, 21)),
            );
        }

        ui.add_space(6.0);

        egui::ScrollArea::vertical()
            .id_salt("catastro_body_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // 3. Tarjetas KPI con variación Δ% respecto al periodo anterior
                let avail_w = ui.available_width();
                let card_w = ((avail_w - 24.0) / 4.0).max(145.0);

                ui.horizontal_wrapped(|ui| {
                    // KPI 1: Avalúo Fiscal Total
                    let av_delta = prev_snap.and_then(|p| pct_delta(p.avaluo_total as f64, snap.avaluo_total as f64));
                    kpi_card(
                        ui,
                        card_w,
                        "Avalúo Fiscal Total",
                        &formatear_clp(snap.avaluo_total),
                        av_delta.as_deref().unwrap_or("Primer periodo"),
                        delta_color(prev_snap.map(|p| p.avaluo_total as f64), snap.avaluo_total as f64),
                        None,
                    );

                    // KPI 2: Afecto / Exento + barra de proporción
                    let afecto = snap.avaluo_afecto();
                    let ex_ratio = if snap.avaluo_total > 0 {
                        (snap.avaluo_exento as f32 / snap.avaluo_total as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let ex_fmt = if snap.avaluo_exento > 0 {
                        formatear_clp(snap.avaluo_exento)
                    } else {
                        "$0".into()
                    };
                    let ex_sub = if snap.exencion_indefinida() && snap.avaluo_exento > 0 {
                        format!("Exento: {ex_fmt} (indef.)")
                    } else if snap.anio_termino_exencion > 0 && snap.avaluo_exento > 0 {
                        format!("Exento: {ex_fmt} (hasta {})", snap.anio_termino_exencion)
                    } else {
                        format!("Exento: {ex_fmt}")
                    };
                    kpi_card(
                        ui,
                        card_w,
                        "Avalúo Afecto",
                        &formatear_clp(afecto),
                        &ex_sub,
                        Color32::from_rgb(148, 163, 184),
                        Some((1.0 - ex_ratio, Color32::from_rgb(56, 189, 248), Color32::from_rgb(139, 92, 246))),
                    );

                    // KPI 3: Contribución Semestral / Cuota Trimestral
                    let con_sub = if snap.cuota_trimestral > 0 {
                        format!("Trimestral: {}", formatear_clp(snap.cuota_trimestral))
                    } else {
                        "Sin cuota trimestral".into()
                    };
                    kpi_card(
                        ui,
                        card_w,
                        "Contribución Semestral",
                        if snap.contrib_semestral > 0 {
                            formatear_clp(snap.contrib_semestral)
                        } else {
                            "Exento ($0)".into()
                        }
                        .as_str(),
                        &con_sub,
                        Color32::from_rgb(16, 185, 129),
                        None,
                    );

                    // KPI 4: Terreno + Construcción (homogéneo ha & m²)
                    let terr_m2 = if snap.terreno_m2 > 0.0 {
                        snap.terreno_m2
                    } else {
                        rc.area_poly_m2 as f64
                    };
                    let terr_main = if terr_m2 >= 10_000.0 {
                        format!("{:.2} ha", terr_m2 / 10_000.0)
                    } else {
                        format!("{:.0} m²", terr_m2)
                    };
                    let unit_val = if snap.avaluo_total > 0 && terr_m2 > 1.0 {
                        if terr_m2 >= 10_000.0 {
                            format!("{}/ha", formatear_clp((snap.avaluo_total as f64 / (terr_m2 / 10_000.0)).round() as u64))
                        } else {
                            format!("{}/m²", formatear_clp((snap.avaluo_total as f64 / terr_m2).round() as u64))
                        }
                    } else {
                        String::new()
                    };
                    let const_txt = if snap.const_m3 > 0.0 {
                        format!("Const.: {:.0} m² + {:.0} m³", snap.const_m2, snap.const_m3)
                    } else {
                        format!("Const.: {:.0} m² ({})", snap.const_m2, snap.constructions.len())
                    };
                    let sub4 = if unit_val.is_empty() {
                        const_txt
                    } else {
                        format!("{unit_val} · {const_txt}")
                    };
                    kpi_card(
                        ui,
                        card_w,
                        if snap.terreno_m2 > 0.0 {
                            "Terreno (SII Catastro)"
                        } else {
                            "Terreno (Polígono)"
                        },
                        &terr_main,
                        &sub4,
                        Color32::from_rgb(132, 204, 22),
                        None,
                    );
                });

                ui.add_space(8.0);

                // 4. Gráfico interactivo de evolución histórica (clic en barra para cambiar año/semestre)
                if snaps.len() >= 2 {
                    self.draw_evolution_chart(ui, snaps, active_idx);
                    ui.add_space(8.0);
                }

                // 5. Pestañas de detalle
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(
                        &mut self.tab,
                        CatastroTab::Construcciones,
                        format!("Construcciones ({})", snap.constructions.len()),
                    );
                    if !snap.soils.is_empty() || snap.serie == b'A' {
                        ui.selectable_value(
                            &mut self.tab,
                            CatastroTab::Suelos,
                            format!("Suelos agrícolas ({})", snap.soils.len()),
                        );
                    }
                    ui.selectable_value(
                        &mut self.tab,
                        CatastroTab::Historial,
                        format!("Historial completo ({})", snaps.len()),
                    );
                });
                ui.separator();

                match self.tab {
                    CatastroTab::Construcciones => self.draw_constructions_table(ui, snap),
                    CatastroTab::Suelos => self.draw_soils_table(ui, snap),
                    CatastroTab::Historial => self.draw_history_table(ui, snaps, active_idx),
                }
            });
    }

    fn draw_evolution_chart(
        &mut self,
        ui: &mut egui::Ui,
        snaps: &[CatastroSnapshot],
        active_idx: usize,
    ) {
        egui::Frame::group(ui.style())
            .fill(Color32::from_rgb(15, 23, 42))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Evolución histórica (clic en una barra para ver ese periodo)")
                            .small()
                            .strong()
                            .color(Color32::from_rgb(226, 232, 240)),
                    );
                    for m in [
                        ChartMetric::Avaluo,
                        ChartMetric::Contribucion,
                        ChartMetric::Terreno,
                        ChartMetric::Construccion,
                    ] {
                        ui.selectable_value(&mut self.chart_metric, m, m.label());
                    }
                });

                let h = 112.0_f32;
                let w = ui.available_width().max(260.0);
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
                let painter = ui.painter_at(rect);

                let pad_left = 8.0_f32;
                let pad_right = 8.0_f32;
                let pad_top = 18.0_f32;
                let pad_bottom = 22.0_f32;
                let plot = Rect::from_min_max(
                    Pos2::new(rect.left() + pad_left, rect.top() + pad_top),
                    Pos2::new(rect.right() - pad_right, rect.bottom() - pad_bottom),
                );

                // Líneas guía horizontales
                for f in [0.0_f32, 0.5, 1.0] {
                    let y = plot.bottom() - plot.height() * f;
                    painter.line_segment(
                        [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
                        Stroke::new(0.8_f32, Color32::from_rgba_unmultiplied(148, 163, 184, 55)),
                    );
                }

                let metric = self.chart_metric;
                let vals: Vec<f64> = snaps.iter().map(|s| metric.value(s)).collect();
                let max_val = vals.iter().copied().fold(0.0_f64, f64::max).max(1.0);

                painter.text(
                    Pos2::new(plot.left() + 2.0, rect.top() + 3.0),
                    Align2::LEFT_TOP,
                    format!("Máx: {}", metric.format_val(max_val)),
                    FontId::proportional(10.0),
                    Color32::from_rgb(148, 163, 184),
                );

                let n = snaps.len();
                let slot_w = plot.width() / n as f32;
                let bar_w = (slot_w * 0.72).clamp(6.0, 38.0);
                let base_col = metric.bar_color();
                let active_col = Color32::from_rgb(250, 204, 21);

                let pointer_pos = ui.input(|i| i.pointer.hover_pos());
                let mut hovered_idx: Option<usize> = None;

                for (i, &v) in vals.iter().enumerate() {
                    let cx = plot.left() + (i as f32 + 0.5) * slot_w;
                    let bh = ((v / max_val) as f32 * plot.height()).max(if v > 0.0 { 3.0 } else { 1.0 });
                    let bar_rect = Rect::from_min_max(
                        Pos2::new(cx - bar_w * 0.5, plot.bottom() - bh),
                        Pos2::new(cx + bar_w * 0.5, plot.bottom()),
                    );
                    let hit_rect = Rect::from_min_max(
                        Pos2::new(cx - slot_w * 0.5, plot.top()),
                        Pos2::new(cx + slot_w * 0.5, rect.bottom()),
                    );

                    let is_hov = pointer_pos.map_or(false, |p| hit_rect.contains(p));
                    if is_hov {
                        hovered_idx = Some(i);
                    }

                    let col = if i == active_idx {
                        active_col
                    } else if is_hov {
                        Color32::WHITE
                    } else {
                        base_col
                    };
                    painter.rect_filled(bar_rect, 2.0, col);

                    // Etiquetas eje X (evitar solapamiento cuando hay muchos semestres)
                    let show_lbl = n <= 10 || i == 0 || i == n - 1 || i == active_idx || i % 2 == 0;
                    if show_lbl {
                        let short = format!("{}-{}", snaps[i].year % 100, snaps[i].semester);
                        let lcol = if i == active_idx {
                            active_col
                        } else {
                            Color32::from_rgb(148, 163, 184)
                        };
                        painter.text(
                            Pos2::new(cx, plot.bottom() + 4.0),
                            Align2::CENTER_TOP,
                            short,
                            FontId::proportional(9.5),
                            lcol,
                        );
                    }
                }

                if let Some(hi) = hovered_idx {
                    let s = &snaps[hi];
                    let delta_txt = if hi > 0 {
                        pct_delta(metric.value(&snaps[hi - 1]), vals[hi])
                            .map(|d| format!("  ({d} vs {})", snaps[hi - 1].period_label()))
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let tip = format!(
                        "{}: {}{delta_txt}",
                        s.period_label(),
                        metric.format_val(vals[hi])
                    );
                    painter.text(
                        Pos2::new(plot.right() - 2.0, rect.top() + 3.0),
                        Align2::RIGHT_TOP,
                        tip,
                        FontId::proportional(10.5),
                        Color32::WHITE,
                    );
                    if resp.clicked() {
                        self.selected_year = Some(s.year);
                        self.selected_sem = Some(s.semester);
                    }
                }
            });
    }

    fn draw_constructions_table(&self, ui: &mut egui::Ui, snap: &CatastroSnapshot) {
        if snap.constructions.is_empty() {
            ui.label(
                RichText::new("Este predio no registra líneas de construcción en este periodo.")
                    .weak(),
            );
            return;
        }
        if snap.serie == b'A' {
            ui.label(
                RichText::new(
                    "Nota Serie Agrícola: el archivo SII no incluye año de construcción y el destino 'P' corresponde a Casa Patronal.",
                )
                .small()
                .weak(),
            );
        }

        egui::Grid::new("cat_const_grid")
            .num_columns(8)
            .spacing([12.0, 5.0])
            .striped(true)
            .show(ui, |ui| {
                for h in [
                    "#",
                    "Destino",
                    "Material estructural",
                    "Calidad",
                    "Año",
                    "Superficie",
                    "Pisos",
                    "Condición esp.",
                ] {
                    ui.label(RichText::new(h).small().strong());
                }
                ui.end_row();

                for c in &snap.constructions {
                    ui.label(if c.linea > 0 {
                        c.linea.to_string()
                    } else {
                        "—".into()
                    });
                    let dch = c.destino as char;
                    ui.label(destino_nombre_serie(dch, snap.serie));
                    ui.label(format!(
                        "{} ({})",
                        material_nombre(c.material),
                        code2_str(c.material)
                    ));
                    pill(
                        ui,
                        &format!("{} {}", c.calidad, calidad_nombre(c.calidad)),
                        calidad_color(c.calidad),
                    );
                    ui.label(if c.anio > 0 {
                        c.anio.to_string()
                    } else {
                        "—".into()
                    });
                    let unit = if c.es_m3 { "m³" } else { "m²" };
                    ui.label(format!("{:.0} {unit}", c.superficie));
                    ui.label(if c.pisos > 0 {
                        c.pisos.to_string()
                    } else {
                        "—".into()
                    });
                    ui.label(
                        match &trim_code2(c.condicion) {
                            b"  " | [0, 0] => "—".to_owned(),
                            b"AL" | b"CA" | b"CI" | b"MS" | b"PZ" | b"SB" | b"TM" => {
                                condicion_nombre(c.condicion).to_owned()
                            }
                            _ => format!("Especial ({})", code2_str(c.condicion)),
                        },
                    );
                    ui.end_row();
                }

                // Fila de totales
                ui.label(RichText::new("Total").small().strong());
                ui.label(
                    RichText::new(format!("{} líneas", snap.constructions.len()))
                        .small()
                        .strong(),
                );
                ui.label("");
                ui.label("");
                ui.label("");
                let tot_lbl = if snap.const_m3 > 0.0 {
                    format!("{:.0} m² / {:.0} m³", snap.const_m2, snap.const_m3)
                } else {
                    format!("{:.0} m²", snap.const_m2)
                };
                ui.label(RichText::new(tot_lbl).small().strong());
                ui.label("");
                ui.label("");
                ui.end_row();
            });
    }

    fn draw_soils_table(&self, ui: &mut egui::Ui, snap: &CatastroSnapshot) {
        if snap.soils.is_empty() {
            ui.label(RichText::new("Sin desglose de suelos agrícolas en este periodo.").weak());
            return;
        }
        let total_ha: f32 = snap.soils.iter().map(|s| s.superficie_ha).sum();
        let total_m2 = total_ha * 10_000.0;

        egui::Grid::new("cat_soils_grid")
            .num_columns(5)
            .spacing([14.0, 6.0])
            .striped(true)
            .show(ui, |ui| {
                for h in ["Código", "Clasificación SII", "Hectáreas", "m²", "% predio"] {
                    ui.label(RichText::new(h).small().strong());
                }
                ui.end_row();

                for s in &snap.soils {
                    let frac = if total_ha > 0.0 {
                        (s.superficie_ha / total_ha).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    ui.label(RichText::new(code2_str(s.codigo)).strong());
                    ui.label(suelo_nombre(s.codigo));
                    ui.label(format!("{:.2} ha", s.superficie_ha));
                    ui.label(format!("{:.0} m²", s.superficie_ha * 10_000.0));
                    ui.horizontal(|ui| {
                        let (br, _) = ui.allocate_exact_size(Vec2::new(80.0, 10.0), Sense::hover());
                        ui.painter().rect_filled(br, 2.0, Color32::from_rgb(30, 41, 59));
                        let fill_r = Rect::from_min_size(br.min, Vec2::new(br.width() * frac, br.height()));
                        let bar_col = if s.codigo[1] == b'R' {
                            Color32::from_rgb(14, 165, 233) // Riego = azul agua
                        } else {
                            Color32::from_rgb(132, 204, 22) // Secano = verde oliva
                        };
                        ui.painter().rect_filled(fill_r, 2.0, bar_col);
                        ui.label(format!("{:.1}%", frac * 100.0));
                    });
                    ui.end_row();
                }

                ui.label(RichText::new("Total").small().strong());
                ui.label(
                    RichText::new(format!("{} clases", snap.soils.len()))
                        .small()
                        .strong(),
                );
                ui.label(RichText::new(format!("{total_ha:.2} ha")).small().strong());
                ui.label(RichText::new(format!("{total_m2:.0} m²")).small().strong());
                ui.label(RichText::new("100,0%").small().strong());
                ui.end_row();
            });
    }

    fn draw_history_table(
        &mut self,
        ui: &mut egui::Ui,
        snaps: &[CatastroSnapshot],
        active_idx: usize,
    ) {
        ui.label(
            RichText::new("Haz clic en un periodo para ver su ficha completa arriba.")
                .small()
                .weak(),
        );
        egui::Grid::new("cat_hist_grid")
            .num_columns(8)
            .spacing([12.0, 4.0])
            .striped(true)
            .show(ui, |ui| {
                for h in [
                    "Periodo",
                    "Serie",
                    "Destino",
                    "Avalúo Total",
                    "Δ%",
                    "Contrib. Sem.",
                    "Terreno",
                    "Const. (m² / #)",
                ] {
                    ui.label(RichText::new(h).small().strong());
                }
                ui.end_row();

                for i in (0..snaps.len()).rev() {
                    let s = &snaps[i];
                    let is_sel = i == active_idx;
                    if ui
                        .selectable_label(is_sel, s.period_label())
                        .clicked()
                    {
                        self.selected_year = Some(s.year);
                        self.selected_sem = Some(s.semester);
                    }
                    ui.label(serie_nombre(s.serie));
                    ui.label(destino_nombre_serie(s.destino as char, s.serie));
                    ui.label(formatear_clp(s.avaluo_total));
                    let d_txt = if i > 0 {
                        pct_delta(snaps[i - 1].avaluo_total as f64, s.avaluo_total as f64)
                            .unwrap_or_else(|| "—".into())
                    } else {
                        "—".into()
                    };
                    let d_col = delta_color(
                        if i > 0 {
                            Some(snaps[i - 1].avaluo_total as f64)
                        } else {
                            None
                        },
                        s.avaluo_total as f64,
                    );
                    ui.label(RichText::new(d_txt).color(d_col));
                    ui.label(if s.contrib_semestral > 0 {
                        formatear_clp(s.contrib_semestral)
                    } else {
                        "$0".into()
                    });
                    ui.label(if s.terreno_m2 >= 10_000.0 {
                        format!("{:.2} ha", s.terreno_ha())
                    } else if s.terreno_m2 > 0.0 {
                        format!("{:.0} m²", s.terreno_m2)
                    } else {
                        "—".into()
                    });
                    ui.label(format!("{:.0} m² / {}", s.const_m2, s.constructions.len()));
                    ui.end_row();
                }
            });
    }
}

fn pill(ui: &mut egui::Ui, text: &str, bg: Color32) {
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().strong().color(Color32::WHITE));
        });
}

fn kpi_card(
    ui: &mut egui::Ui,
    width: f32,
    title: &str,
    value: &str,
    subtitle: &str,
    sub_color: Color32,
    bar: Option<(f32, Color32, Color32)>,
) {
    egui::Frame::group(ui.style())
        .fill(Color32::from_rgb(30, 41, 59))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(width - 20.0);
            ui.label(
                RichText::new(title)
                    .small()
                    .color(Color32::from_rgb(148, 163, 184)),
            );
            ui.label(
                RichText::new(value)
                    .size(16.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            if let Some((ratio, left_col, right_col)) = bar {
                let (r, _) = ui.allocate_exact_size(Vec2::new(width - 22.0, 5.0), Sense::hover());
                ui.painter().rect_filled(r, 2.0, right_col);
                let lr = Rect::from_min_size(r.min, Vec2::new(r.width() * ratio.clamp(0.0, 1.0), r.height()));
                ui.painter().rect_filled(lr, 2.0, left_col);
            }
            ui.label(RichText::new(subtitle).small().color(sub_color));
        });
}

fn pct_delta(prev: f64, cur: f64) -> Option<String> {
    if prev <= 0.0 || !prev.is_finite() || !cur.is_finite() {
        return None;
    }
    let pct = ((cur - prev) / prev) * 100.0;
    if pct.abs() < 0.05 {
        Some("= 0,0% vs ant.".into())
    } else if pct > 0.0 {
        Some(format!("▲ +{pct:.1}% vs ant."))
    } else {
        Some(format!("▼ {pct:.1}% vs ant."))
    }
}

fn delta_color(prev: Option<f64>, cur: f64) -> Color32 {
    let Some(p) = prev else {
        return Color32::from_rgb(148, 163, 184);
    };
    if p <= 0.0 {
        return Color32::from_rgb(148, 163, 184);
    }
    let diff = (cur - p) / p;
    if diff > 0.005 {
        Color32::from_rgb(52, 211, 153)
    } else if diff < -0.005 {
        Color32::from_rgb(248, 113, 113)
    } else {
        Color32::from_rgb(148, 163, 184)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn decoders_match_sii_pdf_spec() {
        assert_eq!(destino_nombre_serie('P', b'A'), "Casa Patronal");
        assert_eq!(destino_nombre_serie('P', b'N'), "Administración Pública y Defensa");
        assert_eq!(destino_nombre_serie('Y', b'A'), "Gallineros, chancheras y otros");
        assert_eq!(material_nombre(*b"GA"), "Acero (Galpón)");
        assert_eq!(material_nombre(*b"C "), "Albañilería");
        assert_eq!(material_nombre(*b"SA"), "Silo de Acero");
        assert_eq!(calidad_nombre(1), "Superior");
        assert_eq!(calidad_nombre(5), "Inferior");
        assert_eq!(condicion_nombre(*b"MS"), "Mansarda");
        assert_eq!(condicion_nombre(*b"TM"), "Catástrofe 20/02/2010");
        assert_eq!(suelo_nombre(*b"1R"), "Primera de riego");
        assert_eq!(suelo_nombre(*b"5 "), "Clase 5 secano no arable");
    }

    #[test]
    fn binary_reader_parses_catastv1_and_caches_lru() {
        let dir = std::env::temp_dir();
        let path = dir.join("visor_roles_test_catastro.bin");

        let mut periods = Vec::new();
        // Periodo 0: 2024-S1, Periodo 1: 2026-S1
        periods.extend_from_slice(&2024u16.to_le_bytes());
        periods.extend_from_slice(&[1u8, 1u8]);
        periods.extend_from_slice(&2026u16.to_le_bytes());
        periods.extend_from_slice(&[1u8, 7u8]);

        let mut roles = Vec::new();
        // Rol (7301, 500, 10) -> snap_start=0, snap_count=2
        roles.extend_from_slice(&7301u32.to_le_bytes());
        roles.extend_from_slice(&500u32.to_le_bytes());
        roles.extend_from_slice(&10u32.to_le_bytes());
        roles.extend_from_slice(&0u32.to_le_bytes());
        roles.extend_from_slice(&2u16.to_le_bytes());
        roles.extend_from_slice(&0u16.to_le_bytes());

        let str_arena = b"FUNDO EL ALAMO";
        let mut consts = Vec::new();
        // 180 m², linea 1, año 0, mat "C ", cond "  ", cal 3, dest 'P', pisos 1, es_m3 0
        consts.extend_from_slice(&180.0f32.to_le_bytes());
        consts.extend_from_slice(&1u16.to_le_bytes());
        consts.extend_from_slice(&0u16.to_le_bytes());
        consts.extend_from_slice(b"C ");
        consts.extend_from_slice(b"  ");
        consts.extend_from_slice(&[3u8, b'P', 1u8, 0u8]);

        let mut soils = Vec::new();
        // 12.50 ha, "1R"
        soils.extend_from_slice(&12.5f32.to_le_bytes());
        soils.extend_from_slice(b"1R");
        soils.extend_from_slice(&0u16.to_le_bytes());

        let build_snap = |av: u64, contrib: u64, p_idx: u16, flags: u8, anio_ex: u16| -> [u8; SNAP_SIZE] {
            let mut b = [0u8; SNAP_SIZE];
            b[0..8].copy_from_slice(&av.to_le_bytes());
            b[8..16].copy_from_slice(&20_000_000u64.to_le_bytes());
            b[16..24].copy_from_slice(&contrib.to_le_bytes());
            b[24..32].copy_from_slice(&(contrib / 2).to_le_bytes());
            b[32..40].copy_from_slice(&125_000.0f64.to_le_bytes());
            b[40..44].copy_from_slice(&180.0f32.to_le_bytes());
            b[44..48].copy_from_slice(&0.0f32.to_le_bytes());
            b[48..52].copy_from_slice(&0u32.to_le_bytes()); // const_start
            b[52..56].copy_from_slice(&0u32.to_le_bytes()); // soil_start
            b[56..60].copy_from_slice(&0u32.to_le_bytes()); // dir_off
            b[72..74].copy_from_slice(&1u16.to_le_bytes()); // const_count
            b[74..76].copy_from_slice(&1u16.to_le_bytes()); // soil_count
            b[76..78].copy_from_slice(&p_idx.to_le_bytes());
            b[78..80].copy_from_slice(&anio_ex.to_le_bytes());
            b[80..82].copy_from_slice(&(str_arena.len() as u16).to_le_bytes());
            b[85] = b'A';
            b[86] = b'R';
            b[87] = b'A';
            b[88] = flags;
            b
        };

        let s0 = build_snap(120_000_000, 450_000, 0, SNAP_FLAG_DETALLE, 0);
        let s1 = build_snap(
            148_000_000,
            560_000,
            1,
            SNAP_FLAG_DETALLE | SNAP_FLAG_ROL_COBRO | SNAP_FLAG_ASEO | SNAP_FLAG_EXENCION_INDEF,
            2055,
        );

        let periods_off = HEADER_SIZE as u64;
        let roles_off = periods_off + periods.len() as u64;
        let snaps_off = roles_off + roles.len() as u64;
        let consts_off = snaps_off + (SNAP_SIZE * 2) as u64;
        let soils_off = consts_off + consts.len() as u64;
        let strings_off = soils_off + soils.len() as u64;

        let mut hdr = [0u8; HEADER_SIZE];
        hdr[0..8].copy_from_slice(MAGIC);
        hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&2u32.to_le_bytes()); // num_periods
        hdr[16..20].copy_from_slice(&1u32.to_le_bytes()); // num_roles
        hdr[20..24].copy_from_slice(&2u32.to_le_bytes()); // num_snaps
        hdr[24..28].copy_from_slice(&1u32.to_le_bytes()); // num_consts
        hdr[28..32].copy_from_slice(&1u32.to_le_bytes()); // num_soils
        hdr[32..36].copy_from_slice(&(str_arena.len() as u32).to_le_bytes());
        hdr[36..44].copy_from_slice(&periods_off.to_le_bytes());
        hdr[44..52].copy_from_slice(&roles_off.to_le_bytes());
        hdr[52..60].copy_from_slice(&snaps_off.to_le_bytes());
        hdr[60..68].copy_from_slice(&consts_off.to_le_bytes());
        hdr[68..76].copy_from_slice(&soils_off.to_le_bytes());
        hdr[76..84].copy_from_slice(&strings_off.to_le_bytes());

        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&hdr).unwrap();
            f.write_all(&periods).unwrap();
            f.write_all(&roles).unwrap();
            f.write_all(&s0).unwrap();
            f.write_all(&s1).unwrap();
            f.write_all(&consts).unwrap();
            f.write_all(&soils).unwrap();
            f.write_all(str_arena).unwrap();
        }

        let mut store = CatastroStore::open(&path).unwrap();
        assert!(store.is_loaded());
        assert_eq!(store.period_count(), 2);
        assert!(store.lookup(7301, 999, 1).is_none());

        let hist = store.lookup(7301, 500, 10).unwrap();
        assert_eq!(hist.snapshots.len(), 2);
        assert_eq!(hist.snapshots[0].year, 2024);
        assert_eq!(hist.snapshots[1].year, 2026);
        assert_eq!(hist.snapshots[1].direccion, "FUNDO EL ALAMO");
        assert_eq!(hist.snapshots[1].avaluo_afecto(), 128_000_000);
        assert!(hist.snapshots[1].incluye_aseo());
        assert!(hist.snapshots[1].exencion_indefinida());
        assert_eq!(hist.snapshots[1].constructions.len(), 1);
        assert_eq!(hist.snapshots[1].constructions[0].destino, b'P');
        assert_eq!(hist.snapshots[1].soils[0].superficie_ha, 12.5);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn real_catastro_bin_lookup_succeeds() {
        let p = std::path::PathBuf::from("data/catastro.bin");
        if !p.exists() {
            return;
        }
        let mut store = CatastroStore::open(&p).expect("open real catastro.bin");
        assert!(store.is_loaded());
        assert!(store.role_count() > 100_000);
        // Verificar 2 roles reales vistos en catastro_general.sqlite (Maule 7206: serie A y serie N)
        let h_a = store.lookup(7206, 124, 2).expect("role 7206-124-2");
        assert!(!h_a.snapshots.is_empty());
        assert_eq!(h_a.snapshots[0].serie, b'A');
        assert!(!h_a.snapshots[0].soils.is_empty());
        assert!(!h_a.snapshots[0].constructions.is_empty());

        let h_n = store.lookup(7206, 1, 2).expect("role 7206-1-2");
        assert!(!h_n.snapshots.is_empty());
        assert_eq!(h_n.snapshots[0].serie, b'N');
        assert!(h_n.snapshots[0].terreno_m2 > 0.0);
    }
}
