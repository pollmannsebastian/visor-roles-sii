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
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::File;
use std::hash::{Hash, Hasher};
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
    #[cfg(test)]
    #[inline]
    pub fn avaluo_afecto(&self) -> u64 {
        self.avaluo_total.saturating_sub(self.avaluo_exento)
    }

    #[inline]
    pub fn incluye_aseo(&self) -> bool {
        (self.flags & SNAP_FLAG_ASEO) != 0
    }

    #[inline]
    pub fn exencion_indefinida(&self) -> bool {
        (self.flags & SNAP_FLAG_EXENCION_INDEF) != 0 || self.anio_termino_exencion == 2055
    }
}

// === Índice plano compacto en RAM para filtros catastrales en 1 ciclo CPU ===

pub const META_FLAG_ASEO: u8 = 1 << 0;
#[allow(dead_code)]
pub const META_FLAG_DETALLE: u8 = 1 << 1;
#[allow(dead_code)]
pub const META_FLAG_ROL_COBRO: u8 = 1 << 2;
pub const META_FLAG_EX_INDEF: u8 = 1 << 3;
pub const META_FLAG_HAS_BC: u8 = 1 << 4;
pub const META_FLAG_HAS_PADRE: u8 = 1 << 5;
pub const META_FLAG_PRESENT: u8 = 1 << 7;

pub const NO_VAR_X10: i16 = i16::MIN;

pub const MATERIAL_CODES: &[[u8; 2]] = &[
    *b"A ", *b"B ", *b"C ", *b"E ", *b"EA", *b"EB", *b"F ", *b"G ", *b"GA", *b"GB", *b"GC", *b"GE",
    *b"GF", *b"GL", *b"K ", *b"L ", *b"M ", *b"OA", *b"OB", *b"OE", *b"P ", *b"SA", *b"SB", *b"TA",
    *b"TE", *b"TL", *b"W ",
];
const MATERIAL_OTHER_BIT: u32 = 1 << 27;

pub const SOIL_CODES: &[[u8; 2]] = &[
    *b"1R", *b"2R", *b"3R", *b"4R", *b"5R", *b"6R", *b"7R", *b"8R", *b"1 ", *b"2 ", *b"3 ", *b"4 ",
    *b"5 ", *b"6 ", *b"7 ", *b"8 ",
];
pub const SOIL_OTHER_BIT: u32 = 1 << 16;
pub const SOIL_RIEGO_MASK: u32 = 0x00FF;
pub const SOIL_SECANO_MASK: u32 = 0xFF00;

pub const COND_CODES: &[[u8; 2]] = &[
    *b"AL", *b"CA", *b"CI", *b"MS", *b"PZ", *b"SB", *b"TM", *b"PC",
];
pub const COND_OTHER_BIT: u16 = 1 << 8;
pub const COND_NONE_BIT: u16 = 1 << 9;

#[inline]
pub fn material_bit(code: [u8; 2]) -> u32 {
    let n = trim_code2(code);
    for (i, &mc) in MATERIAL_CODES.iter().enumerate() {
        if n == mc {
            return 1u32 << i;
        }
    }
    MATERIAL_OTHER_BIT
}

#[inline]
pub fn soil_bit(code: [u8; 2]) -> u32 {
    let n = normalize_soil_code(code);
    for (i, &sc) in SOIL_CODES.iter().enumerate() {
        if n == sc {
            return 1u32 << i;
        }
    }
    SOIL_OTHER_BIT
}

#[inline]
pub fn cond_bit(code: [u8; 2]) -> u16 {
    let n = normalize_soil_code(code);
    if n == *b"  " {
        return COND_NONE_BIT;
    }
    for (i, &cc) in COND_CODES.iter().enumerate() {
        if n == cc {
            return 1u16 << i;
        }
    }
    COND_OTHER_BIT
}

#[inline]
pub fn calidad_bit(cal: u8) -> u8 {
    if (1..=5).contains(&cal) {
        1u8 << cal
    } else {
        1u8 << 0
    }
}

#[inline]
pub fn const_dest_bit(dest: u8) -> u32 {
    let b = dest.to_ascii_uppercase();
    if (b'A'..=b'Z').contains(&b) {
        1u32 << (b - b'A')
    } else {
        1u32 << 26
    }
}

#[inline]
fn serie_bit(s: u8) -> u8 {
    match s.to_ascii_uppercase() {
        b'A' => 1 << 0,
        b'N' => 1 << 1,
        _ => 1 << 2,
    }
}

#[inline]
fn ubic_bit(u: u8) -> u8 {
    match u.to_ascii_uppercase() {
        b'R' => 1 << 0,
        b'U' => 1 << 1,
        _ => 1 << 2,
    }
}

#[inline]
fn compute_var_x10(prev: u64, cur: u64) -> i16 {
    if prev == 0 {
        return NO_VAR_X10;
    }
    let pct_x10 = ((cur as f64 - prev as f64) / prev as f64) * 1000.0;
    if !pct_x10.is_finite() {
        NO_VAR_X10
    } else {
        pct_x10.round().clamp(-32767.0, 32767.0) as i16
    }
}

#[inline]
pub fn compute_area_diff_x10(sii_m2: f64, poly_m2: f64) -> i16 {
    if sii_m2 <= 1.0 || poly_m2 <= 1.0 || !sii_m2.is_finite() || !poly_m2.is_finite() {
        return NO_VAR_X10;
    }
    let pct_x10 = ((poly_m2 - sii_m2) / sii_m2) * 1000.0;
    if !pct_x10.is_finite() {
        NO_VAR_X10
    } else {
        pct_x10.round().clamp(-32767.0, 32767.0) as i16
    }
}

/// Metadatos compactos del último periodo (+ variación histórica y dif. polígono vs SII) por propiedad en `roles.bin`.
#[derive(Clone, Copy, Debug)]
pub struct CatastroFilterMeta {
    pub contrib_semestral: u64,
    pub avaluo_exento: u64,
    pub terreno_sii_m2: f32,
    pub const_m2: f32,
    pub const_m3: f32,
    pub mat_mask: u32,
    pub soil_mask: u32,
    pub const_dest_mask: u32,
    pub cond_mask: u16,
    pub const_count: u16,
    pub anio_const_min: u16,
    pub anio_const_max: u16,
    pub anio_termino_exencion: u16,
    pub avaluo_var_last_x10: i16,
    pub avaluo_var_total_x10: i16,
    pub area_diff_x10: i16,
    pub calidad_mask: u8,
    pub pisos_max: u8,
    pub serie: u8,
    pub ubicacion: u8,
    pub flags: u8,
}

impl Default for CatastroFilterMeta {
    fn default() -> Self {
        Self {
            contrib_semestral: 0,
            avaluo_exento: 0,
            terreno_sii_m2: 0.0,
            const_m2: 0.0,
            const_m3: 0.0,
            mat_mask: 0,
            soil_mask: 0,
            const_dest_mask: 0,
            cond_mask: 0,
            const_count: 0,
            anio_const_min: 0,
            anio_const_max: 0,
            anio_termino_exencion: 0,
            avaluo_var_last_x10: NO_VAR_X10,
            avaluo_var_total_x10: NO_VAR_X10,
            area_diff_x10: NO_VAR_X10,
            calidad_mask: 0,
            pisos_max: 0,
            serie: 0,
            ubicacion: 0,
            flags: 0,
        }
    }
}

impl CatastroFilterMeta {
    #[inline(always)]
    pub fn is_present(&self) -> bool {
        (self.flags & META_FLAG_PRESENT) != 0
    }
}

pub struct CatastroFilterIndex {
    pub meta: Vec<CatastroFilterMeta>,
    pub loaded: bool,
    #[allow(dead_code)]
    pub matched_props: usize,
    pub period_count: usize,
    pub latest_period_label: String,
    pub present_mat_mask: u32,
    pub present_soil_mask: u32,
    pub present_cond_mask: u16,
    pub present_cal_mask: u8,
    pub present_const_dest_mask: u32,
}

impl CatastroFilterIndex {
    pub fn empty() -> Self {
        Self {
            meta: Vec::new(),
            loaded: false,
            matched_props: 0,
            period_count: 0,
            latest_period_label: String::new(),
            present_mat_mask: 0,
            present_soil_mask: 0,
            present_cond_mask: 0,
            present_cal_mask: 0,
            present_const_dest_mask: 0,
        }
    }

    #[inline(always)]
    pub fn get(&self, prop_idx: u32) -> Option<&CatastroFilterMeta> {
        self.meta.get(prop_idx as usize)
    }

    #[allow(dead_code)]
    pub fn approx_memory_mb(&self) -> f64 {
        (self.meta.len() * std::mem::size_of::<CatastroFilterMeta>()) as f64 / (1024.0 * 1024.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresenceFilter {
    All,
    WithCatastro,
    WithoutCatastro,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExencionFilter {
    All,
    ConExencion,
    SinExencion,
    Indefinida,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum VarMode {
    LastVsPrev,
    TotalHistory,
}

/// Estado completo de todos los filtros catastrales (bitmasks O(1) + texto de inputs).
pub struct CatastroFilterState {
    // Estado catastral / serie / ubicación / flags
    pub presence: PresenceFilter,
    pub serie_mask: u8, // bit0=A, bit1=N, bit2=otro (default 0x07)
    pub ubic_mask: u8,  // bit0=R, bit1=U, bit2=otro (default 0x07)
    pub aseo_only: bool,
    pub bc_only: bool,
    pub padre_only: bool,
    // Fiscal: contribuciones y exenciones
    pub contrib_min_str: String,
    pub contrib_max_str: String,
    pub contrib_min: u64,
    pub contrib_max: u64,
    pub exencion_mode: ExencionFilter,
    pub anio_ex_min_str: String,
    pub anio_ex_max_str: String,
    pub anio_ex_min: u16,
    pub anio_ex_max: u16,
    // Terreno SII
    pub terr_sii_ha: bool,
    pub terr_sii_min_str: String,
    pub terr_sii_max_str: String,
    pub terr_sii_min_m2: f32,
    pub terr_sii_max_m2: f32,
    // Variación de avalúo (%)
    pub var_mode: VarMode,
    pub var_min_str: String,
    pub var_max_str: String,
    pub var_min_x10: i16,
    pub var_max_x10: i16,
    // Diferencia porcentual entre superficie real del polígono y terreno SII
    pub area_diff_abs: bool,
    pub area_diff_min_str: String,
    pub area_diff_max_str: String,
    pub area_diff_min_x10: i16,
    pub area_diff_max_x10: i16,
    // Construcciones
    pub const_cnt_min_str: String,
    pub const_cnt_max_str: String,
    pub const_cnt_min: u16,
    pub const_cnt_max: u16,
    pub const_m2_min_str: String,
    pub const_m2_max_str: String,
    pub const_m2_min: f32,
    pub const_m2_max: f32,
    pub const_m3_min_str: String,
    pub const_m3_max_str: String,
    pub const_m3_min: f32,
    pub const_m3_max: f32,
    pub anio_const_min_str: String,
    pub anio_const_max_str: String,
    pub anio_const_min: u16,
    pub anio_const_max: u16,
    pub pisos_min_str: String,
    pub pisos_max_str: String,
    pub pisos_min: u8,
    pub pisos_max: u8,
    pub cal_mask: u8,
    pub mat_mask: u32,
    pub cond_mask: u16,
    pub const_dest_mask: u32,
    // Suelos agrícolas
    pub soil_mask: u32,
}

impl Default for CatastroFilterState {
    fn default() -> Self {
        Self {
            presence: PresenceFilter::All,
            serie_mask: 0x07,
            ubic_mask: 0x07,
            aseo_only: false,
            bc_only: false,
            padre_only: false,
            contrib_min_str: String::new(),
            contrib_max_str: String::new(),
            contrib_min: 0,
            contrib_max: u64::MAX,
            exencion_mode: ExencionFilter::All,
            anio_ex_min_str: String::new(),
            anio_ex_max_str: String::new(),
            anio_ex_min: 0,
            anio_ex_max: u16::MAX,
            terr_sii_ha: true,
            terr_sii_min_str: String::new(),
            terr_sii_max_str: String::new(),
            terr_sii_min_m2: 0.0,
            terr_sii_max_m2: f32::INFINITY,
            var_mode: VarMode::LastVsPrev,
            var_min_str: String::new(),
            var_max_str: String::new(),
            var_min_x10: i16::MIN,
            var_max_x10: i16::MAX,
            area_diff_abs: false,
            area_diff_min_str: String::new(),
            area_diff_max_str: String::new(),
            area_diff_min_x10: i16::MIN,
            area_diff_max_x10: i16::MAX,
            const_cnt_min_str: String::new(),
            const_cnt_max_str: String::new(),
            const_cnt_min: 0,
            const_cnt_max: u16::MAX,
            const_m2_min_str: String::new(),
            const_m2_max_str: String::new(),
            const_m2_min: 0.0,
            const_m2_max: f32::INFINITY,
            const_m3_min_str: String::new(),
            const_m3_max_str: String::new(),
            const_m3_min: 0.0,
            const_m3_max: f32::INFINITY,
            anio_const_min_str: String::new(),
            anio_const_max_str: String::new(),
            anio_const_min: 0,
            anio_const_max: u16::MAX,
            pisos_min_str: String::new(),
            pisos_max_str: String::new(),
            pisos_min: 0,
            pisos_max: u8::MAX,
            cal_mask: u8::MAX,
            mat_mask: u32::MAX,
            cond_mask: u16::MAX,
            const_dest_mask: u32::MAX,
            soil_mask: u32::MAX,
        }
    }
}

impl CatastroFilterState {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn sync_parsed(&mut self) {
        self.contrib_min = parse_clp_str(&self.contrib_min_str).unwrap_or(0);
        self.contrib_max = parse_clp_str(&self.contrib_max_str).unwrap_or(u64::MAX);
        self.anio_ex_min = parse_u16_str(&self.anio_ex_min_str).unwrap_or(0);
        self.anio_ex_max = parse_u16_str(&self.anio_ex_max_str).unwrap_or(u16::MAX);
        self.terr_sii_min_m2 =
            parse_area_str(&self.terr_sii_min_str, self.terr_sii_ha).unwrap_or(0.0);
        self.terr_sii_max_m2 =
            parse_area_str(&self.terr_sii_max_str, self.terr_sii_ha).unwrap_or(f32::INFINITY);
        self.var_min_x10 = parse_pct_x10_str(&self.var_min_str).unwrap_or(i16::MIN);
        self.var_max_x10 = parse_pct_x10_str(&self.var_max_str).unwrap_or(i16::MAX);
        self.area_diff_min_x10 = parse_pct_x10_str(&self.area_diff_min_str).unwrap_or(i16::MIN);
        self.area_diff_max_x10 = parse_pct_x10_str(&self.area_diff_max_str).unwrap_or(i16::MAX);
        self.const_cnt_min = parse_u16_str(&self.const_cnt_min_str).unwrap_or(0);
        self.const_cnt_max = parse_u16_str(&self.const_cnt_max_str).unwrap_or(u16::MAX);
        self.const_m2_min = parse_f32_str(&self.const_m2_min_str).unwrap_or(0.0);
        self.const_m2_max = parse_f32_str(&self.const_m2_max_str).unwrap_or(f32::INFINITY);
        self.const_m3_min = parse_f32_str(&self.const_m3_min_str).unwrap_or(0.0);
        self.const_m3_max = parse_f32_str(&self.const_m3_max_str).unwrap_or(f32::INFINITY);
        self.anio_const_min = parse_u16_str(&self.anio_const_min_str).unwrap_or(0);
        self.anio_const_max = parse_u16_str(&self.anio_const_max_str).unwrap_or(u16::MAX);
        self.pisos_min = parse_u16_str(&self.pisos_min_str)
            .map(|v| v.min(255) as u8)
            .unwrap_or(0);
        self.pisos_max = parse_u16_str(&self.pisos_max_str)
            .map(|v| v.min(255) as u8)
            .unwrap_or(u8::MAX);
    }

    #[inline(always)]
    pub fn has_fiscal_filter(&self) -> bool {
        self.presence != PresenceFilter::All
            || self.serie_mask != 0x07
            || self.ubic_mask != 0x07
            || self.aseo_only
            || self.bc_only
            || self.padre_only
            || self.contrib_min > 0
            || self.contrib_max < u64::MAX
            || self.exencion_mode != ExencionFilter::All
            || self.anio_ex_min > 0
            || self.anio_ex_max < u16::MAX
            || self.terr_sii_min_m2 > 0.0
            || self.terr_sii_max_m2.is_finite()
    }

    #[inline(always)]
    pub fn has_var_filter(&self) -> bool {
        self.var_min_x10 > i16::MIN || self.var_max_x10 < i16::MAX
    }

    #[inline(always)]
    pub fn has_area_diff_filter(&self) -> bool {
        self.area_diff_min_x10 > i16::MIN || self.area_diff_max_x10 < i16::MAX
    }

    #[inline(always)]
    pub fn has_const_filter(&self) -> bool {
        self.const_cnt_min > 0
            || self.const_cnt_max < u16::MAX
            || self.const_m2_min > 0.0
            || self.const_m2_max.is_finite()
            || self.const_m3_min > 0.0
            || self.const_m3_max.is_finite()
            || self.anio_const_min > 0
            || self.anio_const_max < u16::MAX
            || self.pisos_min > 0
            || self.pisos_max < u8::MAX
            || self.cal_mask != u8::MAX
            || self.mat_mask != u32::MAX
            || self.cond_mask != u16::MAX
            || self.const_dest_mask != u32::MAX
    }

    #[inline(always)]
    pub fn has_soil_filter(&self) -> bool {
        self.soil_mask != u32::MAX
    }

    #[inline(always)]
    pub fn is_active(&self) -> bool {
        self.has_fiscal_filter()
            || self.has_var_filter()
            || self.has_area_diff_filter()
            || self.has_const_filter()
            || self.has_soil_filter()
    }

    pub fn active_group_count(&self) -> usize {
        let mut n = 0usize;
        if self.has_fiscal_filter() {
            n += 1;
        }
        if self.has_var_filter() {
            n += 1;
        }
        if self.has_area_diff_filter() {
            n += 1;
        }
        if self.has_const_filter() {
            n += 1;
        }
        if self.has_soil_filter() {
            n += 1;
        }
        n
    }

    pub fn hash_into(&self, h: &mut impl Hasher) {
        self.presence.hash(h);
        self.serie_mask.hash(h);
        self.ubic_mask.hash(h);
        self.aseo_only.hash(h);
        self.bc_only.hash(h);
        self.padre_only.hash(h);
        self.contrib_min.hash(h);
        self.contrib_max.hash(h);
        self.exencion_mode.hash(h);
        self.anio_ex_min.hash(h);
        self.anio_ex_max.hash(h);
        self.terr_sii_min_m2.to_bits().hash(h);
        self.terr_sii_max_m2.to_bits().hash(h);
        self.var_mode.hash(h);
        self.var_min_x10.hash(h);
        self.var_max_x10.hash(h);
        self.area_diff_abs.hash(h);
        self.area_diff_min_x10.hash(h);
        self.area_diff_max_x10.hash(h);
        self.const_cnt_min.hash(h);
        self.const_cnt_max.hash(h);
        self.const_m2_min.to_bits().hash(h);
        self.const_m2_max.to_bits().hash(h);
        self.const_m3_min.to_bits().hash(h);
        self.const_m3_max.to_bits().hash(h);
        self.anio_const_min.hash(h);
        self.anio_const_max.hash(h);
        self.pisos_min.hash(h);
        self.pisos_max.hash(h);
        self.cal_mask.hash(h);
        self.mat_mask.hash(h);
        self.cond_mask.hash(h);
        self.const_dest_mask.hash(h);
        self.soil_mask.hash(h);
    }

    /// Evaluación ultrarrápida (~3–10 ciclos CPU) de un predio contra todos los filtros catastrales.
    #[inline(always)]
    pub fn matches(&self, m: &CatastroFilterMeta) -> bool {
        match self.presence {
            PresenceFilter::WithoutCatastro => return !m.is_present(),
            PresenceFilter::WithCatastro => {
                if !m.is_present() {
                    return false;
                }
            }
            PresenceFilter::All => {
                if !m.is_present() {
                    return false;
                }
            }
        }

        if self.serie_mask != 0x07 && (serie_bit(m.serie) & self.serie_mask) == 0 {
            return false;
        }
        if self.ubic_mask != 0x07 && (ubic_bit(m.ubicacion) & self.ubic_mask) == 0 {
            return false;
        }
        if self.aseo_only && (m.flags & META_FLAG_ASEO) == 0 {
            return false;
        }
        if self.bc_only && (m.flags & META_FLAG_HAS_BC) == 0 {
            return false;
        }
        if self.padre_only && (m.flags & META_FLAG_HAS_PADRE) == 0 {
            return false;
        }
        if m.contrib_semestral < self.contrib_min || m.contrib_semestral > self.contrib_max {
            return false;
        }
        match self.exencion_mode {
            ExencionFilter::All => {}
            ExencionFilter::ConExencion => {
                if m.avaluo_exento == 0 {
                    return false;
                }
            }
            ExencionFilter::SinExencion => {
                if m.avaluo_exento > 0 {
                    return false;
                }
            }
            ExencionFilter::Indefinida => {
                if m.avaluo_exento == 0 || (m.flags & META_FLAG_EX_INDEF) == 0 {
                    return false;
                }
            }
        }
        if self.anio_ex_min > 0 || self.anio_ex_max < u16::MAX {
            if m.anio_termino_exencion == 0
                || m.anio_termino_exencion < self.anio_ex_min
                || m.anio_termino_exencion > self.anio_ex_max
            {
                return false;
            }
        }
        if self.terr_sii_min_m2 > 0.0 || self.terr_sii_max_m2.is_finite() {
            if m.terreno_sii_m2 <= 0.0
                || m.terreno_sii_m2 < self.terr_sii_min_m2
                || m.terreno_sii_m2 > self.terr_sii_max_m2
            {
                return false;
            }
        }

        if self.var_min_x10 > i16::MIN || self.var_max_x10 < i16::MAX {
            let v = match self.var_mode {
                VarMode::LastVsPrev => m.avaluo_var_last_x10,
                VarMode::TotalHistory => m.avaluo_var_total_x10,
            };
            if v == NO_VAR_X10 || v < self.var_min_x10 || v > self.var_max_x10 {
                return false;
            }
        }
        if self.area_diff_min_x10 > i16::MIN || self.area_diff_max_x10 < i16::MAX {
            let d = m.area_diff_x10;
            if d == NO_VAR_X10 {
                return false;
            }
            let cmp_v = if self.area_diff_abs {
                d.saturating_abs()
            } else {
                d
            };
            if cmp_v < self.area_diff_min_x10 || cmp_v > self.area_diff_max_x10 {
                return false;
            }
        }

        if m.const_count < self.const_cnt_min || m.const_count > self.const_cnt_max {
            return false;
        }
        if m.const_m2 < self.const_m2_min || m.const_m2 > self.const_m2_max {
            return false;
        }
        if m.const_m3 < self.const_m3_min || m.const_m3 > self.const_m3_max {
            return false;
        }
        if self.anio_const_min > 0 || self.anio_const_max < u16::MAX {
            if m.anio_const_max == 0
                || m.anio_const_max < self.anio_const_min
                || m.anio_const_min > self.anio_const_max
            {
                return false;
            }
        }
        if self.pisos_min > 0 || self.pisos_max < u8::MAX {
            if m.pisos_max < self.pisos_min || m.pisos_max > self.pisos_max {
                return false;
            }
        }
        if self.cal_mask != u8::MAX && (m.calidad_mask & self.cal_mask) == 0 {
            return false;
        }
        if self.mat_mask != u32::MAX && (m.mat_mask & self.mat_mask) == 0 {
            return false;
        }
        if self.cond_mask != u16::MAX && (m.cond_mask & self.cond_mask) == 0 {
            return false;
        }
        if self.const_dest_mask != u32::MAX && (m.const_dest_mask & self.const_dest_mask) == 0 {
            return false;
        }
        if self.soil_mask != u32::MAX && (m.soil_mask & self.soil_mask) == 0 {
            return false;
        }
        true
    }
}

fn parse_clp_str(raw: &str) -> Option<u64> {
    let s = raw.trim().trim_start_matches('$').trim();
    if s.is_empty() {
        return None;
    }
    let up = s.to_ascii_uppercase();
    let (num_part, mult): (&str, f64) = if let Some(p) = up.strip_suffix("MM") {
        (p.trim(), 1_000_000.0)
    } else if let Some(p) = up.strip_suffix('M') {
        (p.trim(), 1_000_000.0)
    } else if let Some(p) = up.strip_suffix('B') {
        (p.trim(), 1_000_000_000.0)
    } else if let Some(p) = up.strip_suffix('K') {
        (p.trim(), 1_000.0)
    } else {
        let digits: String = up.chars().filter(|c| c.is_ascii_digit()).collect();
        return digits.parse::<u64>().ok();
    };
    let clean = num_part.replace(' ', "").replace(',', ".");
    let val = clean.parse::<f64>().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    Some((val * mult).round() as u64)
}

fn parse_u16_str(raw: &str) -> Option<u16> {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u16>().ok()
}

fn parse_f32_str(raw: &str) -> Option<f32> {
    let s = raw.trim().replace(' ', "");
    if s.is_empty() {
        return None;
    }
    let norm = if s.contains(',') {
        s.replace('.', "").replace(',', ".")
    } else {
        s
    };
    let v = norm.parse::<f32>().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some(v)
}

fn parse_area_str(raw: &str, in_ha: bool) -> Option<f32> {
    let s = raw.trim().replace(' ', "");
    if s.is_empty() {
        return None;
    }
    let norm = if s.contains(',') {
        s.replace('.', "").replace(',', ".")
    } else if !in_ha {
        let dots = s.matches('.').count();
        if dots > 1
            || (dots == 1
                && s.split('.').nth(1).map_or(false, |f| f.len() == 3)
                && s.split('.').next().map_or(false, |i| !i.is_empty() && i != "0"))
        {
            s.replace('.', "")
        } else {
            s
        }
    } else {
        s
    };
    let v = norm.parse::<f32>().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some(if in_ha { v * 10_000.0 } else { v })
}

fn parse_pct_x10_str(raw: &str) -> Option<i16> {
    let s = raw.trim().trim_end_matches('%').replace(' ', "").replace(',', ".");
    if s.is_empty() || s == "-" || s == "+" {
        return None;
    }
    let v = s.parse::<f64>().ok()?;
    if !v.is_finite() {
        return None;
    }
    Some((v * 10.0).round().clamp(-32767.0, 32767.0) as i16)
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

#[derive(Clone, Debug)]
struct CatastroFileHeader {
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
}

enum CatastroBackend {
    Empty,
    SingleFile {
        file: File,
        hdr: CatastroFileHeader,
    },
    Sharded {
        shards: HashMap<u32, (std::path::PathBuf, CatastroFileHeader)>,
        periods: Vec<CatastroPeriod>,
        total_roles: u32,
    },
}

pub struct CatastroStore {
    backend: CatastroBackend,
    cache: VecDeque<((u32, u32, u32), Option<RoleHistory>)>,
}

fn read_catastro_header(f: &mut File, path: &Path) -> Result<CatastroFileHeader, String> {
    let mut hdr = [0u8; HEADER_SIZE];
    f.read_exact(&mut hdr)
        .map_err(|e| format!("Cabecera inválida en {}: {e}", path.display()))?;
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

    Ok(CatastroFileHeader {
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
    })
}

fn file_u64_sig(path: &Path) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let meta = std::fs::metadata(path).ok();
    let sz = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mt = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    sz.hash(&mut h);
    mt.hash(&mut h);
    h.finish()
}

fn save_fidx(
    path: &Path,
    roles_sig: u64,
    cat_sig: u64,
    cat_idx: &CatastroFilterIndex,
    sib_idx: &SiblingIndex,
) -> Result<(), String> {
    use std::io::{BufWriter, Write};
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("fidx.tmp");
    let f = File::create(&tmp).map_err(|e| format!("fidx create: {e}"))?;
    let mut w = BufWriter::with_capacity(256 * 1024, f);
    let lbl = cat_idx.latest_period_label.as_bytes();
    w.write_all(b"CATFIDX1").map_err(|e| format!("{e}"))?;
    w.write_all(&1u32.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&roles_sig.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&cat_sig.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(cat_idx.meta.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(cat_idx.matched_props as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(cat_idx.period_count as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&cat_idx.present_mat_mask.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&cat_idx.present_soil_mask.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&cat_idx.present_cond_mask.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&[cat_idx.present_cal_mask, 0u8]).map_err(|e| format!("{e}"))?;
    w.write_all(&cat_idx.present_const_dest_mask.to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(lbl.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(sib_idx.ranges.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(&(sib_idx.entries.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
    w.write_all(lbl).map_err(|e| format!("{e}"))?;
    for m in &cat_idx.meta {
        w.write_all(&m.contrib_semestral.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.avaluo_exento.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.terreno_sii_m2.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.const_m2.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.const_m3.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.mat_mask.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.soil_mask.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.const_dest_mask.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.cond_mask.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.const_count.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.anio_const_min.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.anio_const_max.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.anio_termino_exencion.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.avaluo_var_last_x10.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.avaluo_var_total_x10.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&m.area_diff_x10.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&[m.calidad_mask, m.pisos_max, m.serie, m.ubicacion, m.flags]).map_err(|e| format!("{e}"))?;
    }
    for &(st, cnt) in &sib_idx.ranges {
        w.write_all(&st.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&cnt.to_le_bytes()).map_err(|e| format!("{e}"))?;
    }
    for ent in &sib_idx.entries {
        w.write_all(&ent.prop_idx.to_le_bytes()).map_err(|e| format!("{e}"))?;
        let r: u8 = match ent.reason {
            SiblingReason::Padre => 0,
            SiblingReason::BienComun => 1,
            SiblingReason::Direccion => 2,
        };
        w.write_all(&[r]).map_err(|e| format!("{e}"))?;
    }
    w.flush().map_err(|e| format!("{e}"))?;
    drop(w);
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("fidx rename: {e}"))?;
    Ok(())
}

fn load_fidx(
    path: &Path,
    expected_roles_sig: u64,
    expected_cat_sig: u64,
    expected_props: usize,
) -> Option<(CatastroFilterIndex, SiblingIndex)> {
    let b = std::fs::read(path).ok()?;
    if b.len() < 64 || &b[0..8] != b"CATFIDX1" {
        return None;
    }
    let mut off = 8usize;
    let ru8 = |buf: &[u8], o: &mut usize| -> Option<u8> {
        let v = *buf.get(*o)?;
        *o += 1;
        Some(v)
    };
    let ru16 = |buf: &[u8], o: &mut usize| -> Option<u16> {
        let v = u16::from_le_bytes(buf.get(*o..*o + 2)?.try_into().ok()?);
        *o += 2;
        Some(v)
    };
    let ri16 = |buf: &[u8], o: &mut usize| -> Option<i16> {
        let v = i16::from_le_bytes(buf.get(*o..*o + 2)?.try_into().ok()?);
        *o += 2;
        Some(v)
    };
    let ru32 = |buf: &[u8], o: &mut usize| -> Option<u32> {
        let v = u32::from_le_bytes(buf.get(*o..*o + 4)?.try_into().ok()?);
        *o += 4;
        Some(v)
    };
    let ru64 = |buf: &[u8], o: &mut usize| -> Option<u64> {
        let v = u64::from_le_bytes(buf.get(*o..*o + 8)?.try_into().ok()?);
        *o += 8;
        Some(v)
    };
    let rf32 = |buf: &[u8], o: &mut usize| -> Option<f32> {
        let v = f32::from_le_bytes(buf.get(*o..*o + 4)?.try_into().ok()?);
        *o += 4;
        Some(v)
    };

    if ru32(&b, &mut off)? != 1 {
        return None;
    }
    if ru64(&b, &mut off)? != expected_roles_sig {
        return None;
    }
    if ru64(&b, &mut off)? != expected_cat_sig {
        return None;
    }
    let n_props = ru32(&b, &mut off)? as usize;
    if n_props != expected_props {
        return None;
    }
    let matched_props = ru32(&b, &mut off)? as usize;
    let period_count = ru32(&b, &mut off)? as usize;
    let present_mat_mask = ru32(&b, &mut off)?;
    let present_soil_mask = ru32(&b, &mut off)?;
    let present_cond_mask = ru16(&b, &mut off)?;
    let present_cal_mask = ru8(&b, &mut off)?;
    let _pad = ru8(&b, &mut off)?;
    let present_const_dest_mask = ru32(&b, &mut off)?;
    let lbl_len = ru32(&b, &mut off)? as usize;
    let n_ranges = ru32(&b, &mut off)? as usize;
    let n_entries = ru32(&b, &mut off)? as usize;
    if n_ranges != n_props {
        return None;
    }
    let latest_period_label = std::str::from_utf8(b.get(off..off.checked_add(lbl_len)?)?).ok()?.to_owned();
    off += lbl_len;

    let mut meta = Vec::with_capacity(n_props);
    for _ in 0..n_props {
        meta.push(CatastroFilterMeta {
            contrib_semestral: ru64(&b, &mut off)?,
            avaluo_exento: ru64(&b, &mut off)?,
            terreno_sii_m2: rf32(&b, &mut off)?,
            const_m2: rf32(&b, &mut off)?,
            const_m3: rf32(&b, &mut off)?,
            mat_mask: ru32(&b, &mut off)?,
            soil_mask: ru32(&b, &mut off)?,
            const_dest_mask: ru32(&b, &mut off)?,
            cond_mask: ru16(&b, &mut off)?,
            const_count: ru16(&b, &mut off)?,
            anio_const_min: ru16(&b, &mut off)?,
            anio_const_max: ru16(&b, &mut off)?,
            anio_termino_exencion: ru16(&b, &mut off)?,
            avaluo_var_last_x10: ri16(&b, &mut off)?,
            avaluo_var_total_x10: ri16(&b, &mut off)?,
            area_diff_x10: ri16(&b, &mut off)?,
            calidad_mask: ru8(&b, &mut off)?,
            pisos_max: ru8(&b, &mut off)?,
            serie: ru8(&b, &mut off)?,
            ubicacion: ru8(&b, &mut off)?,
            flags: ru8(&b, &mut off)?,
        });
    }
    let mut ranges = Vec::with_capacity(n_ranges);
    for _ in 0..n_ranges {
        ranges.push((ru32(&b, &mut off)?, ru16(&b, &mut off)?));
    }
    let mut entries = Vec::with_capacity(n_entries);
    for _ in 0..n_entries {
        let prop_idx = ru32(&b, &mut off)?;
        let reason = match ru8(&b, &mut off)? {
            0 => SiblingReason::Padre,
            1 => SiblingReason::BienComun,
            _ => SiblingReason::Direccion,
        };
        entries.push(SiblingEntry { prop_idx, reason });
    }
    if off != b.len() {
        return None;
    }
    Some((
        CatastroFilterIndex {
            meta,
            loaded: true,
            matched_props,
            period_count,
            latest_period_label,
            present_mat_mask,
            present_soil_mask,
            present_cond_mask,
            present_cal_mask,
            present_const_dest_mask,
        },
        SiblingIndex { ranges, entries },
    ))
}

impl CatastroStore {
    pub fn empty() -> Self {
        Self {
            backend: CatastroBackend::Empty,
            cache: VecDeque::new(),
        }
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        let mut f = File::open(path)
            .map_err(|e| format!("No se pudo abrir {}: {e}", path.display()))?;
        let hdr = read_catastro_header(&mut f, path)?;
        Ok(Self {
            backend: CatastroBackend::SingleFile { file: f, hdr },
            cache: VecDeque::with_capacity(LRU_CAPACITY),
        })
    }

    /// Abre catastro sharded por comuna (`comunas/<KEY>/catastro.cbin`) con **0 file handles abiertos en reposo**.
    pub fn open_sharded(comunas_dir: &Path, active: &[crate::data::ActiveComunaEntry]) -> Self {
        let mut shards: HashMap<u32, (std::path::PathBuf, CatastroFileHeader)> = HashMap::new();
        let mut period_map: BTreeMap<(u16, u8), u8> = BTreeMap::new();
        let mut total_roles = 0u32;
        for ent in active {
            let p = comunas_dir.join(&ent.key).join("catastro.cbin");
            if !p.exists() {
                continue;
            }
            if let Ok(mut f) = File::open(&p) {
                if let Ok(hdr) = read_catastro_header(&mut f, &p) {
                    for per in &hdr.periods {
                        *period_map.entry((per.year, per.semester)).or_insert(0) |= per.flags;
                    }
                    total_roles = total_roles.saturating_add(hdr.num_roles);
                    shards.insert(ent.code, (p, hdr));
                }
            }
        }
        if shards.is_empty() {
            return Self::empty();
        }
        let periods: Vec<CatastroPeriod> = period_map
            .into_iter()
            .map(|((year, semester), flags)| CatastroPeriod { year, semester, flags })
            .collect();
        Self {
            backend: CatastroBackend::Sharded {
                shards,
                periods,
                total_roles,
            },
            cache: VecDeque::with_capacity(LRU_CAPACITY),
        }
    }

    #[inline]
    pub fn is_loaded(&self) -> bool {
        !matches!(self.backend, CatastroBackend::Empty)
    }

    #[inline]
    pub fn period_count(&self) -> usize {
        match &self.backend {
            CatastroBackend::Empty => 0,
            CatastroBackend::SingleFile { hdr, .. } => hdr.periods.len(),
            CatastroBackend::Sharded { periods, .. } => periods.len(),
        }
    }

    #[inline]
    pub fn role_count(&self) -> u32 {
        match &self.backend {
            CatastroBackend::Empty => 0,
            CatastroBackend::SingleFile { hdr, .. } => hdr.num_roles,
            CatastroBackend::Sharded { total_roles, .. } => *total_roles,
        }
    }

    /// Construye en 1 pasada secuencial (~30 ms para ~193k roles, sin leer la arena de strings)
    /// un índice plano compacto en RAM para filtrar por cualquier variable catastral en 1 ciclo CPU.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn build_filter_index(
        &mut self,
        prop_role_keys: &[(u32, u32, u32)],
        prop_poly_areas: &[f32],
    ) -> CatastroFilterIndex {
        let CatastroBackend::SingleFile { file: ref mut f, ref hdr } = self.backend else {
            return CatastroFilterIndex::empty();
        };
        if hdr.num_roles == 0 || prop_role_keys.is_empty() {
            return CatastroFilterIndex::empty();
        }

        // Sumar área de polígonos por ROL único para comparar justamente contra `terreno_sii_m2`
        let mut poly_sum_by_role: HashMap<(u32, u32, u32), f64> =
            HashMap::with_capacity(prop_role_keys.len());
        if prop_poly_areas.len() == prop_role_keys.len() {
            for (&k, &a) in prop_role_keys.iter().zip(prop_poly_areas.iter()) {
                if a > 0.0 && a.is_finite() {
                    *poly_sum_by_role.entry(k).or_insert(0.0) += a as f64;
                }
            }
        }

        let mut roles_raw = vec![0u8; hdr.num_roles as usize * ROLE_IDX_SIZE];
        let mut snaps_raw = vec![0u8; hdr.num_snaps as usize * SNAP_SIZE];
        let mut consts_raw = vec![0u8; hdr.num_consts as usize * CONST_SIZE];
        let mut soils_raw = vec![0u8; hdr.num_soils as usize * SOIL_SIZE];

        if f.seek(SeekFrom::Start(hdr.roles_off)).is_err()
            || f.read_exact(&mut roles_raw).is_err()
            || f.seek(SeekFrom::Start(hdr.snaps_off)).is_err()
            || f.read_exact(&mut snaps_raw).is_err()
        {
            return CatastroFilterIndex::empty();
        }
        if !consts_raw.is_empty()
            && (f.seek(SeekFrom::Start(hdr.consts_off)).is_err()
                || f.read_exact(&mut consts_raw).is_err())
        {
            return CatastroFilterIndex::empty();
        }
        if !soils_raw.is_empty()
            && (f.seek(SeekFrom::Start(hdr.soils_off)).is_err()
                || f.read_exact(&mut soils_raw).is_err())
        {
            return CatastroFilterIndex::empty();
        }

        let mut meta = Vec::with_capacity(prop_role_keys.len());
        let mut matched_props = 0usize;
        let mut present_mat_mask = 0u32;
        let mut present_soil_mask = 0u32;
        let mut present_cond_mask = 0u16;
        let mut present_cal_mask = 0u8;
        let mut present_const_dest_mask = 0u32;

        // Evitar recalcular el mismo rol si `prop_role_keys` tiene polígonos repetidos consecutivos
        let n_roles = hdr.num_roles as usize;
        for &target in prop_role_keys {
            let mut lo = 0usize;
            let mut hi = n_roles;
            let mut found: Option<(u32, u16)> = None;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let off = mid * ROLE_IDX_SIZE;
                let k = (
                    rd_u32(&roles_raw, off),
                    rd_u32(&roles_raw, off + 4),
                    rd_u32(&roles_raw, off + 8),
                );
                match k.cmp(&target) {
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                    std::cmp::Ordering::Equal => {
                        found = Some((rd_u32(&roles_raw, off + 12), rd_u16(&roles_raw, off + 16)));
                        break;
                    }
                }
            }

            let Some((snap_start, snap_count)) = found else {
                meta.push(CatastroFilterMeta::default());
                continue;
            };
            if snap_count == 0 || snap_start.saturating_add(snap_count as u32) > hdr.num_snaps {
                meta.push(CatastroFilterMeta::default());
                continue;
            }

            let last_idx = (snap_start + snap_count as u32 - 1) as usize;
            let sb = &snaps_raw[last_idx * SNAP_SIZE..(last_idx + 1) * SNAP_SIZE];

            let avaluo_total = rd_u64(sb, 0);
            let avaluo_exento = rd_u64(sb, 8);
            let contrib_semestral = rd_u64(sb, 16);
            let terreno_sii_m2 = rd_f64(sb, 32) as f32;
            let const_m2 = rd_f32(sb, 40);
            let const_m3 = rd_f32(sb, 44);
            let const_start = rd_u32(sb, 48) as usize;
            let soil_start = rd_u32(sb, 52) as usize;
            let const_count = rd_u16(sb, 72);
            let soil_count = rd_u16(sb, 74);
            let anio_termino_exencion = rd_u16(sb, 78);
            let bc1_len = sb[82];
            let bc2_len = sb[83];
            let padre_len = sb[84];
            let serie = sb[85];
            let ubicacion = sb[86];
            let raw_flags = sb[88];

            let mut flags = (raw_flags & 0x0F) | META_FLAG_PRESENT;
            if anio_termino_exencion == 2055 {
                flags |= META_FLAG_EX_INDEF;
            }
            if bc1_len > 0 || bc2_len > 0 {
                flags |= META_FLAG_HAS_BC;
            }
            if padre_len > 0 {
                flags |= META_FLAG_HAS_PADRE;
            }

            let (var_last, var_total) = if snap_count >= 2 {
                let first_idx = snap_start as usize;
                let prev_idx = last_idx - 1;
                let first_av = rd_u64(&snaps_raw, first_idx * SNAP_SIZE);
                let prev_av = rd_u64(&snaps_raw, prev_idx * SNAP_SIZE);
                (
                    compute_var_x10(prev_av, avaluo_total),
                    compute_var_x10(first_av, avaluo_total),
                )
            } else {
                (NO_VAR_X10, NO_VAR_X10)
            };

            let mut mat_mask = 0u32;
            let mut cond_mask = 0u16;
            let mut cal_mask = 0u8;
            let mut const_dest_mask = 0u32;
            let mut anio_const_min = u16::MAX;
            let mut anio_const_max = 0u16;
            let mut pisos_max = 0u8;

            if const_count > 0 && const_start.saturating_add(const_count as usize) <= hdr.num_consts as usize {
                for ci in const_start..const_start + const_count as usize {
                    let cb = &consts_raw[ci * CONST_SIZE..(ci + 1) * CONST_SIZE];
                    let anio = rd_u16(cb, 6);
                    let mat = [cb[8], cb[9]];
                    let cond = [cb[10], cb[11]];
                    let cal = cb[12];
                    let dest = cb[13];
                    let pisos = cb[14];

                    mat_mask |= material_bit(mat);
                    cond_mask |= cond_bit(cond);
                    cal_mask |= calidad_bit(cal);
                    const_dest_mask |= const_dest_bit(dest);
                    if anio > 0 {
                        anio_const_min = anio_const_min.min(anio);
                        anio_const_max = anio_const_max.max(anio);
                    }
                    if pisos > pisos_max {
                        pisos_max = pisos;
                    }
                }
            }
            if anio_const_min == u16::MAX {
                anio_const_min = 0;
            }

            let mut soil_mask = 0u32;
            if soil_count > 0 && soil_start.saturating_add(soil_count as usize) <= hdr.num_soils as usize {
                for si in soil_start..soil_start + soil_count as usize {
                    let slb = &soils_raw[si * SOIL_SIZE..(si + 1) * SOIL_SIZE];
                    soil_mask |= soil_bit([slb[4], slb[5]]);
                }
            }

            present_mat_mask |= mat_mask;
            present_soil_mask |= soil_mask;
            present_cond_mask |= cond_mask;
            present_cal_mask |= cal_mask;
            present_const_dest_mask |= const_dest_mask;
            matched_props += 1;

            let poly_sum_m2 = poly_sum_by_role.get(&target).copied().unwrap_or(0.0);
            let area_diff_x10 = compute_area_diff_x10(terreno_sii_m2 as f64, poly_sum_m2);

            meta.push(CatastroFilterMeta {
                contrib_semestral,
                avaluo_exento,
                terreno_sii_m2,
                const_m2,
                const_m3,
                mat_mask,
                soil_mask,
                const_dest_mask,
                cond_mask,
                const_count,
                anio_const_min,
                anio_const_max,
                anio_termino_exencion,
                avaluo_var_last_x10: var_last,
                avaluo_var_total_x10: var_total,
                area_diff_x10,
                calidad_mask: cal_mask,
                pisos_max,
                serie,
                ubicacion,
                flags,
            });
        }

        let latest_period_label = hdr
            .periods
            .last()
            .map(|p| p.short_label())
            .unwrap_or_default();

        CatastroFilterIndex {
            meta,
            loaded: true,
            matched_props,
            period_count: hdr.periods.len(),
            latest_period_label,
            present_mat_mask,
            present_soil_mask,
            present_cond_mask,
            present_cal_mask,
            present_const_dest_mask,
        }
    }

    /// Construye el índice de **Paños hermanos** en 1 sola pasada secuencial (~15 ms)
    /// combinando `Rol Padre`, `Bien Común 1/2` (desde `catastro.bin`) y dirección específica
    /// compartida dentro de la misma `(comuna, manzana)` (máx 25 para evitar localidades genéricas).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn build_sibling_index(
        &mut self,
        prop_role_keys: &[(u32, u32, u32)],
        prop_dirs: &[&str],
    ) -> SiblingIndex {
        let n_props = prop_role_keys.len();
        if n_props == 0 {
            return SiblingIndex::empty();
        }

        // Mapa de rol único -> primer prop_idx (evita repetir duplicados de multi-polígono)
        let mut role_to_first: HashMap<(u32, u32, u32), u32> = HashMap::with_capacity(n_props);
        for (i, &k) in prop_role_keys.iter().enumerate() {
            role_to_first.entry(k).or_insert(i as u32);
        }

        let mut by_padre: HashMap<String, Vec<u32>> = HashMap::new();
        let mut by_bc: HashMap<String, Vec<u32>> = HashMap::new();
        let mut by_dir: HashMap<(u32, u32, String), Vec<u32>> = HashMap::new();

        // 1. Direcciones específicas desde roles.bin (misma comuna + manzana)
        for (&(com, man, _pred), &first_idx) in &role_to_first {
            let norm = normalize_sibling_dir(prop_dirs.get(first_idx as usize).copied().unwrap_or(""));
            if norm.len() >= 8 {
                by_dir.entry((com, man, norm)).or_default().push(first_idx);
            }
        }

        // 2. Rol Padre y Bien Común 1/2 desde catastro.bin (lectura secuencial única)
        if let CatastroBackend::SingleFile { file: ref mut f, ref hdr } = self.backend {
            if hdr.num_roles > 0 && hdr.num_snaps > 0 {
                let mut roles_raw = vec![0u8; hdr.num_roles as usize * ROLE_IDX_SIZE];
                let mut snaps_raw = vec![0u8; hdr.num_snaps as usize * SNAP_SIZE];
                let mut str_arena = vec![0u8; hdr.strings_len as usize];
                if f.seek(SeekFrom::Start(hdr.roles_off)).is_ok()
                    && f.read_exact(&mut roles_raw).is_ok()
                    && f.seek(SeekFrom::Start(hdr.snaps_off)).is_ok()
                    && f.read_exact(&mut snaps_raw).is_ok()
                    && (str_arena.is_empty()
                        || (f.seek(SeekFrom::Start(hdr.strings_off)).is_ok()
                            && f.read_exact(&mut str_arena).is_ok()))
                {
                    let slice_str = |off: u32, len: usize| -> Option<&str> {
                        if len == 0 {
                            return None;
                        }
                        let s = off as usize;
                        let e = s.saturating_add(len);
                        if e > str_arena.len() {
                            return None;
                        }
                        std::str::from_utf8(&str_arena[s..e]).ok().map(|t| t.trim()).filter(|t| !t.is_empty())
                    };

                    for ri in 0..hdr.num_roles as usize {
                        let off = ri * ROLE_IDX_SIZE;
                        let k = (
                            rd_u32(&roles_raw, off),
                            rd_u32(&roles_raw, off + 4),
                            rd_u32(&roles_raw, off + 8),
                        );
                        let Some(&first_idx) = role_to_first.get(&k) else {
                            continue;
                        };
                        let snap_start = rd_u32(&roles_raw, off + 12);
                        let snap_count = rd_u16(&roles_raw, off + 16);
                        if snap_count == 0
                            || snap_start.saturating_add(snap_count as u32) > hdr.num_snaps
                        {
                            continue;
                        }
                        let last_idx = (snap_start + snap_count as u32 - 1) as usize;
                        let sb = &snaps_raw[last_idx * SNAP_SIZE..(last_idx + 1) * SNAP_SIZE];
                        let bc1_off = rd_u32(sb, 60);
                        let bc2_off = rd_u32(sb, 64);
                        let padre_off = rd_u32(sb, 68);
                        let bc1_len = sb[82] as usize;
                        let bc2_len = sb[83] as usize;
                        let padre_len = sb[84] as usize;

                        if let Some(pad) = slice_str(padre_off, padre_len) {
                            by_padre.entry(pad.to_owned()).or_default().push(first_idx);
                        }
                        if let Some(b1) = slice_str(bc1_off, bc1_len) {
                            by_bc.entry(b1.to_owned()).or_default().push(first_idx);
                        }
                        if let Some(b2) = slice_str(bc2_off, bc2_len) {
                            by_bc.entry(b2.to_owned()).or_default().push(first_idx);
                        }
                    }
                }
            }
        }

        // 3. Construir listas compactas deduplicadas por prioridad (Padre > BC > Dir.)
        let mut temp: HashMap<u32, Vec<SiblingEntry>> = HashMap::new();
        let mut add_group = |members: &[u32], reason: SiblingReason, max_group: usize| {
            if members.len() < 2 || members.len() > max_group {
                return;
            }
            for &a in members {
                let list = temp.entry(a).or_default();
                for &b in members {
                    if a == b || list.len() >= 60 {
                        continue;
                    }
                    if !list.iter().any(|e| e.prop_idx == b) {
                        list.push(SiblingEntry {
                            prop_idx: b,
                            reason,
                        });
                    }
                }
            }
        };

        for grp in by_padre.values() {
            add_group(grp, SiblingReason::Padre, 80);
        }
        for grp in by_bc.values() {
            add_group(grp, SiblingReason::BienComun, 80);
        }
        for grp in by_dir.values() {
            add_group(grp, SiblingReason::Direccion, 25);
        }

        let mut entries: Vec<SiblingEntry> = Vec::new();
        let mut first_range: HashMap<u32, (u32, u16)> = HashMap::with_capacity(temp.len());
        let mut keys_sorted: Vec<u32> = temp.keys().copied().collect();
        keys_sorted.sort_unstable();
        for fk in keys_sorted {
            if let Some(list) = temp.remove(&fk) {
                let start = entries.len() as u32;
                let cnt = list.len().min(u16::MAX as usize) as u16;
                entries.extend_from_slice(&list[..cnt as usize]);
                first_range.insert(fk, (start, cnt));
            }
        }

        let mut ranges = Vec::with_capacity(n_props);
        for k in prop_role_keys {
            if let Some(&first_idx) = role_to_first.get(k) {
                ranges.push(first_range.get(&first_idx).copied().unwrap_or((0, 0)));
            } else {
                ranges.push((0, 0));
            }
        }

        SiblingIndex { ranges, entries }
    }

    /// Lectura única de `catastro.bin` + construcción paralela de `CatastroFilterIndex` y `SiblingIndex`.
    /// Reduce a la mitad el I/O de disco y aprovecha todos los núcleos de CPU al abrir o recargar datos.
    pub fn build_filter_and_sibling_indices_from_path(
        path: &Path,
        prop_role_keys: &[(u32, u32, u32)],
        prop_poly_areas: &[f32],
        prop_dirs: &[String],
    ) -> (CatastroFilterIndex, SiblingIndex) {
        Self::build_filter_and_sibling_indices_from_path_opts(
            path,
            prop_role_keys,
            prop_poly_areas,
            prop_dirs,
            true,
        )
    }

    /// Igual que `build_filter_and_sibling_indices_from_path`, pero permite ejecutar en 1 hilo
    /// cuando ya corre dentro de un pool paralelo por comuna (evita sobre-suscripción de hilos).
    pub fn build_filter_and_sibling_indices_from_path_opts(
        path: &Path,
        prop_role_keys: &[(u32, u32, u32)],
        prop_poly_areas: &[f32],
        prop_dirs: &[String],
        parallel: bool,
    ) -> (CatastroFilterIndex, SiblingIndex) {
        let n_props = prop_role_keys.len();
        if n_props == 0 || !path.exists() {
            return (CatastroFilterIndex::empty(), SiblingIndex::empty());
        }
        let Ok(mut store) = Self::open(path) else {
            return (CatastroFilterIndex::empty(), SiblingIndex::empty());
        };
        let CatastroBackend::SingleFile { file: ref mut f, ref hdr } = store.backend else {
            return (CatastroFilterIndex::empty(), SiblingIndex::empty());
        };
        if hdr.num_roles == 0 {
            return (CatastroFilterIndex::empty(), SiblingIndex::empty());
        }

        // 1. Leer todas las tablas UNA sola vez
        let mut roles_raw = vec![0u8; hdr.num_roles as usize * ROLE_IDX_SIZE];
        let mut snaps_raw = vec![0u8; hdr.num_snaps as usize * SNAP_SIZE];
        let mut consts_raw = vec![0u8; hdr.num_consts as usize * CONST_SIZE];
        let mut soils_raw = vec![0u8; hdr.num_soils as usize * SOIL_SIZE];
        let mut str_arena = vec![0u8; hdr.strings_len as usize];

        if f.seek(SeekFrom::Start(hdr.roles_off)).is_err()
            || f.read_exact(&mut roles_raw).is_err()
            || f.seek(SeekFrom::Start(hdr.snaps_off)).is_err()
            || f.read_exact(&mut snaps_raw).is_err()
        {
            return (CatastroFilterIndex::empty(), SiblingIndex::empty());
        }
        if !consts_raw.is_empty()
            && (f.seek(SeekFrom::Start(hdr.consts_off)).is_err()
                || f.read_exact(&mut consts_raw).is_err())
        {
            return (CatastroFilterIndex::empty(), SiblingIndex::empty());
        }
        if !soils_raw.is_empty()
            && (f.seek(SeekFrom::Start(hdr.soils_off)).is_err()
                || f.read_exact(&mut soils_raw).is_err())
        {
            return (CatastroFilterIndex::empty(), SiblingIndex::empty());
        }
        let str_ok = str_arena.is_empty()
            || (f.seek(SeekFrom::Start(hdr.strings_off)).is_ok()
                && f.read_exact(&mut str_arena).is_ok());

        let num_roles = hdr.num_roles as usize;
        let num_snaps = hdr.num_snaps;
        let num_consts = hdr.num_consts as usize;
        let num_soils = hdr.num_soils as usize;

        // 2. Sumar área de polígonos por ROL único
        let mut poly_sum_by_role: HashMap<(u32, u32, u32), f64> = HashMap::with_capacity(n_props);
        if prop_poly_areas.len() == n_props {
            for (&k, &a) in prop_role_keys.iter().zip(prop_poly_areas.iter()) {
                if a > 0.0 && a.is_finite() {
                    *poly_sum_by_role.entry(k).or_insert(0.0) += a as f64;
                }
            }
        }

        // 3. Construir CatastroFilterIndex + SiblingIndex (evita anidar hilos si ya hay paralelismo externo)
        let workers = if parallel {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .min(8)
                .max(1)
        } else {
            1
        };
        let chunk_sz = ((n_props + workers - 1) / workers).max(1);

        let mut meta = vec![CatastroFilterMeta::default(); n_props];
        let mut matched_props = 0usize;
        let mut present_mat_mask = 0u32;
        let mut present_soil_mask = 0u32;
        let mut present_cond_mask = 0u16;
        let mut present_cal_mask = 0u8;
        let mut present_const_dest_mask = 0u32;

        let sib_idx = std::thread::scope(|scope| {
            let sib_handle = scope.spawn(|| {
                let mut role_to_first: HashMap<(u32, u32, u32), u32> = HashMap::with_capacity(n_props);
                for (i, &k) in prop_role_keys.iter().enumerate() {
                    role_to_first.entry(k).or_insert(i as u32);
                }
                let mut by_padre: HashMap<String, Vec<u32>> = HashMap::new();
                let mut by_bc: HashMap<String, Vec<u32>> = HashMap::new();
                let mut by_dir: HashMap<(u32, u32, String), Vec<u32>> = HashMap::new();

                for (&(com, man, _pred), &first_idx) in &role_to_first {
                    let norm = normalize_sibling_dir(
                        prop_dirs.get(first_idx as usize).map(|s| s.as_str()).unwrap_or(""),
                    );
                    if norm.len() >= 8 {
                        by_dir.entry((com, man, norm)).or_default().push(first_idx);
                    }
                }
                if str_ok {
                    let slice_str = |off: u32, len: usize| -> Option<&str> {
                        if len == 0 {
                            return None;
                        }
                        let s = off as usize;
                        let e = s.saturating_add(len);
                        if e > str_arena.len() {
                            return None;
                        }
                        std::str::from_utf8(&str_arena[s..e]).ok().map(|t| t.trim()).filter(|t| !t.is_empty())
                    };
                    for ri in 0..num_roles {
                        let off = ri * ROLE_IDX_SIZE;
                        let k = (rd_u32(&roles_raw, off), rd_u32(&roles_raw, off + 4), rd_u32(&roles_raw, off + 8));
                        let Some(&first_idx) = role_to_first.get(&k) else { continue };
                        let snap_start = rd_u32(&roles_raw, off + 12);
                        let snap_count = rd_u16(&roles_raw, off + 16);
                        if snap_count == 0 || snap_start.saturating_add(snap_count as u32) > num_snaps {
                            continue;
                        }
                        let last_idx = (snap_start + snap_count as u32 - 1) as usize;
                        let sb = &snaps_raw[last_idx * SNAP_SIZE..(last_idx + 1) * SNAP_SIZE];
                        if let Some(pad) = slice_str(rd_u32(sb, 68), sb[84] as usize) {
                            by_padre.entry(pad.to_owned()).or_default().push(first_idx);
                        }
                        if let Some(b1) = slice_str(rd_u32(sb, 60), sb[82] as usize) {
                            by_bc.entry(b1.to_owned()).or_default().push(first_idx);
                        }
                        if let Some(b2) = slice_str(rd_u32(sb, 64), sb[83] as usize) {
                            by_bc.entry(b2.to_owned()).or_default().push(first_idx);
                        }
                    }
                }
                let mut temp: HashMap<u32, Vec<SiblingEntry>> = HashMap::new();
                let mut add_group = |members: &[u32], reason: SiblingReason, max_group: usize| {
                    if members.len() < 2 || members.len() > max_group {
                        return;
                    }
                    for &a in members {
                        let list = temp.entry(a).or_default();
                        for &b in members {
                            if a == b || list.len() >= 60 {
                                continue;
                            }
                            if !list.iter().any(|e| e.prop_idx == b) {
                                list.push(SiblingEntry { prop_idx: b, reason });
                            }
                        }
                    }
                };
                for grp in by_padre.values() { add_group(grp, SiblingReason::Padre, 80); }
                for grp in by_bc.values() { add_group(grp, SiblingReason::BienComun, 80); }
                for grp in by_dir.values() { add_group(grp, SiblingReason::Direccion, 25); }

                let mut entries: Vec<SiblingEntry> = Vec::new();
                let mut first_range: HashMap<u32, (u32, u16)> = HashMap::with_capacity(temp.len());
                let mut keys_sorted: Vec<u32> = temp.keys().copied().collect();
                keys_sorted.sort_unstable();
                for fk in keys_sorted {
                    if let Some(list) = temp.remove(&fk) {
                        let start = entries.len() as u32;
                        let cnt = list.len().min(u16::MAX as usize) as u16;
                        entries.extend_from_slice(&list[..cnt as usize]);
                        first_range.insert(fk, (start, cnt));
                    }
                }
                let mut ranges = Vec::with_capacity(n_props);
                for k in prop_role_keys {
                    if let Some(&first_idx) = role_to_first.get(k) {
                        ranges.push(first_range.get(&first_idx).copied().unwrap_or((0, 0)));
                    } else {
                        ranges.push((0, 0));
                    }
                }
                SiblingIndex { ranges, entries }
            });

            let mut handles = Vec::new();
            for (meta_c, keys_c) in meta.chunks_mut(chunk_sz).zip(prop_role_keys.chunks(chunk_sz)) {
                let roles_raw = &roles_raw;
                let snaps_raw = &snaps_raw;
                let consts_raw = &consts_raw;
                let soils_raw = &soils_raw;
                let poly_sum_by_role = &poly_sum_by_role;
                handles.push(scope.spawn(move || {
                    let mut loc_matched = 0usize;
                    let mut l_mat = 0u32;
                    let mut l_soil = 0u32;
                    let mut l_cond = 0u16;
                    let mut l_cal = 0u8;
                    let mut l_cdest = 0u32;

                    for (slot, &target) in meta_c.iter_mut().zip(keys_c.iter()) {
                        let mut lo = 0usize;
                        let mut hi = num_roles;
                        let mut found: Option<(u32, u16)> = None;
                        while lo < hi {
                            let mid = lo + (hi - lo) / 2;
                            let off = mid * ROLE_IDX_SIZE;
                            let k = (rd_u32(roles_raw, off), rd_u32(roles_raw, off + 4), rd_u32(roles_raw, off + 8));
                            match k.cmp(&target) {
                                std::cmp::Ordering::Less => lo = mid + 1,
                                std::cmp::Ordering::Greater => hi = mid,
                                std::cmp::Ordering::Equal => {
                                    found = Some((rd_u32(roles_raw, off + 12), rd_u16(roles_raw, off + 16)));
                                    break;
                                }
                            }
                        }
                        let Some((snap_start, snap_count)) = found else { continue };
                        if snap_count == 0 || snap_start.saturating_add(snap_count as u32) > num_snaps {
                            continue;
                        }
                        let last_idx = (snap_start + snap_count as u32 - 1) as usize;
                        let sb = &snaps_raw[last_idx * SNAP_SIZE..(last_idx + 1) * SNAP_SIZE];
                        let avaluo_total = rd_u64(sb, 0);
                        let avaluo_exento = rd_u64(sb, 8);
                        let contrib_semestral = rd_u64(sb, 16);
                        let terreno_sii_m2 = rd_f64(sb, 32) as f32;
                        let const_m2 = rd_f32(sb, 40);
                        let const_m3 = rd_f32(sb, 44);
                        let const_start = rd_u32(sb, 48) as usize;
                        let soil_start = rd_u32(sb, 52) as usize;
                        let const_count = rd_u16(sb, 72);
                        let soil_count = rd_u16(sb, 74);
                        let anio_termino_exencion = rd_u16(sb, 78);
                        let bc1_len = sb[82];
                        let bc2_len = sb[83];
                        let padre_len = sb[84];
                        let serie = sb[85];
                        let ubicacion = sb[86];
                        let raw_flags = sb[88];
                        let mut flags = (raw_flags & 0x0F) | META_FLAG_PRESENT;
                        if anio_termino_exencion == 2055 { flags |= META_FLAG_EX_INDEF; }
                        if bc1_len > 0 || bc2_len > 0 { flags |= META_FLAG_HAS_BC; }
                        if padre_len > 0 { flags |= META_FLAG_HAS_PADRE; }

                        let (var_last, var_total) = if snap_count >= 2 {
                            let first_av = rd_u64(snaps_raw, snap_start as usize * SNAP_SIZE);
                            let prev_av = rd_u64(snaps_raw, (last_idx - 1) * SNAP_SIZE);
                            (compute_var_x10(prev_av, avaluo_total), compute_var_x10(first_av, avaluo_total))
                        } else {
                            (NO_VAR_X10, NO_VAR_X10)
                        };
                        let mut mat_mask = 0u32;
                        let mut cond_mask = 0u16;
                        let mut cal_mask = 0u8;
                        let mut const_dest_mask = 0u32;
                        let mut anio_const_min = u16::MAX;
                        let mut anio_const_max = 0u16;
                        let mut pisos_max = 0u8;
                        if const_count > 0 && const_start.saturating_add(const_count as usize) <= num_consts {
                            for ci in const_start..const_start + const_count as usize {
                                let cb = &consts_raw[ci * CONST_SIZE..(ci + 1) * CONST_SIZE];
                                let anio = rd_u16(cb, 6);
                                mat_mask |= material_bit([cb[8], cb[9]]);
                                cond_mask |= cond_bit([cb[10], cb[11]]);
                                cal_mask |= calidad_bit(cb[12]);
                                const_dest_mask |= const_dest_bit(cb[13]);
                                if anio > 0 {
                                    anio_const_min = anio_const_min.min(anio);
                                    anio_const_max = anio_const_max.max(anio);
                                }
                                if cb[14] > pisos_max { pisos_max = cb[14]; }
                            }
                        }
                        if anio_const_min == u16::MAX { anio_const_min = 0; }
                        let mut soil_mask = 0u32;
                        if soil_count > 0 && soil_start.saturating_add(soil_count as usize) <= num_soils {
                            for si in soil_start..soil_start + soil_count as usize {
                                let slb = &soils_raw[si * SOIL_SIZE..(si + 1) * SOIL_SIZE];
                                soil_mask |= soil_bit([slb[4], slb[5]]);
                            }
                        }
                        l_mat |= mat_mask;
                        l_soil |= soil_mask;
                        l_cond |= cond_mask;
                        l_cal |= cal_mask;
                        l_cdest |= const_dest_mask;
                        loc_matched += 1;
                        let poly_sum_m2 = poly_sum_by_role.get(&target).copied().unwrap_or(0.0);
                        *slot = CatastroFilterMeta {
                            contrib_semestral,
                            avaluo_exento,
                            terreno_sii_m2,
                            const_m2,
                            const_m3,
                            mat_mask,
                            soil_mask,
                            const_dest_mask,
                            cond_mask,
                            const_count,
                            anio_const_min,
                            anio_const_max,
                            anio_termino_exencion,
                            avaluo_var_last_x10: var_last,
                            avaluo_var_total_x10: var_total,
                            area_diff_x10: compute_area_diff_x10(terreno_sii_m2 as f64, poly_sum_m2),
                            calidad_mask: cal_mask,
                            pisos_max,
                            serie,
                            ubicacion,
                            flags,
                        };
                    }
                    (loc_matched, l_mat, l_soil, l_cond, l_cal, l_cdest)
                }));
            }
            for h in handles {
                if let Ok((lm, mat, soil, cond, cal, cdest)) = h.join() {
                    matched_props += lm;
                    present_mat_mask |= mat;
                    present_soil_mask |= soil;
                    present_cond_mask |= cond;
                    present_cal_mask |= cal;
                    present_const_dest_mask |= cdest;
                }
            }
            sib_handle.join().unwrap_or_else(|_| SiblingIndex::empty())
        });
        let latest_period_label = hdr
            .periods
            .last()
            .map(|p| p.short_label())
            .unwrap_or_default();
        let cat_idx = CatastroFilterIndex {
            meta,
            loaded: true,
            matched_props,
            period_count: hdr.periods.len(),
            latest_period_label,
            present_mat_mask,
            present_soil_mask,
            present_cond_mask,
            present_cal_mask,
            present_const_dest_mask,
        };
        (cat_idx, sib_idx)
    }

    /// Construye y persiste el índice `catastro.fidx` (`CATFIDX1`) para una sola comuna.
    pub fn build_and_save_comuna_fidx(
        cbin_path: &Path,
        roles_sig: u64,
        prop_role_keys: &[(u32, u32, u32)],
        prop_poly_areas: &[f32],
        prop_dirs: &[String],
        out_fidx: &Path,
    ) -> Result<(), String> {
        let (cat_idx, sib_idx) = Self::build_filter_and_sibling_indices_from_path_opts(
            cbin_path,
            prop_role_keys,
            prop_poly_areas,
            prop_dirs,
            false,
        );
        let cat_sig = file_u64_sig(cbin_path);
        save_fidx(out_fidx, roles_sig, cat_sig, &cat_idx, &sib_idx)
    }

    /// Carga en paralelo los índices `catastro.fidx` precalculados por comuna (y solo recalcula
    /// una comuna si su `.fidx` falta o caducó). Arranca instantáneo incluso con Todo Chile.
    pub fn load_or_build_filter_and_sibling_indices_sharded(
        comunas_dir: &Path,
        active: &[crate::data::ActiveComunaEntry],
        prop_role_keys: &[(u32, u32, u32)],
        prop_poly_areas: &[f32],
        prop_dirs: &[String],
    ) -> (CatastroFilterIndex, SiblingIndex) {
        let n_props = prop_role_keys.len();
        if active.is_empty() || n_props == 0 {
            return (CatastroFilterIndex::empty(), SiblingIndex::empty());
        }
        // Calcular rangos [start..end) por comuna en el Dataset ensamblado
        let mut slices: Vec<(usize, usize)> = Vec::with_capacity(active.len());
        let mut cursor = 0usize;
        for ent in active {
            let end = cursor.saturating_add(ent.num_props as usize).min(n_props);
            slices.push((cursor, end));
            cursor = end;
        }

        let n_com = active.len();
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(8)
            .min(n_com)
            .max(1);
        let slots: std::sync::Mutex<Vec<Option<(CatastroFilterIndex, SiblingIndex)>>> =
            std::sync::Mutex::new(Vec::with_capacity(n_com));
        {
            let mut g = slots.lock().unwrap();
            for _ in 0..n_com {
                g.push(None);
            }
        }
        let next_i = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..workers {
                let next_i = &next_i;
                let slots = &slots;
                let slices = &slices;
                s.spawn(move || loop {
                    let i = next_i.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= n_com {
                        break;
                    }
                    let (st, en) = slices[i];
                    let cnt = en.saturating_sub(st);
                    if cnt == 0 {
                        continue;
                    }
                    let cdir = comunas_dir.join(&active[i].key);
                    let cbin_p = cdir.join("catastro.cbin");
                    if !cbin_p.exists() {
                        continue;
                    }
                    let fidx_p = cdir.join("catastro.fidx");
                    let roles_p = cdir.join("roles.rc2");
                    let roles_sig = file_u64_sig(&roles_p);
                    let cat_sig = file_u64_sig(&cbin_p);
                    let pair = if let Some(cached) = load_fidx(&fidx_p, roles_sig, cat_sig, cnt) {
                        cached
                    } else {
                        let built = Self::build_filter_and_sibling_indices_from_path(
                            &cbin_p,
                            &prop_role_keys[st..en],
                            &prop_poly_areas[st..en],
                            &prop_dirs[st..en],
                        );
                        let _ = save_fidx(&fidx_p, roles_sig, cat_sig, &built.0, &built.1);
                        built
                    };
                    if let Ok(mut g) = slots.lock() {
                        g[i] = Some(pair);
                    }
                });
            }
        });

        let results = slots.into_inner().unwrap_or_default();
        let mut meta = vec![CatastroFilterMeta::default(); n_props];
        let mut matched_props = 0usize;
        let mut period_count = 0usize;
        let mut latest_period_label = String::new();
        let mut present_mat_mask = 0u32;
        let mut present_soil_mask = 0u32;
        let mut present_cond_mask = 0u16;
        let mut present_cal_mask = 0u8;
        let mut present_const_dest_mask = 0u32;
        let mut sib_ranges = vec![(0u32, 0u16); n_props];
        let mut sib_entries = Vec::<SiblingEntry>::new();
        let mut any_loaded = false;

        for (i, opt) in results.into_iter().enumerate() {
            let Some((ci, si)) = opt else { continue };
            let (st, en) = slices[i];
            let cnt = en.saturating_sub(st);
            if ci.meta.len() != cnt {
                continue;
            }
            any_loaded = true;
            meta[st..en].copy_from_slice(&ci.meta);
            matched_props += ci.matched_props;
            if ci.period_count > period_count {
                period_count = ci.period_count;
            }
            if ci.latest_period_label > latest_period_label {
                latest_period_label = ci.latest_period_label;
            }
            present_mat_mask |= ci.present_mat_mask;
            present_soil_mask |= ci.present_soil_mask;
            present_cond_mask |= ci.present_cond_mask;
            present_cal_mask |= ci.present_cal_mask;
            present_const_dest_mask |= ci.present_const_dest_mask;

            let e_base = sib_entries.len() as u32;
            let p_base = st as u32;
            for (li, &(rs, rc)) in si.ranges.iter().enumerate() {
                if li < cnt && rc > 0 {
                    sib_ranges[st + li] = (rs + e_base, rc);
                }
            }
            for ent in si.entries {
                sib_entries.push(SiblingEntry {
                    prop_idx: ent.prop_idx + p_base,
                    reason: ent.reason,
                });
            }
        }

        if !any_loaded {
            return (CatastroFilterIndex::empty(), SiblingIndex::empty());
        }
        (
            CatastroFilterIndex {
                meta,
                loaded: true,
                matched_props,
                period_count,
                latest_period_label,
                present_mat_mask,
                present_soil_mask,
                present_cond_mask,
                present_cal_mask,
                present_const_dest_mask,
            },
            SiblingIndex {
                ranges: sib_ranges,
                entries: sib_entries,
            },
        )
    }

    #[allow(dead_code)]
    #[inline]
    pub fn periods(&self) -> &[CatastroPeriod] {
        match &self.backend {
            CatastroBackend::Empty => &[],
            CatastroBackend::SingleFile { hdr, .. } => &hdr.periods,
            CatastroBackend::Sharded { periods, .. } => periods,
        }
    }

    pub fn period_range_label(&self) -> String {
        let ps = self.periods();
        match (ps.first(), ps.last()) {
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
        if !self.is_loaded() {
            return None;
        }
        let key = (comuna, manzana, predio);

        if let Some(pos) = self.cache.iter().position(|(k, _)| *k == key) {
            // Mover al frente (LRU)
            let entry = self.cache.remove(pos).unwrap();
            self.cache.push_front(entry);
            return self.cache.front().and_then(|(_, v)| v.as_ref());
        }

        let loaded = match &mut self.backend {
            CatastroBackend::Empty => None,
            CatastroBackend::SingleFile { file, hdr } => {
                if hdr.num_roles == 0 {
                    None
                } else {
                    Self::read_role_from_file(file, hdr, key)
                }
            }
            CatastroBackend::Sharded { shards, .. } => {
                let (path, hdr) = shards.get(&comuna)?;
                if hdr.num_roles == 0 {
                    None
                } else {
                    let mut f = File::open(path).ok()?;
                    Self::read_role_from_file(&mut f, hdr, key)
                }
            }
        };
        if self.cache.len() >= LRU_CAPACITY {
            self.cache.pop_back();
        }
        self.cache.push_front((key, loaded));
        self.cache.front().and_then(|(_, v)| v.as_ref())
    }

    fn read_role_from_file(
        f: &mut File,
        hdr: &CatastroFileHeader,
        target: (u32, u32, u32),
    ) -> Option<RoleHistory> {
        let mut lo = 0u64;
        let mut hi = hdr.num_roles as u64;
        let mut row = [0u8; ROLE_IDX_SIZE];
        let mut found: Option<(u32, u16)> = None;

        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            f.seek(SeekFrom::Start(hdr.roles_off + mid * ROLE_IDX_SIZE as u64))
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
            || snap_start.saturating_add(snap_count as u32) > hdr.num_snaps
        {
            return None;
        }

        let mut snaps_raw = vec![0u8; snap_count as usize * SNAP_SIZE];
        f.seek(SeekFrom::Start(
            hdr.snaps_off + snap_start as u64 * SNAP_SIZE as u64,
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

            let (year, semester) = hdr
                .periods
                .get(period_idx)
                .map(|p| (p.year, p.semester))
                .unwrap_or((0, 0));

            let direccion =
                Self::read_string_slice(f, hdr.strings_off, hdr.strings_len, dir_off, dir_len);
            let bc1 =
                Self::read_string_slice(f, hdr.strings_off, hdr.strings_len, bc1_off, bc1_len);
            let bc2 =
                Self::read_string_slice(f, hdr.strings_off, hdr.strings_len, bc2_off, bc2_len);
            let padre = Self::read_string_slice(
                f,
                hdr.strings_off,
                hdr.strings_len,
                padre_off,
                padre_len,
            );

            let mut constructions = Vec::with_capacity(const_count as usize);
            if const_count > 0
                && const_start.saturating_add(const_count as u32) <= hdr.num_consts
            {
                let mut craw = vec![0u8; const_count as usize * CONST_SIZE];
                if f.seek(SeekFrom::Start(
                    hdr.consts_off + const_start as u64 * CONST_SIZE as u64,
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
            if soil_count > 0 && soil_start.saturating_add(soil_count as u32) <= hdr.num_soils {
                let mut sraw = vec![0u8; soil_count as usize * SOIL_SIZE];
                if f.seek(SeekFrom::Start(
                    hdr.soils_off + soil_start as u64 * SOIL_SIZE as u64,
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
        b'M' => "Mixta (A+N)",
        _ => "Sin serie",
    }
}

pub fn ubicacion_nombre(u: u8) -> &'static str {
    match u.to_ascii_uppercase() {
        b'R' => "Rural",
        b'U' => "Urbana",
        b'M' => "Mixta (R+U)",
        _ => "Sin dato",
    }
}

// === Consolidación de múltiples roles / fusiones ===

pub struct ConsolidateInput<'a> {
    pub comuna_code: u32,
    pub manzana: u32,
    pub predio: u32,
    pub area_poly_m2: f32,
    pub history: Option<&'a RoleHistory>,
}

#[derive(Clone, Debug)]
pub struct ConsolidatedConst {
    pub rol: String,
    pub serie: u8,
    pub rec: ConstRecord,
}

#[derive(Clone, Debug)]
pub struct ConsolidatedSnapshot {
    pub year: u16,
    pub semester: u8,
    pub avaluo_total: u64,
    pub avaluo_exento: u64,
    pub contrib_semestral: u64,
    pub cuota_trimestral: u64,
    pub terreno_m2: f64,
    pub used_sii_terreno: bool,
    pub const_m2: f32,
    pub const_m3: f32,
    pub anio_termino_exencion: u16,
    pub ex_indef_count: usize,
    pub aseo_count: usize,
    pub serie: u8,
    pub ubicacion: u8,
    pub destino: u8,
    pub flags: u8,
    pub roles_with_data: usize,
    pub total_roles: usize,
    pub direccion: String,
    pub bc1: String,
    pub bc2: String,
    pub padre: String,
    pub constructions: Vec<ConsolidatedConst>,
    pub soils: Vec<SoilRecord>,
}

impl ConsolidatedSnapshot {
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

/// Normaliza un código de suelo a 2 bytes ASCII en mayúsculas (ej. `"1R"`, `"8 "`).
#[inline]
fn normalize_soil_code(c: [u8; 2]) -> [u8; 2] {
    let a = c[0].to_ascii_uppercase();
    let b = if c[1] == 0 {
        b' '
    } else {
        c[1].to_ascii_uppercase()
    };
    [a, b]
}

/// Consolida historiales catastrales para uno o varios roles (deduplicando `(comuna, manzana, predio)`
/// para que los ROLes con múltiples polígonos jamás se cuenten dos veces).
pub fn consolidate_inputs(inputs: &[ConsolidateInput<'_>]) -> Vec<ConsolidatedSnapshot> {
    let mut unique: BTreeMap<(u32, u32, u32), (f64, Option<&RoleHistory>)> = BTreeMap::new();
    for inp in inputs {
        let key = (inp.comuna_code, inp.manzana, inp.predio);
        let entry = unique.entry(key).or_insert((0.0, None));
        entry.0 += inp.area_poly_m2.max(0.0) as f64;
        if entry.1.is_none() && inp.history.is_some() {
            entry.1 = inp.history;
        }
    }

    let total_roles = unique.len();
    if total_roles == 0 {
        return Vec::new();
    }

    let mut periods: BTreeSet<(u16, u8)> = BTreeSet::new();
    for (_, hist_opt) in unique.values() {
        if let Some(hist) = hist_opt {
            for s in &hist.snapshots {
                periods.insert((s.year, s.semester));
            }
        }
    }

    let mut out = Vec::with_capacity(periods.len());
    for (year, semester) in periods {
        let mut avaluo_total = 0u64;
        let mut avaluo_exento = 0u64;
        let mut contrib_semestral = 0u64;
        let mut cuota_trimestral = 0u64;
        let mut terreno_m2 = 0.0f64;
        let mut used_sii_terreno = false;
        let mut const_m2 = 0.0f32;
        let mut const_m3 = 0.0f32;
        let mut anio_termino_exencion = 0u16;
        let mut ex_indef_count = 0usize;
        let mut aseo_count = 0usize;
        let mut seen_a = false;
        let mut seen_n = false;
        let mut seen_r = false;
        let mut seen_u = false;
        let mut flags = 0u8;
        let mut roles_with_data = 0usize;
        let mut dir = String::new();
        let mut bc1 = String::new();
        let mut bc2 = String::new();
        let mut padre = String::new();
        let mut dest_weights: BTreeMap<u8, u64> = BTreeMap::new();
        let mut constructions: Vec<ConsolidatedConst> = Vec::new();
        let mut soils_map: BTreeMap<[u8; 2], f32> = BTreeMap::new();

        for (&(com, man, pred), &(poly_area_m2, hist_opt)) in &unique {
            let Some(hist) = hist_opt else {
                continue;
            };
            let Some(s) = hist
                .snapshots
                .iter()
                .find(|sn| sn.year == year && sn.semester == semester)
            else {
                continue;
            };

            roles_with_data += 1;
            avaluo_total = avaluo_total.saturating_add(s.avaluo_total);
            avaluo_exento = avaluo_exento.saturating_add(s.avaluo_exento);
            contrib_semestral = contrib_semestral.saturating_add(s.contrib_semestral);
            cuota_trimestral = cuota_trimestral.saturating_add(s.cuota_trimestral);
            if s.terreno_m2 > 0.0 {
                terreno_m2 += s.terreno_m2;
                used_sii_terreno = true;
            } else {
                terreno_m2 += poly_area_m2;
            }
            const_m2 += s.const_m2;
            const_m3 += s.const_m3;
            flags |= s.flags;
            if s.incluye_aseo() {
                aseo_count += 1;
            }
            if s.exencion_indefinida() && s.avaluo_exento > 0 {
                ex_indef_count += 1;
            }
            if total_roles == 1 {
                anio_termino_exencion = s.anio_termino_exencion;
                dir = s.direccion.clone();
                bc1 = s.bc1.clone();
                bc2 = s.bc2.clone();
                padre = s.padre.clone();
            } else if roles_with_data == 1 {
                dir = s.direccion.clone();
            }

            match s.serie.to_ascii_uppercase() {
                b'A' => seen_a = true,
                b'N' => seen_n = true,
                _ => {}
            }
            match s.ubicacion.to_ascii_uppercase() {
                b'R' => seen_r = true,
                b'U' => seen_u = true,
                _ => {}
            }
            if s.destino != 0 {
                let w = dest_weights.entry(s.destino.to_ascii_uppercase()).or_insert(0);
                *w = w.saturating_add(s.avaluo_total.max(1));
            }

            let rol_str = format!("{com}-{man}-{pred}");
            for c in &s.constructions {
                constructions.push(ConsolidatedConst {
                    rol: rol_str.clone(),
                    serie: s.serie,
                    rec: c.clone(),
                });
            }
            for sl in &s.soils {
                let code = normalize_soil_code(sl.codigo);
                *soils_map.entry(code).or_insert(0.0) += sl.superficie_ha;
            }
        }

        if roles_with_data == 0 {
            continue;
        }

        let serie = match (seen_a, seen_n) {
            (true, true) => b'M',
            (true, false) => b'A',
            (false, true) => b'N',
            _ => 0,
        };
        let ubicacion = match (seen_r, seen_u) {
            (true, true) => b'M',
            (true, false) => b'R',
            (false, true) => b'U',
            _ => 0,
        };
        let destino = dest_weights
            .into_iter()
            .max_by_key(|&(_, w)| w)
            .map(|(d, _)| d)
            .unwrap_or(0);

        if total_roles > 1 {
            constructions.sort_by(|a, b| a.rol.cmp(&b.rol).then(a.rec.linea.cmp(&b.rec.linea)));
        }

        let mut soils: Vec<SoilRecord> = soils_map
            .into_iter()
            .map(|(codigo, superficie_ha)| SoilRecord {
                superficie_ha,
                codigo,
            })
            .collect();
        soils.sort_by(|a, b| b.superficie_ha.total_cmp(&a.superficie_ha));

        out.push(ConsolidatedSnapshot {
            year,
            semester,
            avaluo_total,
            avaluo_exento,
            contrib_semestral,
            cuota_trimestral,
            terreno_m2,
            used_sii_terreno,
            const_m2,
            const_m3,
            anio_termino_exencion,
            ex_indef_count,
            aseo_count,
            serie,
            ubicacion,
            destino,
            flags,
            roles_with_data,
            total_roles,
            direccion: dir,
            bc1,
            bc2,
            padre,
            constructions,
            soils,
        });
    }

    out
}

// === UI del Pop-up de Detalle Catastral e Historial (2018–2026) ===

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatastroTab {
    Construcciones,
    Suelos,
    Frutales,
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

    fn value(self, s: &ConsolidatedSnapshot) -> f64 {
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
    pub consolidate_mode: bool,
    last_selection_sig: u64,
    tab: CatastroTab,
    chart_metric: ChartMetric,
}

impl Default for CatastroPopupState {
    fn default() -> Self {
        Self {
            open: false,
            selected_year: None,
            selected_sem: None,
            consolidate_mode: true,
            last_selection_sig: 0,
            tab: CatastroTab::Construcciones,
            chart_metric: ChartMetric::Avaluo,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CatastroRemateRef<'a> {
    pub tasacion: u64,
    pub fecha: &'a str,
    pub expediente: &'a str,
    pub tribunal: &'a str,
    pub deudor: &'a str,
    pub ubicacion: &'a str,
    pub url_pdf: &'a str,
}

/// Información resumida proveniente de `roles.bin` / ficha del visor para el encabezado y respaldo.
#[derive(Clone)]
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
    pub frutales_text: Option<&'a str>,
    pub remate: Option<CatastroRemateRef<'a>>,
}

fn roles_signature(
    roles: &[SelectedRoleContext<'_>],
    primary_key: (u32, u32, u32),
    consolidated: bool,
) -> u64 {
    let mut keys: Vec<(u32, u32, u32)> = roles
        .iter()
        .map(|r| (r.comuna_code, r.manzana, r.predio))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    keys.hash(&mut h);
    primary_key.hash(&mut h);
    consolidated.hash(&mut h);
    h.finish()
}

fn unique_role_refs<'a>(
    roles: &[SelectedRoleContext<'a>],
) -> Vec<(SelectedRoleContext<'a>, f32)> {
    let mut map: BTreeMap<(u32, u32, u32), (SelectedRoleContext<'a>, f32)> = BTreeMap::new();
    for r in roles {
        let key = (r.comuna_code, r.manzana, r.predio);
        map.entry(key)
            .and_modify(|(cur, sum_area)| {
                *sum_area += r.area_poly_m2.max(0.0);
                if cur.frutales_text.is_none() && r.frutales_text.is_some() {
                    cur.frutales_text = r.frutales_text;
                }
                if cur.remate.is_none() && r.remate.is_some() {
                    cur.remate = r.remate;
                }
            })
            .or_insert_with(|| (r.clone(), r.area_poly_m2.max(0.0)));
    }
    map.into_values().collect()
}

/// Extrae pares únicos `(ROL, remate)` para los roles visibles en el pop-up.
fn collect_remates<'a>(
    unique_roles: &'a [(SelectedRoleContext<'a>, f32)],
    eff_cons: bool,
    primary_key: (u32, u32, u32),
) -> Vec<(String, CatastroRemateRef<'a>)> {
    let mut out = Vec::new();
    for (ur, _) in unique_roles {
        if !eff_cons && (ur.comuna_code, ur.manzana, ur.predio) != primary_key {
            continue;
        }
        if let Some(rm) = ur.remate {
            out.push((format!("{}-{}-{}", ur.comuna_code, ur.manzana, ur.predio), rm));
        }
    }
    out
}

fn draw_remate_banner(
    ui: &mut egui::Ui,
    remates: &[(String, CatastroRemateRef<'_>)],
    is_consolidated: bool,
) {
    if remates.is_empty() {
        return;
    }
    egui::Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(136, 19, 55, 240))
        .corner_radius(5.0)
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            let total_tas: u64 = remates
                .iter()
                .map(|(_, r)| r.tasacion)
                .fold(0u64, u64::saturating_add);
            if is_consolidated || remates.len() > 1 {
                ui.label(
                    RichText::new(format!(
                        "● {} rol(es) en Remate TGR · Tasación total {}",
                        remates.len(),
                        formatear_clp(total_tas)
                    ))
                    .small()
                    .strong()
                    .color(Color32::WHITE),
                );
                for (rol, r) in remates {
                    let tas_s = if r.tasacion > 0 {
                        formatear_clp(r.tasacion)
                    } else {
                        "Sin dato".into()
                    };
                    let mut line = format!("• {rol} · {tas_s}");
                    if !r.deudor.is_empty() {
                        line.push_str(&format!(" · {}", r.deudor));
                    }
                    if !r.expediente.is_empty() {
                        line.push_str(&format!(" · {}", r.expediente));
                    }
                    ui.label(
                        RichText::new(line)
                            .small()
                            .color(Color32::from_rgb(252, 231, 243)),
                    );
                }
            } else {
                let (_, r) = &remates[0];
                let tas_s = if r.tasacion > 0 {
                    formatear_clp(r.tasacion)
                } else {
                    "Sin dato".into()
                };
                let head = if !r.fecha.is_empty() {
                    format!("● Remate TGR ({}) · Tasación {tas_s}", r.fecha)
                } else {
                    format!("● Remate TGR · Tasación {tas_s}")
                };
                ui.label(RichText::new(head).strong().color(Color32::WHITE));
                if !r.deudor.is_empty() {
                    ui.label(
                        RichText::new(format!("Deudor / Dueño ref.: {}", r.deudor))
                            .small()
                            .strong()
                            .color(Color32::from_rgb(252, 231, 243)),
                    );
                }
                if !r.tribunal.is_empty() || !r.expediente.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "{}{}{}",
                            r.tribunal,
                            if !r.tribunal.is_empty() && !r.expediente.is_empty() {
                                " · "
                            } else {
                                ""
                            },
                            r.expediente
                        ))
                        .small()
                        .color(Color32::from_rgb(249, 200, 222)),
                    );
                }
                if !r.ubicacion.is_empty() {
                    ui.label(
                        RichText::new(format!("Ubicación TGR: {}", r.ubicacion))
                            .small()
                            .color(Color32::from_rgb(249, 200, 222)),
                    );
                }
                if !r.url_pdf.trim().is_empty() {
                    ui.hyperlink_to(
                        RichText::new("Ver bases PDF ↗").color(Color32::WHITE),
                        r.url_pdf.trim(),
                    );
                }
            }
        });
}

/// Extrae pares únicos `(ROL, especie)` y conteo de roles únicos por especie desde `frutales_text`.
fn collect_frutales(
    unique_roles: &[(SelectedRoleContext<'_>, f32)],
    eff_cons: bool,
    primary_key: (u32, u32, u32),
) -> (Vec<(String, String)>, Vec<(String, usize)>) {
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (ur, _) in unique_roles {
        if !eff_cons && (ur.comuna_code, ur.manzana, ur.predio) != primary_key {
            continue;
        }
        let Some(txt) = ur.frutales_text else {
            continue;
        };
        let rol_lbl = format!("{}-{}-{}", ur.comuna_code, ur.manzana, ur.predio);
        let mut seen_role_sp: BTreeSet<String> = BTreeSet::new();
        for part in txt.split(',') {
            let sp = part.trim();
            if sp.is_empty() {
                continue;
            }
            if seen_role_sp.insert(sp.to_owned()) {
                rows.push((rol_lbl.clone(), sp.to_owned()));
                *counts.entry(sp.to_owned()).or_insert(0) += 1;
            }
        }
    }
    let mut summary: Vec<(String, usize)> = counts.into_iter().collect();
    summary.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    (rows, summary)
}

impl CatastroPopupState {
    pub fn show_window(
        &mut self,
        ctx: &egui::Context,
        store: &mut CatastroStore,
        roles: &[SelectedRoleContext<'_>],
        primary_idx: usize,
        group_title: Option<&str>,
    ) {
        if !self.open {
            return;
        }
        let mut open = self.open;

        let unique_roles = unique_role_refs(roles);
        let has_group = unique_roles.len() > 1;
        let primary_rc = roles.get(primary_idx).or_else(|| roles.first());
        let primary_key = primary_rc
            .map(|r| (r.comuna_code, r.manzana, r.predio))
            .unwrap_or((0, 0, 0));

        // Resetear modo consolidado al cambiar a una fusión o selección múltiple diferente
        let group_sig = roles_signature(roles, primary_key, true);
        if !has_group {
            self.consolidate_mode = false;
        } else if group_sig != self.last_selection_sig {
            self.consolidate_mode = true;
        }
        let effective_consolidated = has_group && self.consolidate_mode;

        let title = if effective_consolidated {
            if let Some(gt) = group_title {
                format!("Detalle Catastral Consolidado — {gt}")
            } else {
                format!(
                    "Detalle Catastral Consolidado — {} roles",
                    unique_roles.len()
                )
            }
        } else if let Some(rc) = primary_rc {
            format!(
                "Detalle Catastral e Historial — {}-{}-{} ({})",
                rc.comuna_code, rc.manzana, rc.predio, rc.comuna_name
            )
        } else {
            "Detalle Catastral e Historial".to_owned()
        };

        let vp_id = egui::ViewportId::from_hash_of("vp_catastro_detail");
        let builder = egui::ViewportBuilder::default()
            .with_title(title.clone())
            .with_inner_size([860.0, 620.0])
            .with_min_inner_size([520.0, 340.0])
            .with_resizable(true)
            .with_always_on_top();

        ctx.show_viewport_immediate(vp_id, builder, |vp_ctx, _class| {
            if vp_ctx.input(|i| i.viewport().close_requested()) {
                open = false;
                return;
            }
            if !vp_ctx.wants_keyboard_input()
                && vp_ctx.input(|i| i.key_pressed(egui::Key::Escape))
            {
                open = false;
                return;
            }
            vp_ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));

            egui::CentralPanel::default()
                .frame(
                    egui::Frame::central_panel(&vp_ctx.style())
                        .inner_margin(egui::Margin::same(10)),
                )
                .show(vp_ctx, |ui| {
                    let Some(rc) = primary_rc else {
                        ui.label(
                            RichText::new("Haz clic en un predio en el mapa para ver su detalle catastral e historial.")
                                .weak(),
                        );
                        return;
                    };

                    if has_group {
                        ui.horizontal_wrapped(|ui| {
                            let lbl_cons = format!("Consolidado ({} roles)", unique_roles.len());
                            if ui
                                .selectable_label(self.consolidate_mode, lbl_cons)
                                .on_hover_text("Sumar avalúos, contribuciones, terreno, construcciones y suelos de todos los roles únicos")
                                .clicked()
                            {
                                self.consolidate_mode = true;
                            }
                            if ui
                                .selectable_label(
                                    !self.consolidate_mode,
                                    format!("Solo {}-{}-{}", rc.comuna_code, rc.manzana, rc.predio),
                                )
                                .on_hover_text("Ver únicamente el rol seleccionado actualmente")
                                .clicked()
                            {
                                self.consolidate_mode = false;
                            }
                        });
                        ui.separator();
                    }

                    let eff_cons = has_group && self.consolidate_mode;
                    let (frut_rows, frut_counts) =
                        collect_frutales(&unique_roles, eff_cons, primary_key);
                    let remate_rows = collect_remates(&unique_roles, eff_cons, primary_key);
                    if !store.is_loaded() {
                        if eff_cons {
                            self.draw_missing_db_notice_group(
                                ui,
                                &unique_roles,
                                group_title,
                                &frut_counts,
                                &remate_rows,
                            );
                        } else {
                            self.draw_missing_db_notice(ui, rc, &frut_counts, &remate_rows);
                        }
                        return;
                    }

                    let loaded_histories: Vec<Option<RoleHistory>> = if eff_cons {
                        unique_roles
                            .iter()
                            .map(|(ur, _)| {
                                store
                                    .lookup(ur.comuna_code, ur.manzana, ur.predio)
                                    .cloned()
                            })
                            .collect()
                    } else {
                        vec![store
                            .lookup(primary_key.0, primary_key.1, primary_key.2)
                            .cloned()]
                    };

                    let inputs: Vec<ConsolidateInput<'_>> = if eff_cons {
                        unique_roles
                            .iter()
                            .zip(loaded_histories.iter())
                            .map(|((ur, sum_area), hist)| ConsolidateInput {
                                comuna_code: ur.comuna_code,
                                manzana: ur.manzana,
                                predio: ur.predio,
                                area_poly_m2: *sum_area,
                                history: hist.as_ref(),
                            })
                            .collect()
                    } else {
                        let sum_area = unique_roles
                            .iter()
                            .find(|(ur, _)| (ur.comuna_code, ur.manzana, ur.predio) == primary_key)
                            .map(|(_, a)| *a)
                            .unwrap_or(rc.area_poly_m2);
                        vec![ConsolidateInput {
                            comuna_code: primary_key.0,
                            manzana: primary_key.1,
                            predio: primary_key.2,
                            area_poly_m2: sum_area,
                            history: loaded_histories[0].as_ref(),
                        }]
                    };

                    let snaps = consolidate_inputs(&inputs);
                    if snaps.is_empty() {
                        self.draw_role_not_found(
                            ui,
                            rc,
                            store,
                            eff_cons,
                            unique_roles.len(),
                            &frut_counts,
                            &remate_rows,
                        );
                        return;
                    }

                    let cur_sig = if has_group {
                        group_sig
                    } else {
                        roles_signature(roles, primary_key, false)
                    };
                    if self.last_selection_sig != cur_sig {
                        self.last_selection_sig = cur_sig;
                        let keep = match (self.selected_year, self.selected_sem) {
                            (Some(y), Some(s)) => {
                                snaps.iter().any(|sn| sn.year == y && sn.semester == s)
                            }
                            _ => false,
                        };
                        if !keep {
                            if let Some(latest) = snaps.last() {
                                self.selected_year = Some(latest.year);
                                self.selected_sem = Some(latest.semester);
                            }
                        }
                    }

                    self.draw_history_body(
                        ui,
                        rc,
                        &unique_roles,
                        group_title,
                        eff_cons,
                        &snaps,
                        &frut_rows,
                        &frut_counts,
                        &remate_rows,
                    );
                });
        });

        self.open = open;
    }

    fn draw_missing_db_notice_group(
        &self,
        ui: &mut egui::Ui,
        unique_roles: &[(SelectedRoleContext<'_>, f32)],
        group_title: Option<&str>,
        frut_counts: &[(String, usize)],
        remate_rows: &[(String, CatastroRemateRef<'_>)],
    ) {
        if !remate_rows.is_empty() {
            draw_remate_banner(ui, remate_rows, true);
            ui.add_space(6.0);
        }
        let sum_av: u64 = unique_roles
            .iter()
            .map(|(r, _)| r.avaluo_roles_bin)
            .fold(0u64, u64::saturating_add);
        let sum_area: f32 = unique_roles.iter().map(|(_, a)| *a).sum();
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(
                RichText::new(format!(
                    "Resumen actual en mapa: {} · {} roles únicos",
                    group_title.unwrap_or("Consolidado"),
                    unique_roles.len()
                ))
                .strong(),
            );
            ui.label(format!(
                "Avalúo total vigente: {} · Superficie polígonos: {}",
                formatear_clp(sum_av),
                formatear_area(sum_area)
            ));
            if !frut_counts.is_empty() {
                let txt = frut_counts
                    .iter()
                    .map(|(s, c)| format!("{s} ({c})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                ui.label(
                    RichText::new(format!("Frutales CIREN: {txt}"))
                        .small(),
                );
            }
        });

        ui.add_space(10.0);
        self.draw_sismun_instructions_box(ui);
    }

    fn draw_missing_db_notice(
        &self,
        ui: &mut egui::Ui,
        rc: &SelectedRoleContext<'_>,
        frut_counts: &[(String, usize)],
        remate_rows: &[(String, CatastroRemateRef<'_>)],
    ) {
        if !remate_rows.is_empty() {
            draw_remate_banner(ui, remate_rows, false);
            ui.add_space(6.0);
        }
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(
                RichText::new(format!(
                    "Datos actuales en el mapa: ROL {}-{}-{} · {}",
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
            if !frut_counts.is_empty() {
                let txt = frut_counts
                    .iter()
                    .map(|(s, _)| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                ui.label(
                    RichText::new(format!("Frutales CIREN: {txt}"))
                        .small(),
                );
            }
        });

        ui.add_space(10.0);
        self.draw_sismun_instructions_box(ui);
    }

    fn draw_sismun_instructions_box(&self, ui: &mut egui::Ui) {
        egui::Frame::group(ui.style())
            .fill(Color32::from_rgb(30, 41, 59))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Falta incorporar el Detalle Catastral Histórico (2018–2026)")
                        .size(14.5)
                        .strong()
                        .color(Color32::from_rgb(250, 204, 21)),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "El Servicio de Impuestos Internos solicita iniciar sesión con ClaveÚnica o RUT + Clave Tributaria para descargar el detalle histórico de construcciones, suelos agrícolas y contribuciones.",
                    )
                    .color(Color32::from_rgb(226, 232, 240)),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Cómo activarlo en 3 pasos sencillos:")
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.label(
                    RichText::new(
                        "1. Abre «⚙ Datos y Comunas» en la barra superior y haz clic en «🔑 Ir al Portal del SII (ClaveÚnica)».\n\
                         2. Descarga los archivos de Detalle Catastral o Rol de Cobro de los años que te interesen (2018–2026).\n\
                         3. Arrástralos directamente sobre la ventana «⚙ Datos y Comunas» y pulsa «Solo procesar Catastro».",
                    )
                    .small()
                    .color(Color32::from_rgb(203, 213, 225)),
                );
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_role_not_found(
        &self,
        ui: &mut egui::Ui,
        rc: &SelectedRoleContext<'_>,
        store: &CatastroStore,
        is_consolidated: bool,
        role_count: usize,
        frut_counts: &[(String, usize)],
        remate_rows: &[(String, CatastroRemateRef<'_>)],
    ) {
        if !remate_rows.is_empty() {
            draw_remate_banner(ui, remate_rows, is_consolidated);
            ui.add_space(6.0);
        }
        let what = if is_consolidated {
            format!("ninguno de los {role_count} roles seleccionados")
        } else {
            format!("{}-{}-{}", rc.comuna_code, rc.manzana, rc.predio)
        };
        ui.label(
            RichText::new(format!(
                "No se encontró historial catastral para {what} en los periodos cargados ({} roles registrados, {}).",
                store.role_count(),
                store.period_range_label()
            ))
            .color(Color32::from_rgb(250, 204, 21)),
        );
        if !frut_counts.is_empty() {
            ui.add_space(6.0);
            let txt = frut_counts
                .iter()
                .map(|(s, c)| {
                    if is_consolidated {
                        format!("{s} ({c})")
                    } else {
                        s.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            ui.label(
                RichText::new(format!("Frutales CIREN: {txt}"))
                    .small()
                    .strong(),
            );
        }
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "Esto suele ocurrir si agregaste una comuna nueva recientemente o si el rol aún no figura en los semestres descargados.",
            )
            .small()
            .weak(),
        );
        ui.label(
            RichText::new("Abre «⚙ Datos y Comunas» y pulsa «Solo procesar Catastro» para actualizar el historial.")
                .small(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_history_body(
        &mut self,
        ui: &mut egui::Ui,
        rc: &SelectedRoleContext<'_>,
        unique_roles: &[(SelectedRoleContext<'_>, f32)],
        group_title: Option<&str>,
        is_consolidated: bool,
        snaps: &[ConsolidatedSnapshot],
        frut_rows: &[(String, String)],
        frut_counts: &[(String, usize)],
        remate_rows: &[(String, CatastroRemateRef<'_>)],
    ) {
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

        let active_idx = exact_idx.unwrap_or_else(|| snaps.len() - 1);
        let snap = &snaps[active_idx];
        let prev_snap = if active_idx > 0 {
            Some(&snaps[active_idx - 1])
        } else {
            None
        };

        // 1. Encabezado predial o consolidado + badges
        egui::Frame::group(ui.style())
            .fill(Color32::from_rgb(15, 23, 42))
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let heading_txt = if is_consolidated {
                        group_title
                            .map(|t| t.to_owned())
                            .unwrap_or_else(|| format!("Consolidado ({} roles)", snap.total_roles))
                    } else {
                        format!("ROL {}-{}-{}", rc.comuna_code, rc.manzana, rc.predio)
                    };
                    ui.label(
                        RichText::new(heading_txt)
                            .size(15.5)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    let serie_col = match snap.serie {
                        b'A' => Color32::from_rgb(22, 163, 74),
                        b'M' => Color32::from_rgb(217, 119, 6),
                        _ => Color32::from_rgb(37, 99, 235),
                    };
                    pill(ui, &format!("Serie {}", serie_nombre(snap.serie)), serie_col);
                    pill(
                        ui,
                        ubicacion_nombre(snap.ubicacion),
                        Color32::from_rgb(71, 85, 105),
                    );
                    if is_consolidated {
                        let cov_col = if snap.roles_with_data == snap.total_roles {
                            Color32::from_rgb(15, 118, 110)
                        } else {
                            Color32::from_rgb(180, 83, 9)
                        };
                        pill(
                            ui,
                            &format!("{}/{} roles con datos", snap.roles_with_data, snap.total_roles),
                            cov_col,
                        );
                    }
                    if snap.incluye_aseo() {
                        let lbl = if is_consolidated {
                            format!("Aseo ({})", snap.aseo_count)
                        } else {
                            "Incluye Aseo".into()
                        };
                        pill(ui, &lbl, Color32::from_rgb(180, 83, 9));
                    }
                    if (!is_consolidated && snap.exencion_indefinida() && snap.avaluo_exento > 0)
                        || (is_consolidated && snap.ex_indef_count > 0)
                    {
                        let lbl = if is_consolidated {
                            format!("Ex. Indef. ({})", snap.ex_indef_count)
                        } else {
                            "Exención Indefinida".into()
                        };
                        pill(ui, &lbl, Color32::from_rgb(124, 58, 237));
                    }
                    if snap.has_detalle() {
                        pill(ui, "Detalle Catastral", Color32::from_rgb(15, 118, 110));
                    }
                    if snap.has_rol_cobro() {
                        pill(ui, "Rol de Cobro", Color32::from_rgb(67, 56, 202));
                    }
                    if !frut_counts.is_empty() {
                        pill(
                            ui,
                            &format!("Frutales ({} sp.)", frut_counts.len()),
                            Color32::from_rgb(21, 128, 61),
                        );
                    }
                    if !remate_rows.is_empty() {
                        let r_lbl = if is_consolidated && remate_rows.len() > 1 {
                            format!("EN REMATE TGR ({})", remate_rows.len())
                        } else {
                            "EN REMATE TGR".into()
                        };
                        pill(ui, &r_lbl, Color32::from_rgb(190, 18, 60));
                    }
                });

                if is_consolidated {
                    let all_codes: Vec<String> = unique_roles
                        .iter()
                        .map(|(ur, _)| format!("{}-{}-{}", ur.comuna_code, ur.manzana, ur.predio))
                        .collect();
                    let preview = if all_codes.len() > 6 {
                        format!(
                            "Roles: {} y +{} más",
                            all_codes[..6].join(", "),
                            all_codes.len() - 6
                        )
                    } else {
                        format!("Roles: {}", all_codes.join(", "))
                    };
                    let mut com_names: Vec<&str> = unique_roles
                        .iter()
                        .map(|(ur, _)| ur.comuna_name)
                        .collect();
                    com_names.sort_unstable();
                    com_names.dedup();
                    let lbl_resp = ui.label(
                        RichText::new(format!(
                            "{preview} · Comuna(s): {} · Destino principal: {}",
                            com_names.join(", "),
                            destino_nombre_serie(
                                if snap.destino != 0 { snap.destino as char } else { ' ' },
                                if snap.serie == b'M' { b'N' } else { snap.serie }
                            )
                        ))
                        .small()
                        .color(Color32::from_rgb(203, 213, 225)),
                    );
                    if all_codes.len() > 6 {
                        lbl_resp.on_hover_text(all_codes.join("\n"));
                    }
                } else {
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
                }
                if !frut_counts.is_empty() {
                    let frut_summary = frut_counts
                        .iter()
                        .map(|(s, c)| {
                            if is_consolidated {
                                format!("{s} ({c})")
                            } else {
                                s.clone()
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    ui.label(
                        RichText::new(format!("Frutales CIREN: {frut_summary}"))
                            .small()
                            .color(Color32::from_rgb(134, 239, 172)),
                    );
                }
            });

        ui.add_space(6.0);

        if !remate_rows.is_empty() {
            draw_remate_banner(ui, remate_rows, is_consolidated);
            ui.add_space(6.0);
        }

        // 2. Selector SEPARADO de Año y Semestre (2018–2026)
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Año:").strong());
            egui::ComboBox::from_id_salt("cat_year_combo")
                .selected_text(sel_y.to_string())
                .width(76.0)
                .show_ui(ui, |ui| {
                    for &y in years.iter().rev() {
                        if ui
                            .selectable_value(&mut self.selected_year, Some(y), y.to_string())
                            .clicked()
                        {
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
                // 3. Tarjetas KPI en grilla fija (`ui.columns`) -> CERO auto-expansión de ventana
                let av_delta = prev_snap
                    .and_then(|p| pct_delta(p.avaluo_total as f64, snap.avaluo_total as f64));
                let av_sub = av_delta.as_deref().unwrap_or("Primer periodo");
                let av_col = delta_color(
                    prev_snap.map(|p| p.avaluo_total as f64),
                    snap.avaluo_total as f64,
                );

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
                let ex_sub = if !is_consolidated && snap.exencion_indefinida() && snap.avaluo_exento > 0 {
                    format!("Exento: {ex_fmt} (indef.)")
                } else if !is_consolidated && snap.anio_termino_exencion > 0 && snap.avaluo_exento > 0 {
                    format!("Exento: {ex_fmt} (hasta {})", snap.anio_termino_exencion)
                } else {
                    format!("Exento: {ex_fmt}")
                };

                let con_main = if snap.contrib_semestral > 0 {
                    formatear_clp(snap.contrib_semestral)
                } else {
                    "Exento ($0)".into()
                };
                let con_sub = if snap.cuota_trimestral > 0 {
                    format!("Trimestral: {}", formatear_clp(snap.cuota_trimestral))
                } else {
                    "Sin cuota trimestral".into()
                };

                let terr_m2 = if snap.terreno_m2 > 0.0 {
                    snap.terreno_m2
                } else {
                    rc.area_poly_m2 as f64
                };
                let terr_title = if is_consolidated {
                    if snap.used_sii_terreno {
                        "Terreno Total (SII)"
                    } else {
                        "Terreno Total (Políg.)"
                    }
                } else if snap.used_sii_terreno {
                    "Terreno (SII Catastro)"
                } else {
                    "Terreno (Polígono)"
                };
                let terr_main = if terr_m2 >= 10_000.0 {
                    format!("{:.2} ha", terr_m2 / 10_000.0)
                } else {
                    format!("{:.0} m²", terr_m2)
                };
                let unit_val = if snap.avaluo_total > 0 && terr_m2 > 1.0 {
                    if terr_m2 >= 10_000.0 {
                        format!(
                            "{}/ha",
                            formatear_clp(
                                (snap.avaluo_total as f64 / (terr_m2 / 10_000.0)).round() as u64
                            )
                        )
                    } else {
                        format!(
                            "{}/m²",
                            formatear_clp((snap.avaluo_total as f64 / terr_m2).round() as u64)
                        )
                    }
                } else {
                    String::new()
                };
                let primary_key = (rc.comuna_code, rc.manzana, rc.predio);
                let poly_sum_m2: f64 = if is_consolidated {
                    unique_roles.iter().map(|(_, a)| *a as f64).sum()
                } else {
                    unique_roles
                        .iter()
                        .find(|(ur, _)| (ur.comuna_code, ur.manzana, ur.predio) == primary_key)
                        .map(|(_, a)| *a as f64)
                        .unwrap_or(rc.area_poly_m2 as f64)
                };
                let diff_txt = if snap.used_sii_terreno && snap.terreno_m2 > 1.0 && poly_sum_m2 > 1.0 {
                    let pct = ((poly_sum_m2 - snap.terreno_m2) / snap.terreno_m2) * 100.0;
                    let sign = if pct > 0.05 { "+" } else { "" };
                    format!(" · Políg.: {} ({sign}{pct:.1}%)", formatear_area(poly_sum_m2 as f32))
                } else {
                    String::new()
                };
                let const_txt = if snap.const_m3 > 0.0 {
                    format!("Const.: {:.0} m² + {:.0} m³", snap.const_m2, snap.const_m3)
                } else {
                    format!(
                        "Const.: {:.0} m² ({})",
                        snap.const_m2,
                        snap.constructions.len()
                    )
                };
                let sub4 = if unit_val.is_empty() {
                    format!("{const_txt}{diff_txt}")
                } else {
                    format!("{unit_val} · {const_txt}{diff_txt}")
                };

                let con_title = if is_consolidated {
                    "Contrib. Sem. Total"
                } else {
                    "Contribución Semestral"
                };

                if ui.available_width() >= 680.0 {
                    ui.columns(4, |cols| {
                        kpi_card(
                            &mut cols[0],
                            "Avalúo Fiscal Total",
                            &formatear_clp(snap.avaluo_total),
                            av_sub,
                            av_col,
                            None,
                        );
                        kpi_card(
                            &mut cols[1],
                            "Avalúo Afecto",
                            &formatear_clp(afecto),
                            &ex_sub,
                            Color32::from_rgb(148, 163, 184),
                            Some((
                                1.0 - ex_ratio,
                                Color32::from_rgb(56, 189, 248),
                                Color32::from_rgb(139, 92, 246),
                            )),
                        );
                        kpi_card(
                            &mut cols[2],
                            con_title,
                            &con_main,
                            &con_sub,
                            Color32::from_rgb(16, 185, 129),
                            None,
                        );
                        kpi_card(
                            &mut cols[3],
                            terr_title,
                            &terr_main,
                            &sub4,
                            Color32::from_rgb(132, 204, 22),
                            None,
                        );
                    });
                } else {
                    ui.columns(2, |cols| {
                        kpi_card(
                            &mut cols[0],
                            "Avalúo Fiscal Total",
                            &formatear_clp(snap.avaluo_total),
                            av_sub,
                            av_col,
                            None,
                        );
                        kpi_card(
                            &mut cols[1],
                            "Avalúo Afecto",
                            &formatear_clp(afecto),
                            &ex_sub,
                            Color32::from_rgb(148, 163, 184),
                            Some((
                                1.0 - ex_ratio,
                                Color32::from_rgb(56, 189, 248),
                                Color32::from_rgb(139, 92, 246),
                            )),
                        );
                    });
                    ui.add_space(4.0);
                    ui.columns(2, |cols| {
                        kpi_card(
                            &mut cols[0],
                            con_title,
                            &con_main,
                            &con_sub,
                            Color32::from_rgb(16, 185, 129),
                            None,
                        );
                        kpi_card(
                            &mut cols[1],
                            terr_title,
                            &terr_main,
                            &sub4,
                            Color32::from_rgb(132, 204, 22),
                            None,
                        );
                    });
                }

                ui.add_space(8.0);

                if snaps.len() >= 2 {
                    self.draw_evolution_chart(ui, snaps, active_idx);
                    ui.add_space(8.0);
                }

                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(
                        &mut self.tab,
                        CatastroTab::Construcciones,
                        format!("Construcciones ({})", snap.constructions.len()),
                    );
                    if !snap.soils.is_empty() || snap.serie == b'A' || snap.serie == b'M' {
                        ui.selectable_value(
                            &mut self.tab,
                            CatastroTab::Suelos,
                            format!("Suelos agrícolas ({})", snap.soils.len()),
                        );
                    }
                    if !frut_counts.is_empty() || snap.serie == b'A' || snap.serie == b'M' {
                        ui.selectable_value(
                            &mut self.tab,
                            CatastroTab::Frutales,
                            format!("Frutales ({})", frut_counts.len()),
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
                    CatastroTab::Construcciones => {
                        self.draw_constructions_table(ui, snap, is_consolidated)
                    }
                    CatastroTab::Suelos => self.draw_soils_table(ui, snap, is_consolidated),
                    CatastroTab::Frutales => {
                        self.draw_frutales_table(ui, frut_rows, frut_counts, is_consolidated)
                    }
                    CatastroTab::Historial => self.draw_history_table(ui, snaps, active_idx),
                }
            });
    }

    fn draw_evolution_chart(
        &mut self,
        ui: &mut egui::Ui,
        snaps: &[ConsolidatedSnapshot],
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
                let w = (ui.available_width() - 4.0).max(240.0);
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

    fn draw_constructions_table(
        &self,
        ui: &mut egui::Ui,
        snap: &ConsolidatedSnapshot,
        is_consolidated: bool,
    ) {
        if snap.constructions.is_empty() {
            ui.label(
                RichText::new("No se registran líneas de construcción en este periodo.")
                    .weak(),
            );
            return;
        }
        if snap.serie == b'A' || snap.serie == b'M' {
            ui.label(
                RichText::new(
                    "Nota Serie Agrícola: el archivo SII no incluye año de construcción y el destino 'P' corresponde a Casa Patronal.",
                )
                .small()
                .weak(),
            );
        }

        let num_cols = if is_consolidated { 9 } else { 8 };
        egui::ScrollArea::horizontal()
            .id_salt("cat_const_hscroll")
            .show(ui, |ui| {
                egui::Grid::new("cat_const_grid")
                    .num_columns(num_cols)
                    .spacing([12.0, 5.0])
                    .striped(true)
                    .show(ui, |ui| {
                        if is_consolidated {
                            ui.label(RichText::new("ROL").small().strong());
                        }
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

                        for item in &snap.constructions {
                            let c = &item.rec;
                            if is_consolidated {
                                ui.label(RichText::new(&item.rol).small().weak());
                            }
                            ui.label(if c.linea > 0 {
                                c.linea.to_string()
                            } else {
                                "—".into()
                            });
                            let dch = c.destino as char;
                            ui.label(destino_nombre_serie(dch, item.serie));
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
                            ui.label(match &trim_code2(c.condicion) {
                                b"  " | [0, 0] => "—".to_owned(),
                                b"AL" | b"CA" | b"CI" | b"MS" | b"PZ" | b"SB" | b"TM" => {
                                    condicion_nombre(c.condicion).to_owned()
                                }
                                _ => format!("Especial ({})", code2_str(c.condicion)),
                            });
                            ui.end_row();
                        }

                        ui.label(RichText::new("Total").small().strong());
                        if is_consolidated {
                            ui.label("");
                        }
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
            });
    }

    fn draw_soils_table(
        &self,
        ui: &mut egui::Ui,
        snap: &ConsolidatedSnapshot,
        is_consolidated: bool,
    ) {
        if snap.soils.is_empty() {
            ui.label(RichText::new("Sin desglose de suelos agrícolas en este periodo.").weak());
            return;
        }
        if is_consolidated {
            ui.label(
                RichText::new("Suelos agrupados y sumados por clase SII en todos los roles de la selección/fusión.")
                    .small()
                    .weak(),
            );
        }
        let total_ha: f32 = snap.soils.iter().map(|s| s.superficie_ha).sum();
        let total_m2 = total_ha * 10_000.0;

        egui::ScrollArea::horizontal()
            .id_salt("cat_soils_hscroll")
            .show(ui, |ui| {
                egui::Grid::new("cat_soils_grid")
                    .num_columns(5)
                    .spacing([14.0, 6.0])
                    .striped(true)
                    .show(ui, |ui| {
                        for h in ["Código", "Clasificación SII", "Hectáreas", "m²", "% total"] {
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
                                let (br, _) =
                                    ui.allocate_exact_size(Vec2::new(80.0, 10.0), Sense::hover());
                                ui.painter().rect_filled(br, 2.0, Color32::from_rgb(30, 41, 59));
                                let fill_r = Rect::from_min_size(
                                    br.min,
                                    Vec2::new(br.width() * frac, br.height()),
                                );
                                let bar_col = if s.codigo[1] == b'R' {
                                    Color32::from_rgb(14, 165, 233)
                                } else {
                                    Color32::from_rgb(132, 204, 22)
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
            });
    }

    fn draw_frutales_table(
        &self,
        ui: &mut egui::Ui,
        frut_rows: &[(String, String)],
        frut_counts: &[(String, usize)],
        is_consolidated: bool,
    ) {
        if frut_rows.is_empty() {
            ui.label(
                RichText::new(
                    "Sin especies frutícolas registradas en CIREN Catastro Frutícola 2024 para este ROL.",
                )
                .weak(),
            );
            ui.label(
                RichText::new(
                    "La capa pública de CIREN (CATASTRO_FRUTICOLA/62, Maule) informa especies por ROL (`especie_01..especie_04`).",
                )
                .small()
                .weak(),
            );
            return;
        }
        ui.label(
            RichText::new(
                "Fuente: CIREN Catastro Frutícola 2024 (cruce exacto por ROL; la capa pública no incluye hectáreas ni año de plantación).",
            )
            .small()
            .weak(),
        );
        if is_consolidated {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for (sp, cnt) in frut_counts {
                    let lbl = if *cnt == 1 {
                        format!("{sp} · 1 rol")
                    } else {
                        format!("{sp} · {cnt} roles")
                    };
                    pill(ui, &lbl, Color32::from_rgb(21, 128, 61));
                }
            });
        }
        ui.add_space(4.0);
        egui::ScrollArea::horizontal()
            .id_salt("cat_frut_hscroll")
            .show(ui, |ui| {
                egui::Grid::new("cat_frut_grid")
                    .num_columns(2)
                    .spacing([14.0, 5.0])
                    .striped(true)
                    .show(ui, |ui| {
                        if is_consolidated {
                            ui.label(RichText::new("ROL").small().strong());
                            ui.label(RichText::new("Especie frutícola").small().strong());
                            ui.end_row();
                            for (rol, sp) in frut_rows {
                                ui.label(RichText::new(rol).small().weak());
                                ui.label(sp);
                                ui.end_row();
                            }
                        } else {
                            ui.label(RichText::new("#").small().strong());
                            ui.label(RichText::new("Especie frutícola").small().strong());
                            ui.end_row();
                            for (i, (_, sp)) in frut_rows.iter().enumerate() {
                                ui.label((i + 1).to_string());
                                ui.label(sp);
                                ui.end_row();
                            }
                        }
                    });
            });
    }

    fn draw_history_table(
        &mut self,
        ui: &mut egui::Ui,
        snaps: &[ConsolidatedSnapshot],
        active_idx: usize,
    ) {
        ui.label(
            RichText::new("Haz clic en un periodo para ver su ficha completa arriba.")
                .small()
                .weak(),
        );
        egui::ScrollArea::horizontal()
            .id_salt("cat_hist_hscroll")
            .show(ui, |ui| {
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
                            if ui.selectable_label(is_sel, s.period_label()).clicked() {
                                self.selected_year = Some(s.year);
                                self.selected_sem = Some(s.semester);
                            }
                            ui.label(serie_nombre(s.serie));
                            ui.label(destino_nombre_serie(
                                s.destino as char,
                                if s.serie == b'M' { b'N' } else { s.serie },
                            ));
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
            ui.set_max_width(ui.available_width());
            ui.label(
                RichText::new(title)
                    .small()
                    .color(Color32::from_rgb(148, 163, 184)),
            );
            ui.label(
                RichText::new(value)
                    .size(15.5)
                    .strong()
                    .color(Color32::WHITE),
            );
            if let Some((ratio, left_col, right_col)) = bar {
                let bw = (ui.available_width() - 2.0).max(24.0);
                let (r, _) = ui.allocate_exact_size(Vec2::new(bw, 5.0), Sense::hover());
                ui.painter().rect_filled(r, 2.0, right_col);
                let lr = Rect::from_min_size(
                    r.min,
                    Vec2::new(r.width() * ratio.clamp(0.0, 1.0), r.height()),
                );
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

/// Dibuja las secciones colapsables de filtros catastrales (Serie, Ubicación, Fiscal,
/// Variación de Avalúo, Construcciones y Suelos) usando bitmasks O(1). Retorna `true` si cambió.
pub fn draw_catastro_filters_ui(
    ui: &mut egui::Ui,
    state: &mut CatastroFilterState,
    index: &CatastroFilterIndex,
    in_popout: bool,
) -> bool {
    if !index.loaded {
        return false;
    }

    let mut changed = false;
    let id_sfx = if in_popout { "_pop" } else { "_side" };
    let pair_w = if in_popout {
        ((ui.available_width() - 128.0) * 0.5).clamp(50.0, 175.0)
    } else {
        76.0
    };

    ui.add_space(4.0);
    let hdr_txt = if index.period_count > 1 {
        format!(
            "Catastro ({}, {} sem.)",
            index.latest_period_label, index.period_count
        )
    } else {
        format!("Catastro ({})", index.latest_period_label)
    };
    ui.label(
        RichText::new(hdr_txt)
            .small()
            .strong()
            .color(Color32::from_rgb(56, 189, 248)),
    );

    // 1. Serie, Ubicación, Contribución, Exenciones y Flags
    let fisc_lbl = if state.has_fiscal_filter() {
        "Serie, Ubicación y Fiscal ●"
    } else {
        "Serie, Ubicación y Fiscal"
    };
    egui::CollapsingHeader::new(RichText::new(fisc_lbl).small().strong())
        .id_salt(format!("cat_flt_fiscal{id_sfx}"))
        .default_open(false)
        .show(ui, |ui| {
            // Estado catastral
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Datos:").small());
                for (lbl, val) in [
                    ("Todos", PresenceFilter::All),
                    ("Con catastro", PresenceFilter::WithCatastro),
                    ("Sin catastro", PresenceFilter::WithoutCatastro),
                ] {
                    if ui.selectable_label(state.presence == val, lbl).clicked() {
                        state.presence = val;
                        changed = true;
                    }
                }
            });

            // Serie
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Serie:").small());
                for (lbl, bit) in [("Agrícola (A)", 1u8 << 0), ("No Agríc. (N)", 1u8 << 1)] {
                    let mut on = (state.serie_mask & bit) != 0;
                    if ui.checkbox(&mut on, lbl).changed() {
                        if on {
                            state.serie_mask |= bit;
                        } else {
                            state.serie_mask &= !bit;
                        }
                        changed = true;
                    }
                }
                if state.serie_mask != 0x07 && ui.small_button("Todas").clicked() {
                    state.serie_mask = 0x07;
                    changed = true;
                }
            });

            // Ubicación
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Ubic.:").small());
                for (lbl, bit) in [("Rural (R)", 1u8 << 0), ("Urbana (U)", 1u8 << 1)] {
                    let mut on = (state.ubic_mask & bit) != 0;
                    if ui.checkbox(&mut on, lbl).changed() {
                        if on {
                            state.ubic_mask |= bit;
                        } else {
                            state.ubic_mask &= !bit;
                        }
                        changed = true;
                    }
                }
                if state.ubic_mask != 0x07 && ui.small_button("Todas").clicked() {
                    state.ubic_mask = 0x07;
                    changed = true;
                }
            });

            // Flags especiales
            ui.horizontal_wrapped(|ui| {
                if ui.checkbox(&mut state.aseo_only, "Con Aseo").changed() {
                    changed = true;
                }
                if ui.checkbox(&mut state.bc_only, "Bien Común").changed() {
                    changed = true;
                }
                if ui.checkbox(&mut state.padre_only, "Rol Padre").changed() {
                    changed = true;
                }
            });

            // Contribución semestral
            ui.label(RichText::new("Contribución semestral (CLP)").small().strong());
            ui.horizontal(|ui| {
                ui.label("Mín:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.contrib_min_str)
                            .id(egui::Id::new(format!("cat_contrib_min{id_sfx}")))
                            .hint_text("Ej: 100k")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.label("Máx:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.contrib_max_str)
                            .id(egui::Id::new(format!("cat_contrib_max{id_sfx}")))
                            .hint_text("Sin máx")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.horizontal_wrapped(|ui| {
                let is_all = state.contrib_min == 0 && state.contrib_max == u64::MAX;
                if ui.selectable_label(is_all, "Todas").clicked() {
                    state.contrib_min_str.clear();
                    state.contrib_max_str.clear();
                    changed = true;
                }
                if ui
                    .selectable_label(state.contrib_max == 0, "Exentas ($0)")
                    .clicked()
                {
                    state.contrib_min_str.clear();
                    state.contrib_max_str = "0".into();
                    changed = true;
                }
                if ui
                    .selectable_label(
                        state.contrib_min == 1 && state.contrib_max == u64::MAX,
                        "Afectas (>$0)",
                    )
                    .clicked()
                {
                    state.contrib_min_str = "1".into();
                    state.contrib_max_str.clear();
                    changed = true;
                }
                for (lbl, v) in [(">$200k", "200k"), (">$1M", "1M")] {
                    let tv = parse_clp_str(v).unwrap_or(0);
                    if ui
                        .selectable_label(
                            state.contrib_min == tv && state.contrib_max == u64::MAX,
                            lbl,
                        )
                        .clicked()
                    {
                        state.contrib_min_str = v.into();
                        state.contrib_max_str.clear();
                        changed = true;
                    }
                }
            });

            // Exención
            ui.label(RichText::new("Exención fiscal").small().strong());
            ui.horizontal_wrapped(|ui| {
                for (lbl, val) in [
                    ("Todas", ExencionFilter::All),
                    ("Con exención", ExencionFilter::ConExencion),
                    ("Sin exención", ExencionFilter::SinExencion),
                    ("Indefinida", ExencionFilter::Indefinida),
                ] {
                    if ui.selectable_label(state.exencion_mode == val, lbl).clicked() {
                        state.exencion_mode = val;
                        changed = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("Térm. mín:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.anio_ex_min_str)
                            .id(egui::Id::new(format!("cat_anio_ex_min{id_sfx}")))
                            .hint_text("2026")
                            .desired_width(54.0),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.label("máx:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.anio_ex_max_str)
                            .id(egui::Id::new(format!("cat_anio_ex_max{id_sfx}")))
                            .hint_text("2055")
                            .desired_width(54.0),
                    )
                    .changed()
                {
                    changed = true;
                }
            });

            // Terreno SII
            ui.horizontal(|ui| {
                ui.label(RichText::new("Terreno SII").small().strong());
                if ui.selectable_label(state.terr_sii_ha, "ha").clicked() {
                    state.terr_sii_ha = true;
                    changed = true;
                }
                if ui.selectable_label(!state.terr_sii_ha, "m²").clicked() {
                    state.terr_sii_ha = false;
                    changed = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("Mín:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.terr_sii_min_str)
                            .id(egui::Id::new(format!("cat_terr_sii_min{id_sfx}")))
                            .hint_text(if state.terr_sii_ha { "Ej: 5" } else { "Ej: 500" })
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.label("Máx:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.terr_sii_max_str)
                            .id(egui::Id::new(format!("cat_terr_sii_max{id_sfx}")))
                            .hint_text("Sin máx")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
        });

    // 2. Variación de Avalúo (%)
    let var_lbl = if state.has_var_filter() {
        "Variación de Avalúo (Δ%) ●"
    } else {
        "Variación de Avalúo (Δ%)"
    };
    egui::CollapsingHeader::new(RichText::new(var_lbl).small().strong())
        .id_salt(format!("cat_flt_var{id_sfx}"))
        .default_open(false)
        .show(ui, |ui| {
            if index.period_count < 2 {
                ui.label(
                    RichText::new(format!(
                        "Solo {} periodo cargado ({}). Agrega más semestres en data/catastros/ para activar Δ%.",
                        index.period_count, index.latest_period_label
                    ))
                    .small()
                    .color(Color32::from_rgb(250, 204, 21)),
                );
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(state.var_mode == VarMode::LastVsPrev, "Últ. vs ant.")
                    .clicked()
                {
                    state.var_mode = VarMode::LastVsPrev;
                    changed = true;
                }
                if ui
                    .selectable_label(state.var_mode == VarMode::TotalHistory, "Total historial")
                    .clicked()
                {
                    state.var_mode = VarMode::TotalHistory;
                    changed = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("Mín %:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.var_min_str)
                            .id(egui::Id::new(format!("cat_var_min{id_sfx}")))
                            .hint_text("Ej: 10")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.label("Máx %:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.var_max_str)
                            .id(egui::Id::new(format!("cat_var_max{id_sfx}")))
                            .hint_text("Ej: 50")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.horizontal_wrapped(|ui| {
                let is_all = state.var_min_x10 == i16::MIN && state.var_max_x10 == i16::MAX;
                if ui.selectable_label(is_all, "Todas").clicked() {
                    state.var_min_str.clear();
                    state.var_max_str.clear();
                    changed = true;
                }
                for (lbl, lo, hi) in [
                    ("Subió >0%", "0.1", ""),
                    (">+10%", "10", ""),
                    (">+25%", "25", ""),
                    ("Bajó <0%", "", "-0.1"),
                ] {
                    let lo_v = parse_pct_x10_str(lo).unwrap_or(i16::MIN);
                    let hi_v = parse_pct_x10_str(hi).unwrap_or(i16::MAX);
                    if ui
                        .selectable_label(state.var_min_x10 == lo_v && state.var_max_x10 == hi_v, lbl)
                        .clicked()
                    {
                        state.var_min_str = lo.into();
                        state.var_max_str = hi.into();
                        changed = true;
                    }
                }
            });
        });

    // 2b. Diferencia porcentual entre superficie real del polígono y terreno SII
    let adiff_lbl = if state.has_area_diff_filter() {
        "Dif. Terreno Políg. vs SII (Δ%) ●"
    } else {
        "Dif. Terreno Políg. vs SII (Δ%)"
    };
    egui::CollapsingHeader::new(RichText::new(adiff_lbl).small().strong())
        .id_salt(format!("cat_flt_adiff{id_sfx}"))
        .default_open(false)
        .show(ui, |ui| {
            ui.label(
                RichText::new("(Polígono − SII) / SII × 100 · agrupa roles con varios polígonos")
                    .small()
                    .weak(),
            );
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(!state.area_diff_abs, "Con signo")
                    .clicked()
                {
                    state.area_diff_abs = false;
                    changed = true;
                }
                if ui
                    .selectable_label(state.area_diff_abs, "|Δ%| absoluta")
                    .clicked()
                {
                    state.area_diff_abs = true;
                    changed = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("Mín %:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.area_diff_min_str)
                            .id(egui::Id::new(format!("cat_adiff_min{id_sfx}")))
                            .hint_text("Ej: 10")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.label("Máx %:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.area_diff_max_str)
                            .id(egui::Id::new(format!("cat_adiff_max{id_sfx}")))
                            .hint_text("Sin máx")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.horizontal_wrapped(|ui| {
                let is_all =
                    state.area_diff_min_x10 == i16::MIN && state.area_diff_max_x10 == i16::MAX;
                if ui.selectable_label(is_all, "Todas").clicked() {
                    state.area_diff_min_str.clear();
                    state.area_diff_max_str.clear();
                    state.area_diff_abs = false;
                    changed = true;
                }
                for (lbl, is_abs, lo, hi) in [
                    ("Políg. > SII (+10%)", false, "10", ""),
                    (">+25%", false, "25", ""),
                    ("<-10%", false, "", "-10"),
                    ("|Dif.| ≥ 20%", true, "20", ""),
                ] {
                    let lo_v = parse_pct_x10_str(lo).unwrap_or(i16::MIN);
                    let hi_v = parse_pct_x10_str(hi).unwrap_or(i16::MAX);
                    if ui
                        .selectable_label(
                            state.area_diff_abs == is_abs
                                && state.area_diff_min_x10 == lo_v
                                && state.area_diff_max_x10 == hi_v,
                            lbl,
                        )
                        .clicked()
                    {
                        state.area_diff_abs = is_abs;
                        state.area_diff_min_str = lo.into();
                        state.area_diff_max_str = hi.into();
                        changed = true;
                    }
                }
            });
        });

    // 3. Construcciones (cantidad, m², m³, año, pisos, calidad, material, destino, condición)
    let con_lbl = if state.has_const_filter() {
        "Construcciones (cant., m², año, mat., cal.) ●"
    } else {
        "Construcciones (cant., m², año, mat., cal.)"
    };
    egui::CollapsingHeader::new(RichText::new(con_lbl).small().strong())
        .id_salt(format!("cat_flt_const{id_sfx}"))
        .default_open(false)
        .show(ui, |ui| {
            // Cantidad
            ui.label(RichText::new("Cantidad de construcciones (#)").small().strong());
            ui.horizontal(|ui| {
                ui.label("Mín:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.const_cnt_min_str)
                            .id(egui::Id::new(format!("cat_cnt_min{id_sfx}")))
                            .hint_text("0")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.label("Máx:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.const_cnt_max_str)
                            .id(egui::Id::new(format!("cat_cnt_max{id_sfx}")))
                            .hint_text("Sin máx")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.horizontal_wrapped(|ui| {
                let all_c = state.const_cnt_min == 0 && state.const_cnt_max == u16::MAX;
                if ui.selectable_label(all_c, "Todas").clicked() {
                    state.const_cnt_min_str.clear();
                    state.const_cnt_max_str.clear();
                    changed = true;
                }
                for (lbl, lo, hi) in [("Sin (0)", "0", "0"), ("≥1", "1", ""), ("≥2", "2", ""), ("≥5", "5", "")] {
                    let lo_v = parse_u16_str(lo).unwrap_or(0);
                    let hi_v = parse_u16_str(hi).unwrap_or(u16::MAX);
                    if ui
                        .selectable_label(state.const_cnt_min == lo_v && state.const_cnt_max == hi_v, lbl)
                        .clicked()
                    {
                        state.const_cnt_min_str = lo.into();
                        state.const_cnt_max_str = hi.into();
                        changed = true;
                    }
                }
            });

            // Superficie construida (m²)
            ui.add_space(3.0);
            ui.label(RichText::new("Superficie construida (m²)").small().strong());
            ui.horizontal(|ui| {
                ui.label("Mín:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.const_m2_min_str)
                            .id(egui::Id::new(format!("cat_m2_min{id_sfx}")))
                            .hint_text("Ej: 150")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.label("Máx:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.const_m2_max_str)
                            .id(egui::Id::new(format!("cat_m2_max{id_sfx}")))
                            .hint_text("Sin máx")
                            .desired_width(pair_w),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.horizontal_wrapped(|ui| {
                let all_m = state.const_m2_min <= 0.0 && !state.const_m2_max.is_finite();
                if ui.selectable_label(all_m, "Todas").clicked() {
                    state.const_m2_min_str.clear();
                    state.const_m2_max_str.clear();
                    changed = true;
                }
                for (lbl, lo) in [(">100", "100"), (">300", "300"), (">1.000", "1000")] {
                    let lo_v = parse_f32_str(lo).unwrap_or(0.0);
                    if ui
                        .selectable_label(
                            (state.const_m2_min - lo_v).abs() < 0.1 && !state.const_m2_max.is_finite(),
                            lbl,
                        )
                        .clicked()
                    {
                        state.const_m2_min_str = lo.into();
                        state.const_m2_max_str.clear();
                        changed = true;
                    }
                }
            });

            // Volumen silos/estanques (m³)
            ui.horizontal(|ui| {
                ui.label(RichText::new("Vol. m³:").small());
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.const_m3_min_str)
                            .id(egui::Id::new(format!("cat_m3_min{id_sfx}")))
                            .hint_text("Mín")
                            .desired_width(58.0),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.const_m3_max_str)
                            .id(egui::Id::new(format!("cat_m3_max{id_sfx}")))
                            .hint_text("Máx")
                            .desired_width(58.0),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui.small_button(">0").clicked() {
                    state.const_m3_min_str = "1".into();
                    state.const_m3_max_str.clear();
                    changed = true;
                }
            });

            // Año de construcción & Pisos
            ui.add_space(3.0);
            ui.label(RichText::new("Año de construcción (Serie N) y pisos").small().strong())
                .on_hover_text("Filtra predios que registren construcciones dentro de ese rango de años (Serie Agrícola SII no incluye año).");
            ui.horizontal(|ui| {
                ui.label("Año ≥");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.anio_const_min_str)
                            .id(egui::Id::new(format!("cat_anio_c_min{id_sfx}")))
                            .hint_text("2010")
                            .desired_width(54.0),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.label("≤");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.anio_const_max_str)
                            .id(egui::Id::new(format!("cat_anio_c_max{id_sfx}")))
                            .hint_text("2026")
                            .desired_width(54.0),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("Pisos ≥");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.pisos_min_str)
                            .id(egui::Id::new(format!("cat_pisos_min{id_sfx}")))
                            .hint_text("1")
                            .desired_width(42.0),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.label("≤");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.pisos_max_str)
                            .id(egui::Id::new(format!("cat_pisos_max{id_sfx}")))
                            .hint_text("Máx")
                            .desired_width(42.0),
                    )
                    .changed()
                {
                    changed = true;
                }
            });

            // Calidad (bits 1..5 + 0 sin dato)
            ui.add_space(3.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Calidad:").small().strong());
                if ui.small_button("Todas").clicked() {
                    state.cal_mask = u8::MAX;
                    changed = true;
                }
                if ui.small_button("Ninguna").clicked() {
                    state.cal_mask = 0;
                    changed = true;
                }
            });
            ui.horizontal_wrapped(|ui| {
                for cal in [1u8, 2, 3, 4, 5, 0] {
                    let bit = calidad_bit(cal);
                    if (index.present_cal_mask & bit) == 0 {
                        continue;
                    }
                    let mut on = (state.cal_mask & bit) != 0;
                    let lbl = if cal == 0 {
                        "Sin dato".into()
                    } else {
                        format!("{cal} {}", calidad_nombre(cal))
                    };
                    if ui.checkbox(&mut on, lbl).changed() {
                        if state.cal_mask == u8::MAX {
                            state.cal_mask = index.present_cal_mask;
                        }
                        if on {
                            state.cal_mask |= bit;
                        } else {
                            state.cal_mask &= !bit;
                        }
                        changed = true;
                    }
                }
            });

            // Material estructural (sub-colapsable)
            let mat_lbl = if state.mat_mask != u32::MAX {
                "Material estructural ●"
            } else {
                "Material estructural"
            };
            egui::CollapsingHeader::new(RichText::new(mat_lbl).small().strong())
                .id_salt(format!("cat_flt_mat{id_sfx}"))
                .default_open(false)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.small_button("Todos").clicked() {
                            state.mat_mask = u32::MAX;
                            changed = true;
                        }
                        if ui.small_button("Ninguno").clicked() {
                            state.mat_mask = 0;
                            changed = true;
                        }
                    });
                    for (i, &mc) in MATERIAL_CODES.iter().enumerate() {
                        let bit = 1u32 << i;
                        if (index.present_mat_mask & bit) == 0 {
                            continue;
                        }
                        let mut on = (state.mat_mask & bit) != 0;
                        let lbl = format!("{} ({})", material_nombre(mc), code2_str(mc));
                        if ui.checkbox(&mut on, lbl).changed() {
                            if state.mat_mask == u32::MAX {
                                state.mat_mask = index.present_mat_mask;
                            }
                            if on {
                                state.mat_mask |= bit;
                            } else {
                                state.mat_mask &= !bit;
                            }
                            changed = true;
                        }
                    }
                    if (index.present_mat_mask & MATERIAL_OTHER_BIT) != 0 {
                        let mut on = (state.mat_mask & MATERIAL_OTHER_BIT) != 0;
                        if ui.checkbox(&mut on, "Otro material").changed() {
                            if state.mat_mask == u32::MAX {
                                state.mat_mask = index.present_mat_mask;
                            }
                            if on {
                                state.mat_mask |= MATERIAL_OTHER_BIT;
                            } else {
                                state.mat_mask &= !MATERIAL_OTHER_BIT;
                            }
                            changed = true;
                        }
                    }
                });

            // Condición especial
            let cond_lbl = if state.cond_mask != u16::MAX {
                "Condición especial ●"
            } else {
                "Condición especial"
            };
            egui::CollapsingHeader::new(RichText::new(cond_lbl).small().strong())
                .id_salt(format!("cat_flt_cond{id_sfx}"))
                .default_open(false)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.small_button("Todas").clicked() {
                            state.cond_mask = u16::MAX;
                            changed = true;
                        }
                        if ui.small_button("Ninguna").clicked() {
                            state.cond_mask = 0;
                            changed = true;
                        }
                    });
                    for (i, &cc) in COND_CODES.iter().enumerate() {
                        let bit = 1u16 << i;
                        if (index.present_cond_mask & bit) == 0 {
                            continue;
                        }
                        let mut on = (state.cond_mask & bit) != 0;
                        let lbl = if cc == *b"PC" {
                            "Especial (PC)".into()
                        } else {
                            format!("{} ({})", condicion_nombre(cc), code2_str(cc))
                        };
                        if ui.checkbox(&mut on, lbl).changed() {
                            if state.cond_mask == u16::MAX {
                                state.cond_mask = index.present_cond_mask;
                            }
                            if on {
                                state.cond_mask |= bit;
                            } else {
                                state.cond_mask &= !bit;
                            }
                            changed = true;
                        }
                    }
                    if (index.present_cond_mask & COND_NONE_BIT) != 0 {
                        let mut on = (state.cond_mask & COND_NONE_BIT) != 0;
                        if ui.checkbox(&mut on, "Sin condición esp.").changed() {
                            if state.cond_mask == u16::MAX {
                                state.cond_mask = index.present_cond_mask;
                            }
                            if on {
                                state.cond_mask |= COND_NONE_BIT;
                            } else {
                                state.cond_mask &= !COND_NONE_BIT;
                            }
                            changed = true;
                        }
                    }
                });

            // Destino de construcción
            let cd_lbl = if state.const_dest_mask != u32::MAX {
                "Destino de construcción ●"
            } else {
                "Destino de construcción"
            };
            egui::CollapsingHeader::new(RichText::new(cd_lbl).small().strong())
                .id_salt(format!("cat_flt_cdest{id_sfx}"))
                .default_open(false)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.small_button("Todos").clicked() {
                            state.const_dest_mask = u32::MAX;
                            changed = true;
                        }
                        if ui.small_button("Ninguno").clicked() {
                            state.const_dest_mask = 0;
                            changed = true;
                        }
                    });
                    for ch in b'A'..=b'Z' {
                        let bit = const_dest_bit(ch);
                        if (index.present_const_dest_mask & bit) == 0 {
                            continue;
                        }
                        let mut on = (state.const_dest_mask & bit) != 0;
                        let lbl = if ch == b'P' {
                            "Casa Patronal / Públ. (P)".into()
                        } else {
                            format!("{} ({})", destino_nombre_serie(ch as char, b'N'), ch as char)
                        };
                        if ui.checkbox(&mut on, lbl).changed() {
                            if state.const_dest_mask == u32::MAX {
                                state.const_dest_mask = index.present_const_dest_mask;
                            }
                            if on {
                                state.const_dest_mask |= bit;
                            } else {
                                state.const_dest_mask &= !bit;
                            }
                            changed = true;
                        }
                    }
                });
        });

    // 4. Suelos agrícolas
    let soil_lbl = if state.has_soil_filter() {
        "Suelos agrícolas ●"
    } else {
        "Suelos agrícolas"
    };
    egui::CollapsingHeader::new(RichText::new(soil_lbl).small().strong())
        .id_salt(format!("cat_flt_soil{id_sfx}"))
        .default_open(false)
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.small_button("Todos").clicked() {
                    state.soil_mask = u32::MAX;
                    changed = true;
                }
                if ui.small_button("Ninguno").clicked() {
                    state.soil_mask = 0;
                    changed = true;
                }
                if ui.small_button("Solo Riego").clicked() {
                    state.soil_mask = index.present_soil_mask & SOIL_RIEGO_MASK;
                    changed = true;
                }
                if ui.small_button("Solo Secano").clicked() {
                    state.soil_mask = index.present_soil_mask & SOIL_SECANO_MASK;
                    changed = true;
                }
            });
            for (i, &sc) in SOIL_CODES.iter().enumerate() {
                let bit = 1u32 << i;
                if (index.present_soil_mask & bit) == 0 {
                    continue;
                }
                let mut on = (state.soil_mask & bit) != 0;
                let lbl = format!("{} — {}", code2_str(sc), suelo_nombre(sc));
                if ui.checkbox(&mut on, lbl).changed() {
                    if state.soil_mask == u32::MAX {
                        state.soil_mask = index.present_soil_mask;
                    }
                    if on {
                        state.soil_mask |= bit;
                    } else {
                        state.soil_mask &= !bit;
                    }
                    changed = true;
                }
            }
            if (index.present_soil_mask & SOIL_OTHER_BIT) != 0 {
                let mut on = (state.soil_mask & SOIL_OTHER_BIT) != 0;
                if ui.checkbox(&mut on, "Otro suelo").changed() {
                    if state.soil_mask == u32::MAX {
                        state.soil_mask = index.present_soil_mask;
                    }
                    if on {
                        state.soil_mask |= SOIL_OTHER_BIT;
                    } else {
                        state.soil_mask &= !SOIL_OTHER_BIT;
                    }
                    changed = true;
                }
            }
        });

    if changed {
        state.sync_parsed();
    }
    changed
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

    #[test]
    fn consolidate_merges_mixed_series_soils_and_deduplicates_roles() {
        let mk_snap = |year: u16, sem: u8, serie: u8, av: u64, ex: u64, con: u64, t_m2: f64, c_m2: f32, soils: Vec<SoilRecord>, consts: Vec<ConstRecord>| CatastroSnapshot {
            year,
            semester: sem,
            avaluo_total: av,
            avaluo_exento: ex,
            contrib_semestral: con,
            cuota_trimestral: con / 2,
            terreno_m2: t_m2,
            const_m2: c_m2,
            const_m3: 0.0,
            anio_termino_exencion: 0,
            serie,
            ubicacion: if serie == b'A' { b'R' } else { b'U' },
            destino: if serie == b'A' { b'A' } else { b'H' },
            flags: SNAP_FLAG_DETALLE | SNAP_FLAG_ROL_COBRO,
            direccion: "TEST".into(),
            bc1: String::new(),
            bc2: String::new(),
            padre: String::new(),
            constructions: consts,
            soils,
        };

        let h_a = RoleHistory {
            snapshots: vec![mk_snap(
                2026,
                2,
                b'A',
                100_000_000,
                10_000_000,
                400_000,
                50_000.0,
                120.0,
                vec![
                    SoilRecord { superficie_ha: 3.0, codigo: *b"1R" },
                    SoilRecord { superficie_ha: 2.0, codigo: *b"3R" },
                ],
                vec![ConstRecord {
                    superficie: 120.0,
                    linea: 1,
                    anio: 0,
                    material: *b"C ",
                    condicion: *b"  ",
                    calidad: 3,
                    destino: b'P',
                    pisos: 1,
                    es_m3: false,
                }],
            )],
        };
        let h_n = RoleHistory {
            snapshots: vec![
                mk_snap(
                    2025,
                    2,
                    b'N',
                    40_000_000,
                    0,
                    150_000,
                    500.0,
                    80.0,
                    vec![],
                    vec![],
                ),
                mk_snap(
                    2026,
                    2,
                    b'N',
                    50_000_000,
                    20_000_000,
                    180_000,
                    500.0,
                    80.0,
                    vec![SoilRecord { superficie_ha: 1.5, codigo: *b"1R" }],
                    vec![ConstRecord {
                        superficie: 80.0,
                        linea: 1,
                        anio: 2015,
                        material: *b"B ",
                        condicion: *b"  ",
                        calidad: 2,
                        destino: b'H',
                        pisos: 2,
                        es_m3: false,
                    }],
                ),
            ],
        };

        // Incluimos (7301, 500, 10) DOS veces para verificar deduplicación de multi-polígono
        let inputs = vec![
            ConsolidateInput { comuna_code: 7301, manzana: 500, predio: 10, area_poly_m2: 25_000.0, history: Some(&h_a) },
            ConsolidateInput { comuna_code: 7301, manzana: 500, predio: 10, area_poly_m2: 25_000.0, history: Some(&h_a) },
            ConsolidateInput { comuna_code: 7301, manzana: 100, predio: 5, area_poly_m2: 500.0, history: Some(&h_n) },
        ];

        let cons = consolidate_inputs(&inputs);
        assert_eq!(cons.len(), 2);

        // 2025-S2 solo tiene datos de 1/2 roles
        assert_eq!(cons[0].year, 2025);
        assert_eq!(cons[0].total_roles, 2);
        assert_eq!(cons[0].roles_with_data, 1);
        assert_eq!(cons[0].avaluo_total, 40_000_000);
        assert_eq!(cons[0].serie, b'N');

        // 2026-S2 suma ambos roles SIN duplicar el primero
        assert_eq!(cons[1].year, 2026);
        assert_eq!(cons[1].total_roles, 2);
        assert_eq!(cons[1].roles_with_data, 2);
        assert_eq!(cons[1].avaluo_total, 150_000_000);
        assert_eq!(cons[1].avaluo_exento, 30_000_000);
        assert_eq!(cons[1].contrib_semestral, 580_000);
        assert!((cons[1].terreno_m2 - 50_500.0).abs() < 0.1);
        assert!((cons[1].const_m2 - 200.0).abs() < 0.1);
        assert_eq!(cons[1].serie, b'M'); // Mixta (A+N)
        assert_eq!(cons[1].ubicacion, b'M'); // Mixta (R+U)
        assert_eq!(cons[1].constructions.len(), 2);
        assert_eq!(cons[1].constructions[0].rol, "7301-100-5");
        assert_eq!(cons[1].constructions[1].rol, "7301-500-10");
        assert_eq!(cons[1].constructions[1].serie, b'A');
        // Suelos agrupados por código: 1R = 3.0 + 1.5 = 4.5 ha; 3R = 2.0 ha
        assert_eq!(cons[1].soils.len(), 2);
        assert_eq!(cons[1].soils[0].codigo, *b"1R");
        assert!((cons[1].soils[0].superficie_ha - 4.5).abs() < 0.001);
        assert_eq!(cons[1].soils[1].codigo, *b"3R");
        assert!((cons[1].soils[1].superficie_ha - 2.0).abs() < 0.001);
    }

    #[test]
    fn filter_index_and_bitmask_matcher_cover_all_variables() {
        let m_agro = CatastroFilterMeta {
            contrib_semestral: 450_000,
            avaluo_exento: 15_000_000,
            terreno_sii_m2: 120_000.0,
            const_m2: 280.0,
            const_m3: 90.0,
            mat_mask: material_bit(*b"C ") | material_bit(*b"SA"),
            soil_mask: soil_bit(*b"1R") | soil_bit(*b"3R"),
            const_dest_mask: const_dest_bit(b'P') | const_dest_bit(b'L'),
            cond_mask: cond_bit(*b"CA") | cond_bit(*b"  "),
            const_count: 2,
            anio_const_min: 2008,
            anio_const_max: 2021,
            anio_termino_exencion: 2055,
            avaluo_var_last_x10: 125,  // +12.5%
            avaluo_var_total_x10: 480, // +48.0%
            area_diff_x10: 185,        // +18.5%
            calidad_mask: calidad_bit(2) | calidad_bit(4),
            pisos_max: 2,
            serie: b'A',
            ubicacion: b'R',
            flags: META_FLAG_PRESENT | META_FLAG_ASEO | META_FLAG_EX_INDEF | META_FLAG_HAS_BC,
        };
        let m_empty = CatastroFilterMeta::default();

        let mut f = CatastroFilterState::default();
        assert!(!f.is_active());

        f.const_cnt_min = 2;
        assert!(f.is_active());
        assert!(f.matches(&m_agro));
        assert!(!f.matches(&m_empty));

        f.mat_mask = material_bit(*b"SA");
        assert!(f.matches(&m_agro));
        f.mat_mask = material_bit(*b"F ");
        assert!(!f.matches(&m_agro));
        f.mat_mask = u32::MAX;

        f.soil_mask = SOIL_RIEGO_MASK;
        assert!(f.matches(&m_agro));
        f.soil_mask = SOIL_SECANO_MASK;
        assert!(!f.matches(&m_agro));
        f.soil_mask = u32::MAX;

        f.cal_mask = calidad_bit(2);
        assert!(f.matches(&m_agro));
        f.cal_mask = calidad_bit(5);
        assert!(!f.matches(&m_agro));
        f.cal_mask = u8::MAX;

        f.anio_const_min = 2020;
        assert!(f.matches(&m_agro));
        f.anio_const_min = 2024;
        assert!(!f.matches(&m_agro));
        f.anio_const_min = 0;

        f.const_m2_min = 250.0;
        f.const_m3_min = 50.0;
        f.pisos_min = 2;
        assert!(f.matches(&m_agro));

        f.var_mode = VarMode::LastVsPrev;
        f.var_min_x10 = 100; // >= +10.0%
        assert!(f.matches(&m_agro));
        f.var_min_x10 = 200; // >= +20.0%
        assert!(!f.matches(&m_agro));
        f.var_mode = VarMode::TotalHistory;
        assert!(f.matches(&m_agro)); // +48.0% >= +20.0%

        f.exencion_mode = ExencionFilter::Indefinida;
        f.aseo_only = true;
        f.bc_only = true;
        assert!(f.matches(&m_agro));

        f.area_diff_min_x10 = 100; // >= +10.0%
        assert!(f.matches(&m_agro));
        f.area_diff_min_x10 = 250; // >= +25.0%
        assert!(!f.matches(&m_agro));
        assert_eq!(compute_area_diff_x10(10_000.0, 12_500.0), 250);
        assert_eq!(compute_area_diff_x10(10_000.0, 8_000.0), -200);
        assert_eq!(compute_area_diff_x10(0.0, 10_000.0), NO_VAR_X10);
        f.area_diff_abs = true;
        f.area_diff_min_x10 = 200;
        let m_neg = CatastroFilterMeta {
            area_diff_x10: -250,
            ..m_agro
        };
        assert!(f.matches(&m_neg));

        f.reset();
        assert!(!f.is_active());
    }

    #[test]
    fn real_catastro_filter_index_builds_cleanly() {
        let p = std::path::PathBuf::from("data/catastro.bin");
        if !p.exists() {
            return;
        }
        let mut store = CatastroStore::open(&p).expect("open real catastro.bin");
        let keys = [(7206, 124, 2), (7206, 1, 2), (9999, 999, 999)];
        let areas = [50_000.0_f32, 300.0_f32, 1_000.0_f32];
        let idx = store.build_filter_index(&keys, &areas);
        assert!(idx.loaded);
        assert_eq!(idx.matched_props, 2);
        assert!(idx.get(0).unwrap().is_present());
        assert_eq!(idx.get(0).unwrap().serie, b'A');
        assert!(idx.get(0).unwrap().soil_mask != 0);
        assert!(idx.get(0).unwrap().const_count >= 1);
        assert!(idx.get(1).unwrap().is_present());
        assert_eq!(idx.get(1).unwrap().serie, b'N');
        assert!(!idx.get(2).unwrap().is_present());
    }

    #[test]
    fn collect_frutales_deduplicates_and_counts_species() {
        let mk = |pred: u32, txt: Option<&'static str>| {
            (
                SelectedRoleContext {
                    comuna_code: 7301,
                    manzana: 507,
                    predio: pred,
                    comuna_name: "LINARES",
                    direccion_sii: "",
                    area_poly_m2: 10_000.0,
                    avaluo_roles_bin: 0,
                    destino_roles_bin: 'A',
                    sem_roles_bin: 1,
                    anio_roles_bin: 2026,
                    bc_roles_bin: "",
                    frutales_text: txt,
                    remate: None,
                },
                10_000.0,
            )
        };
        let roles = vec![
            mk(108, Some("ARANDANO AMERICANO, CEREZO, CEREZO")),
            mk(109, Some("CEREZO")),
            mk(110, None),
        ];
        let (rows, counts) = collect_frutales(&roles, true, (7301, 507, 108));
        assert_eq!(rows.len(), 3);
        assert_eq!(counts, vec![("CEREZO".to_owned(), 2), ("ARANDANO AMERICANO".to_owned(), 1)]);

        let (single_rows, single_counts) = collect_frutales(&roles, false, (7301, 507, 108));
        assert_eq!(single_rows.len(), 2);
        assert_eq!(single_counts.len(), 2);
    }

    #[test]
    fn sibling_index_groups_by_dir_and_filters_generic_noise() {
        let mut store = CatastroStore::empty();
        let keys = [
            (7301, 500, 1),
            (7301, 500, 2),
            (7301, 500, 3),
            (7301, 600, 1),
        ];
        let dirs = [
            "FUNDO SAN JOSE LOTE 1",
            "FUNDO SAN JOSE LOTE 1",
            "FUNDO SAN JOSE LOTE 1",
            "OTRA DIRECCION DISTINTA",
        ];
        let sib = store.build_sibling_index(&keys, &dirs);
        assert_eq!(sib.get(0).len(), 2);
        assert!(sib.get(0).iter().all(|e| e.reason == SiblingReason::Direccion));
        assert!(sib.get(3).is_empty());
    }

    #[test]
    fn sharded_catastro_and_fidx_roundtrip() {
        let tmp = std::env::temp_dir().join("visor_cat_shard_fidx_test");
        let _ = std::fs::remove_dir_all(&tmp);
        let cdir = tmp.join("comunas");
        let p1 = cdir.join("VII_LINARES").join("catastro.cbin");
        let p2 = cdir.join("XVI_CHILLAN").join("catastro.cbin");
        let make_cbin = |path: &Path, com: u32, mz: u32, pr: u32| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let dir = b"CAMINO TEST";
            let periods_off = HEADER_SIZE as u64;
            let roles_off = periods_off + PERIOD_SIZE as u64;
            let snaps_off = roles_off + ROLE_IDX_SIZE as u64;
            let consts_off = snaps_off + SNAP_SIZE as u64;
            let soils_off = consts_off;
            let strings_off = soils_off;
            let mut b = vec![0u8; strings_off as usize + dir.len()];
            b[0..8].copy_from_slice(MAGIC);
            b[8..12].copy_from_slice(&1u32.to_le_bytes());
            b[12..16].copy_from_slice(&1u32.to_le_bytes());
            b[16..20].copy_from_slice(&1u32.to_le_bytes());
            b[20..24].copy_from_slice(&1u32.to_le_bytes());
            b[32..36].copy_from_slice(&(dir.len() as u32).to_le_bytes());
            b[36..44].copy_from_slice(&periods_off.to_le_bytes());
            b[44..52].copy_from_slice(&roles_off.to_le_bytes());
            b[52..60].copy_from_slice(&snaps_off.to_le_bytes());
            b[60..68].copy_from_slice(&consts_off.to_le_bytes());
            b[68..76].copy_from_slice(&soils_off.to_le_bytes());
            b[76..84].copy_from_slice(&strings_off.to_le_bytes());
            let po = periods_off as usize;
            b[po..po + 2].copy_from_slice(&2026u16.to_le_bytes());
            b[po + 2] = 2;
            b[po + 3] = 2;
            let ro = roles_off as usize;
            b[ro..ro + 4].copy_from_slice(&com.to_le_bytes());
            b[ro + 4..ro + 8].copy_from_slice(&mz.to_le_bytes());
            b[ro + 8..ro + 12].copy_from_slice(&pr.to_le_bytes());
            b[ro + 12..ro + 16].copy_from_slice(&0u32.to_le_bytes());
            b[ro + 16..ro + 18].copy_from_slice(&1u16.to_le_bytes());
            let so = snaps_off as usize;
            b[so..so + 8].copy_from_slice(&50_000_000u64.to_le_bytes());
            b[so + 16..so + 24].copy_from_slice(&120_000u64.to_le_bytes());
            b[so + 32..so + 40].copy_from_slice(&10_000.0f64.to_le_bytes());
            b[so + 80..so + 82].copy_from_slice(&(dir.len() as u16).to_le_bytes());
            b[so + 85] = b'A';
            b[so + 86] = b'R';
            b[so + 87] = b'A';
            b[so + 88] = SNAP_FLAG_DETALLE;
            b[strings_off as usize..].copy_from_slice(dir);
            std::fs::write(path, b).unwrap();
        };
        make_cbin(&p1, 7301, 10, 1);
        make_cbin(&p2, 16101, 20, 2);
        let active = vec![
            crate::data::ActiveComunaEntry { key: "VII_LINARES".into(), code: 7301, name: "Linares".into(), num_props: 1 },
            crate::data::ActiveComunaEntry { key: "XVI_CHILLAN".into(), code: 16101, name: "Chillán".into(), num_props: 1 },
        ];
        let mut store = CatastroStore::open_sharded(&cdir, &active);
        assert!(store.is_loaded());
        assert_eq!(store.role_count(), 2);
        assert_eq!(store.lookup(7301, 10, 1).unwrap().snapshots[0].avaluo_total, 50_000_000);
        assert_eq!(store.lookup(16101, 20, 2).unwrap().snapshots[0].contrib_semestral, 120_000);
        let keys = vec![(7301, 10, 1), (16101, 20, 2)];
        let areas = vec![10_000.0, 10_000.0];
        let dirs = vec!["CAMINO TEST".to_owned(), "CAMINO TEST".to_owned()];
        let (ci1, _si1) = CatastroStore::load_or_build_filter_and_sibling_indices_sharded(&cdir, &active, &keys, &areas, &dirs);
        assert_eq!(ci1.matched_props, 2);
        assert!(cdir.join("VII_LINARES").join("catastro.fidx").exists());
        assert!(cdir.join("XVI_CHILLAN").join("catastro.fidx").exists());
        let (ci2, _si2) = CatastroStore::load_or_build_filter_and_sibling_indices_sharded(&cdir, &active, &keys, &areas, &dirs);
        assert_eq!(ci2.matched_props, 2);
        assert_eq!(ci2.meta[1].contrib_semestral, 120_000);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SiblingReason {
    Padre,
    BienComun,
    Direccion,
}

impl SiblingReason {
    pub fn label(self) -> &'static str {
        match self {
            SiblingReason::Padre => "Rol Padre",
            SiblingReason::BienComun => "Bien Común",
            SiblingReason::Direccion => "Dir. entorno",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SiblingEntry {
    pub prop_idx: u32,
    pub reason: SiblingReason,
}

pub struct SiblingIndex {
    ranges: Vec<(u32, u16)>,
    entries: Vec<SiblingEntry>,
}

impl SiblingIndex {
    pub fn empty() -> Self {
        Self {
            ranges: Vec::new(),
            entries: Vec::new(),
        }
    }

    #[inline]
    pub fn get(&self, prop_idx: u32) -> &[SiblingEntry] {
        let Some(&(start, count)) = self.ranges.get(prop_idx as usize) else {
            return &[];
        };
        if count == 0 {
            return &[];
        }
        let s = start as usize;
        let e = s.saturating_add(count as usize).min(self.entries.len());
        &self.entries[s..e]
    }
}

fn normalize_sibling_dir(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        let up = ch.to_ascii_uppercase();
        if up.is_ascii_alphanumeric() {
            out.push(up);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}
