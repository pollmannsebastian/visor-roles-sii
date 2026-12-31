//! Domain models, normalization, and SII lookup tables.

use crate::portal_empresas::theme;
use eframe::egui::Color32;
use serde::{Deserialize, Serialize};

/// Yearly historical record fetched on demand from SQLite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YearlyRecord {
    pub anio_comercial: i32,
    pub tramo_ventas: i32,
    pub n_trabajadores: i64,
    pub tramo_capital_positivo: Option<i32>,
    pub tramo_capital_negativo: Option<i32>,
    pub rubro: String,
    pub actividad_economica: String,
    pub region: String,
    pub comuna: String,
}

/// Full SII company detail loaded lazily from SQLite and cached in LRU.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanyDetail {
    pub rut_digits: String,
    pub dv: String,
    pub razon_social: String,
    pub ultimo_anio: i32,
    pub tramo_ventas: i32,
    pub n_trabajadores: i64,
    pub tramo_capital_positivo: Option<i32>,
    pub tramo_capital_negativo: Option<i32>,
    pub rubro: String,
    pub subrubro: String,
    pub actividad_economica: String,
    pub region: String,
    pub provincia: String,
    pub comuna: String,
    pub tipo_contribuyente: String,
    pub subtipo_contribuyente: String,
    pub fecha_inicio_actividades: String,
    pub fecha_termino_giro: String,
    pub history: Vec<YearlyRecord>,
}

/// Bitmask-backed filter passed to `GraphIndex::search`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFilter {
    pub query: String,
    /// Bitmask of allowed regions (bit i = region_id i). 0 = todas las regiones.
    pub region_mask: u32,
    /// Bitmask of allowed rubros (bit i = rubro_id i). 0 = todos los rubros.
    pub rubro_mask: u32,
    /// 1024-bit mask of allowed comunas (covers all ~419 SII comunas). All zeros = todas.
    pub comuna_mask: [u64; 16],
    pub min_tramo: u8,
    pub only_vigente: bool,
    pub only_with_edges: bool,
    pub limit: usize,
}

impl SearchFilter {
    #[inline]
    pub fn set_comuna(&mut self, id: usize, enabled: bool) {
        if id >= 1024 {
            return;
        }
        let word = id >> 6;
        let bit = 1u64 << (id & 63);
        if enabled {
            self.comuna_mask[word] |= bit;
        } else {
            self.comuna_mask[word] &= !bit;
        }
    }

    #[inline]
    pub fn has_comuna(&self, id: usize) -> bool {
        if id >= 1024 {
            return false;
        }
        (self.comuna_mask[id >> 6] & (1u64 << (id & 63))) != 0
    }

    #[inline]
    pub fn has_any_comuna(&self) -> bool {
        self.comuna_mask.iter().any(|&w| w != 0)
    }

    #[inline]
    pub fn selected_comuna_count(&self) -> usize {
        self.comuna_mask.iter().map(|w| w.count_ones() as usize).sum()
    }

    #[inline]
    pub fn clear_comunas(&mut self) {
        self.comuna_mask = [0u64; 16];
    }
}

impl Default for SearchFilter {
    fn default() -> Self {
        Self {
            query: String::new(),
            region_mask: 0,
            rubro_mask: 0,
            comuna_mask: [0u64; 16],
            min_tramo: 0,
            only_vigente: false,
            only_with_edges: false,
            limit: 150,
        }
    }
}

/// Result entry returned by `GraphIndex::search`.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchHit {
    pub node_id: u32,
    pub score: u32,
}

/// Fix UTF-8 strings that were previously decoded as Latin-1 (e.g. `InformaciÃ³n` -> `Información`).
pub fn fix_utf8_mojibake(s: &str) -> String {
    if !s.contains('Ã') && !s.contains('Â') {
        return s.to_string();
    }
    let mut bytes = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let cp = ch as u32;
        if cp <= 0xFF {
            bytes.push(cp as u8);
        } else {
            return s.to_string();
        }
    }
    match String::from_utf8(bytes) {
        Ok(fixed) => fixed,
        Err(_) => s.to_string(),
    }
}

/// Pre-normalize a string to uppercase ASCII without diacritics for zero-alloc substring matching.
pub fn normalize_ascii_upper(input: &str) -> String {
    let fixed = fix_utf8_mojibake(input);
    let mut out = String::with_capacity(fixed.len());
    let mut last_space = true;
    for ch in fixed.chars() {
        let mapped = match ch {
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'Á' | 'À' | 'Ä' | 'Â' | 'Ã' => Some('A'),
            'é' | 'è' | 'ë' | 'ê' | 'É' | 'È' | 'Ë' | 'Ê' => Some('E'),
            'í' | 'ì' | 'ï' | 'î' | 'Í' | 'Ì' | 'Ï' | 'Î' => Some('I'),
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' | 'Ó' | 'Ò' | 'Ö' | 'Ô' | 'Õ' => Some('O'),
            'ú' | 'ù' | 'ü' | 'û' | 'Ú' | 'Ù' | 'Ü' | 'Û' => Some('U'),
            'ñ' | 'Ñ' => Some('N'),
            'ç' | 'Ç' => Some('C'),
            c if c.is_ascii_alphanumeric() => Some(c.to_ascii_uppercase()),
            _ => None,
        };
        match mapped {
            Some(c) => {
                out.push(c);
                last_space = false;
            }
            None => {
                if !last_space {
                    out.push(' ');
                    last_space = true;
                }
            }
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Compute Chilean RUT check digit (mod 11).
pub fn compute_dv(rut_digits: u32) -> char {
    let mut n = rut_digits;
    let mut total: u32 = 0;
    let mut mul: u32 = 2;
    if n == 0 {
        return '0';
    }
    while n > 0 {
        total += (n % 10) * mul;
        n /= 10;
        mul = if mul < 7 { mul + 1 } else { 2 };
    }
    match 11 - (total % 11) {
        11 => '0',
        10 => 'K',
        d => char::from_digit(d, 10).unwrap_or('0'),
    }
}

/// Format numeric RUT + DV byte into Chilean display format `76.019.328-3`.
pub fn format_rut_u32(rut: u32, dv: u8) -> String {
    if rut == 0 {
        return String::new();
    }
    let digits = rut.to_string();
    let mut rev = String::with_capacity(digits.len() + 4);
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            rev.push('.');
        }
        rev.push(ch);
    }
    let body: String = rev.chars().rev().collect();
    let dv_char = if dv == 0 {
        compute_dv(rut)
    } else {
        (dv as char).to_ascii_uppercase()
    };
    format!("{}-{}", body, dv_char)
}

/// Construye el enlace de consulta en Nombre Rut y Firma con formato `XX.XXX.XXX-D`.
pub fn nombrefirma_url_from_formatted(rut_fmt: &str) -> String {
    format!("https://www.nombrerutyfirma.com/rut?term={}", rut_fmt.trim())
}

/// Construye el enlace directo a Nombre Rut y Firma a partir del número de RUT (ej. `20430337` → `20.430.337-1`).
pub fn nombrefirma_url(rut_num: u32) -> String {
    nombrefirma_url_from_formatted(&format_rut_u32(rut_num, 0))
}

/// Format an integer with dots as thousands separators (Chilean locale).
pub fn format_int(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::with_capacity(s.len() + 6);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push('.');
        }
        out.push(ch);
    }
    let formatted: String = out.chars().rev().collect();
    if n < 0 {
        format!("-{}", formatted)
    } else {
        formatted
    }
}

pub fn tramo_ventas_label(tramo: i32) -> &'static str {
    match tramo {
        0 => "Sin ventas / S/I",
        1 => "Sin ventas registradas",
        2 => "Micro 1 (0 - 200 UF)",
        3 => "Micro 2 (200 - 600 UF)",
        4 => "Micro 3 (600 - 2.400 UF)",
        5 => "Pequeña 1 (2.400 - 5.000 UF)",
        6 => "Pequeña 2 (5.000 - 10.000 UF)",
        7 => "Pequeña 3 (10.000 - 25.000 UF)",
        8 => "Mediana 1 (25.000 - 50.000 UF)",
        9 => "Mediana 2 (50.000 - 100.000 UF)",
        10 => "Grande 1 (100.000 - 200.000 UF)",
        11 => "Grande 2 (200.000 - 600.000 UF)",
        12 => "Grande 3 (600.000 - 1.000.000 UF)",
        13 => "Grande 4 (> 1.000.000 UF)",
        _ => "Tramo SII no especificado",
    }
}

pub fn tramo_ventas_short(tramo: i32) -> &'static str {
    match tramo {
        0 | 1 => "S/V",
        2..=4 => "Micro",
        5..=7 => "Pequeña",
        8..=9 => "Mediana",
        10..=13 => "Grande",
        _ => "S/I",
    }
}

pub fn tramo_ventas_midpoint_uf(tramo: i32) -> f64 {
    match tramo {
        2 => 100.0,
        3 => 400.0,
        4 => 1_500.0,
        5 => 3_700.0,
        6 => 7_500.0,
        7 => 17_500.0,
        8 => 37_500.0,
        9 => 75_000.0,
        10 => 150_000.0,
        11 => 400_000.0,
        12 => 800_000.0,
        13 => 1_500_000.0,
        _ => 0.0,
    }
}

pub fn tramo_capital_label(tramo: Option<i32>) -> &'static str {
    match tramo {
        None | Some(0) => "Sin información / $0",
        Some(1) => "Tramo 1 (hasta $1M)",
        Some(2) => "Tramo 2 ($1M - $5M)",
        Some(3) => "Tramo 3 ($5M - $10M)",
        Some(4) => "Tramo 4 ($10M - $25M)",
        Some(5) => "Tramo 5 ($25M - $50M)",
        Some(6) => "Tramo 6 ($50M - $100M)",
        Some(7) => "Tramo 7 ($100M - $250M)",
        Some(8) => "Tramo 8 ($250M - $500M)",
        Some(9) => "Tramo 9 ($500M - $1.000M)",
        Some(10) => "Tramo 10 (> $1.000M)",
        Some(_) => "Tramo SII",
    }
}

pub fn tier_color(tramo: u8) -> Color32 {
    match tramo {
        0 | 1 => theme::TEXT_MUTED,
        2..=4 => theme::ACCENT_TEAL,
        5..=7 => theme::ACCENT_SUCCESS,
        8..=9 => theme::ACCENT_AMBER,
        10..=13 => theme::ACCENT_FOCUS,
        _ => theme::TEXT_MUTED,
    }
}

/// Determine whether an owner name from SII/TGR likely corresponds to a legal entity / company.
pub fn is_likely_company_name(name: &str) -> bool {
    let norm = normalize_ascii_upper(name);
    if norm.is_empty() {
        return false;
    }
    let padded = format!(" {norm} ");
    const PHRASES: &[&str] = &[
        " S A ",
        " S EN C ",
        " SOCIEDAD ANONIMA ",
    ];
    if PHRASES.iter().any(|p| padded.contains(p)) {
        return true;
    }
    const KEYWORDS: &[&str] = &[
        "SPA",
        "SA",
        "LTDA",
        "LIMITADA",
        "EIRL",
        "SOCIEDAD",
        "SOC",
        "INVERSIONES",
        "AGRICOLA",
        "AGROINDUSTRIAL",
        "INMOBILIARIA",
        "CONSTRUCTORA",
        "COMERCIAL",
        "COMERCIALIZADORA",
        "FORESTAL",
        "GANADERA",
        "EXPORTADORA",
        "IMPORTADORA",
        "ASESORIAS",
        "SERVICIOS",
        "TRANSPORTES",
        "MINERA",
        "PESQUERA",
        "VITIVINICOLA",
        "VINEDOS",
        "VINA",
        "BANCO",
        "CORPORACION",
        "FUNDACION",
        "COOPERATIVA",
        "COMPANIA",
        "CIA",
        "EMPRESA",
        "EMPRESAS",
        "HOLDING",
        "GRUPO",
        "RENTAS",
        "ADMINISTRADORA",
        "FINANCIERA",
        "CONSULTORA",
        "INGENIERIA",
        "DISTRIBUIDORA",
        "INDUSTRIAL",
        "CPA",
        "MUNICIPALIDAD",
        "FISCO",
    ];
    norm.split_ascii_whitespace()
        .any(|tok| KEYWORDS.contains(&tok))
}

/// Clean an owner/deudor string for SII company search.
/// Returns `(primary, optional_fallback_without_legal_suffix)`.
pub fn clean_owner_query(raw: &str) -> (String, Option<String>) {
    let mut norm = normalize_ascii_upper(raw);
    for suf in [" Y OTROS", " Y OTRO"] {
        if let Some(stripped) = norm.strip_suffix(suf) {
            norm = stripped.trim().to_string();
        }
    }
    let primary = norm;
    let mut fb = primary.clone();
    loop {
        let mut changed = false;
        for suf in [
            " SOCIEDAD ANONIMA",
            " S EN C",
            " Y CIA",
            " COMPANIA",
            " LIMITADA",
            " LTDA",
            " EIRL",
            " SPA",
            " S A",
            " SA",
            " CPA",
            " CIA",
        ] {
            if let Some(stripped) = fb.strip_suffix(suf) {
                let trimmed = stripped.trim();
                if trimmed.len() >= 3 {
                    fb = trimmed.to_string();
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let fallback = if fb != primary && fb.len() >= 3 {
        Some(fb)
    } else {
        None
    };
    (primary, fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_ascii_upper() {
        assert_eq!(
            normalize_ascii_upper("Sociedad Agrícola & Viñedos Ñuble S.A."),
            "SOCIEDAD AGRICOLA VINEDOS NUBLE S A"
        );
        assert_eq!(
            normalize_ascii_upper("Sin InformaciÃ³n"),
            "SIN INFORMACION"
        );
    }

    #[test]
    fn test_fix_utf8_mojibake() {
        assert_eq!(fix_utf8_mojibake("Sin InformaciÃ³n"), "Sin Información");
        assert_eq!(fix_utf8_mojibake("Región Metropolitana"), "Región Metropolitana");
    }

    #[test]
    fn test_compute_dv_and_format() {
        assert_eq!(compute_dv(76019328), '3');
        assert_eq!(format_rut_u32(76019328, b'3'), "76.019.328-3");
        assert_eq!(format_rut_u32(50000100, 0), "50.000.100-3");
        assert_eq!(
            nombrefirma_url(20_430_337),
            "https://www.nombrerutyfirma.com/rut?term=20.430.337-1"
        );
    }

    #[test]
    fn test_is_likely_company_name() {
        assert!(is_likely_company_name("ASESORIAS E INVERSIONES VERONICA S.A."));
        assert!(is_likely_company_name("Agrícola Los Robles SpA"));
        assert!(is_likely_company_name("Inmobiliaria Ñuble Ltda."));
        assert!(is_likely_company_name("Exportadora y Comercializadora Sur EIRL"));
        assert!(!is_likely_company_name("RAFAEL ALCIDES ROJAS CARRASCO Y OTRO"));
        assert!(!is_likely_company_name("JUAN PEREZ GONZALEZ"));
        assert!(!is_likely_company_name(""));
    }

    #[test]
    fn test_clean_owner_query() {
        let (p, fb) = clean_owner_query("ASESORIAS E INVERSIONES VERONICA S.A. Y OTROS");
        assert_eq!(p, "ASESORIAS E INVERSIONES VERONICA S A");
        assert_eq!(fb.as_deref(), Some("ASESORIAS E INVERSIONES VERONICA"));

        let (p2, fb2) = clean_owner_query("AGROINDUSTRIAL VEAL SPA");
        assert_eq!(p2, "AGROINDUSTRIAL VEAL SPA");
        assert_eq!(fb2.as_deref(), Some("AGROINDUSTRIAL VEAL"));

        let (p3, fb3) = clean_owner_query("JUAN PEREZ Y OTRO");
        assert_eq!(p3, "JUAN PEREZ");
        assert_eq!(fb3, None);
    }
}
