//! Lector compacto de fuentes públicas V2 (`ENV2BIN1`, `visor_roles/data/entorno_v2.bin`):
//! - Límites Urbanos reales por comuna (Radio Urbano) + Zonificación PRC y Áreas de Riesgo (MINVU)
//! - Catastro Frutícola 2024 por ROL y especies (CIREN)
//! - Humedales y Uso de la Tierra 2021 (CONAF) + Humedales Urbanos declarados (MMA)
//! - Remates por contribuciones impagas por ROL (TGR, importación opcional desde CSV/JSON)

use crate::data::formatear_clp;
use crate::render::MeshBatch;
use eframe::egui::{self, Color32, Pos2, Rect, RichText};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::Path;

const MAGIC: &[u8; 8] = b"ENV2BIN1";
const HEADER_SIZE: usize = 160;
const HEADER_SIZE_V3: usize = 176;
const PROP_SIZE: usize = 20;
const STR_REF_SIZE: usize = 8;
const ZONE_SIZE: usize = 32;
const REMATE_SIZE_V1: usize = 44;
const REMATE_SIZE_V2: usize = 60;
const FRUT_TXT_SIZE: usize = 12;
const POLY_SIZE: usize = 24;
const RING_SIZE: usize = 8;
const VERT_SIZE: usize = 8;

pub const ENV_IN_URBANO: u16 = 1 << 0;
pub const ENV_IN_PRC_RIESGO: u16 = 1 << 1;
pub const ENV_IN_HUMEDAL: u16 = 1 << 2;
pub const ENV_NEAR_HUMEDAL_200: u16 = 1 << 3;
pub const ENV_HAS_FRUTAL: u16 = 1 << 4;
pub const ENV_HAS_BOSQUE_NATIVO: u16 = 1 << 5;
pub const ENV_EN_REMATE_TGR: u16 = 1 << 6;
pub const ENV_HAS_PLANTACION: u16 = 1 << 7;
pub const ENV_HAS_USO_AGRICOLA: u16 = 1 << 8;

#[inline(always)]
fn rd_u8(b: &[u8], off: usize) -> u8 {
    b[off]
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
fn rd_f64(b: &[u8], off: usize) -> f64 {
    f64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

#[inline(always)]
fn rd_f32(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn read_str(arena: &[u8], off: u32, len: u32) -> String {
    let s = off as usize;
    let e = s.saturating_add(len as usize);
    if len == 0 || e > arena.len() {
        return String::new();
    }
    String::from_utf8_lossy(&arena[s..e]).into_owned()
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EnvPropMeta {
    pub dist_urbano_m: f32,
    pub prc_zone_idx: u32,
    pub frut_mask: u32,
    pub flags: u16,
    pub dist_humedal_m: u16,
    pub remate_idx: u16,
    pub conaf_uso_idx: u8,
}

impl EnvPropMeta {
    #[inline(always)]
    pub fn in_urbano(&self) -> bool {
        (self.flags & ENV_IN_URBANO) != 0
    }
    #[inline(always)]
    pub fn in_prc_riesgo(&self) -> bool {
        (self.flags & ENV_IN_PRC_RIESGO) != 0
    }
    #[inline(always)]
    pub fn in_humedal(&self) -> bool {
        (self.flags & ENV_IN_HUMEDAL) != 0
    }
    #[inline(always)]
    pub fn near_humedal_200(&self) -> bool {
        (self.flags & ENV_NEAR_HUMEDAL_200) != 0
    }
    #[inline(always)]
    pub fn has_frutal(&self) -> bool {
        (self.flags & ENV_HAS_FRUTAL) != 0
    }
    #[inline(always)]
    pub fn en_remate(&self) -> bool {
        (self.flags & ENV_EN_REMATE_TGR) != 0
    }
}

#[derive(Clone, Debug)]
pub struct PrcZoneInfo {
    #[allow(dead_code)]
    pub comuna: String,
    pub zona: String,
    pub nom: String,
    pub uperm: String,
}

#[derive(Clone, Debug)]
pub struct RemateInfo {
    #[allow(dead_code)]
    pub prop_idx: u32,
    pub tasacion: u64,
    pub fecha: String,
    pub expediente: String,
    pub tribunal: String,
    pub url_pdf: String,
    pub deudor: String,
    pub ubicacion: String,
}

#[derive(Clone, Debug)]
pub struct OverlayPoly {
    pub ring_start: u32,
    pub ring_count: u32,
    pub name: String,
    pub com_code: u32,
    #[allow(dead_code)]
    pub kind: u32,
    pub bbox: [f32; 4],
}

pub struct EntornoStore {
    pub loaded: bool,
    pub props_aligned: bool,
    pub has_origin: bool,
    pub origin_mx: f64,
    pub origin_my: f64,
    pub props: Vec<EnvPropMeta>,
    pub frut_species: Vec<String>,
    pub conaf_usos: Vec<String>,
    pub prc_zones: Vec<PrcZoneInfo>,
    pub remates: Vec<RemateInfo>,
    frut_texts: Vec<(u32, String)>,
    pub urban_polys: Vec<OverlayPoly>,
    pub wetland_polys: Vec<OverlayPoly>,
    pub riesgo_polys: Vec<OverlayPoly>,
    rings: Vec<(u32, u32)>,
    verts: Vec<[f32; 2]>,
    pub remate_prop_idxs: Vec<u32>,
}

impl EntornoStore {
    pub fn empty() -> Self {
        Self {
            loaded: false,
            props_aligned: false,
            has_origin: false,
            origin_mx: 0.0,
            origin_my: 0.0,
            props: Vec::new(),
            frut_species: Vec::new(),
            conaf_usos: Vec::new(),
            prc_zones: Vec::new(),
            remates: Vec::new(),
            frut_texts: Vec::new(),
            urban_polys: Vec::new(),
            wetland_polys: Vec::new(),
            riesgo_polys: Vec::new(),
            rings: Vec::new(),
            verts: Vec::new(),
            remate_prop_idxs: Vec::new(),
        }
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let buf = fs::read(path)
            .map_err(|e| format!("No se pudo leer {}: {e}", path.display()))?;
        if buf.len() < HEADER_SIZE {
            return Err("Cabecera demasiado corta en entorno_v2.bin.".into());
        }
        if &buf[0..8] != MAGIC {
            return Err("Cabecera inválida en entorno_v2.bin (esperado ENV2BIN1).".into());
        }
        let version = rd_u32(&buf, 8);
        if version != 1 && version != 2 && version != 3 {
            return Err(format!("Versión no soportada en entorno_v2.bin: {version}"));
        }
        let (has_origin, origin_mx, origin_my) = if version >= 3 && buf.len() >= HEADER_SIZE_V3 {
            (true, rd_f64(&buf, 160), rd_f64(&buf, 168))
        } else {
            (false, 0.0, 0.0)
        };
        let remate_size = if version == 1 {
            REMATE_SIZE_V1
        } else {
            REMATE_SIZE_V2
        };

        let num_props = rd_u32(&buf, 12) as usize;
        let num_frut_sp = rd_u32(&buf, 16) as usize;
        let num_conaf_usos = rd_u32(&buf, 20) as usize;
        let num_prc_zones = rd_u32(&buf, 24) as usize;
        let num_remates = rd_u32(&buf, 28) as usize;
        let num_frut_texts = rd_u32(&buf, 32) as usize;
        let num_urban = rd_u32(&buf, 36) as usize;
        let num_wet = rd_u32(&buf, 40) as usize;
        let num_risk = rd_u32(&buf, 44) as usize;
        let num_rings = rd_u32(&buf, 48) as usize;
        let num_verts = rd_u32(&buf, 52) as usize;
        let strings_len = rd_u32(&buf, 56) as usize;

        let props_off = rd_u64(&buf, 64) as usize;
        let frut_sp_off = rd_u64(&buf, 72) as usize;
        let conaf_off = rd_u64(&buf, 80) as usize;
        let prc_off = rd_u64(&buf, 88) as usize;
        let remates_off = rd_u64(&buf, 96) as usize;
        let frut_txt_off = rd_u64(&buf, 104) as usize;
        let urban_off = rd_u64(&buf, 112) as usize;
        let wet_off = rd_u64(&buf, 120) as usize;
        let risk_off = rd_u64(&buf, 128) as usize;
        let rings_off = rd_u64(&buf, 136) as usize;
        let verts_off = rd_u64(&buf, 144) as usize;
        let strings_off = rd_u64(&buf, 152) as usize;

        if strings_off.saturating_add(strings_len) > buf.len() {
            return Err("Archivo entorno_v2.bin truncado.".into());
        }
        let arena = &buf[strings_off..strings_off + strings_len];

        let mut props = Vec::with_capacity(num_props);
        let mut remate_prop_idxs = Vec::new();
        for i in 0..num_props {
            let o = props_off + i * PROP_SIZE;
            let flags = rd_u16(&buf, o + 12);
            if (flags & ENV_EN_REMATE_TGR) != 0 {
                remate_prop_idxs.push(i as u32);
            }
            props.push(EnvPropMeta {
                dist_urbano_m: rd_f32(&buf, o),
                prc_zone_idx: rd_u32(&buf, o + 4),
                frut_mask: rd_u32(&buf, o + 8),
                flags,
                dist_humedal_m: rd_u16(&buf, o + 14),
                remate_idx: rd_u16(&buf, o + 16),
                conaf_uso_idx: rd_u8(&buf, o + 18),
            });
        }

        let mut frut_species = Vec::with_capacity(num_frut_sp);
        for i in 0..num_frut_sp {
            let o = frut_sp_off + i * STR_REF_SIZE;
            frut_species.push(read_str(arena, rd_u32(&buf, o), rd_u32(&buf, o + 4)));
        }

        let mut conaf_usos = Vec::with_capacity(num_conaf_usos);
        for i in 0..num_conaf_usos {
            let o = conaf_off + i * STR_REF_SIZE;
            conaf_usos.push(read_str(arena, rd_u32(&buf, o), rd_u32(&buf, o + 4)));
        }

        let mut prc_zones = Vec::with_capacity(num_prc_zones);
        for i in 0..num_prc_zones {
            let o = prc_off + i * ZONE_SIZE;
            prc_zones.push(PrcZoneInfo {
                comuna: read_str(arena, rd_u32(&buf, o), rd_u32(&buf, o + 4)),
                zona: read_str(arena, rd_u32(&buf, o + 8), rd_u32(&buf, o + 12)),
                nom: read_str(arena, rd_u32(&buf, o + 16), rd_u32(&buf, o + 20)),
                uperm: read_str(arena, rd_u32(&buf, o + 24), rd_u32(&buf, o + 28)),
            });
        }

        let mut remates = Vec::with_capacity(num_remates);
        for i in 0..num_remates {
            let o = remates_off + i * remate_size;
            let (deudor, ubicacion) = if version >= 2 {
                (
                    read_str(arena, rd_u32(&buf, o + 44), rd_u32(&buf, o + 48)),
                    read_str(arena, rd_u32(&buf, o + 52), rd_u32(&buf, o + 56)),
                )
            } else {
                (String::new(), String::new())
            };
            remates.push(RemateInfo {
                prop_idx: rd_u32(&buf, o),
                tasacion: rd_u64(&buf, o + 4),
                fecha: read_str(arena, rd_u32(&buf, o + 12), rd_u32(&buf, o + 16)),
                expediente: read_str(arena, rd_u32(&buf, o + 20), rd_u32(&buf, o + 24)),
                tribunal: read_str(arena, rd_u32(&buf, o + 28), rd_u32(&buf, o + 32)),
                url_pdf: read_str(arena, rd_u32(&buf, o + 36), rd_u32(&buf, o + 40)),
                deudor,
                ubicacion,
            });
        }

        let mut frut_texts = Vec::with_capacity(num_frut_texts);
        for i in 0..num_frut_texts {
            let o = frut_txt_off + i * FRUT_TXT_SIZE;
            frut_texts.push((
                rd_u32(&buf, o),
                read_str(arena, rd_u32(&buf, o + 4), rd_u32(&buf, o + 8)),
            ));
        }

        let mut rings = Vec::with_capacity(num_rings);
        for i in 0..num_rings {
            let o = rings_off + i * RING_SIZE;
            rings.push((rd_u32(&buf, o), rd_u32(&buf, o + 4)));
        }

        let mut verts = Vec::with_capacity(num_verts);
        for i in 0..num_verts {
            let o = verts_off + i * VERT_SIZE;
            verts.push([rd_f32(&buf, o), rd_f32(&buf, o + 4)]);
        }

        let read_polys = |start_off: usize, count: usize| -> Vec<OverlayPoly> {
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                let o = start_off + i * POLY_SIZE;
                let ring_start = rd_u32(&buf, o);
                let ring_count = rd_u32(&buf, o + 4);
                let name = read_str(arena, rd_u32(&buf, o + 8), rd_u32(&buf, o + 12));
                let com_code = rd_u32(&buf, o + 16);
                let kind = rd_u32(&buf, o + 20);
                let mut bx0 = f32::INFINITY;
                let mut by0 = f32::INFINITY;
                let mut bx1 = f32::NEG_INFINITY;
                let mut by1 = f32::NEG_INFINITY;
                for ri in ring_start as usize..(ring_start + ring_count) as usize {
                    if let Some(&(vs, vc)) = rings.get(ri) {
                        for v in &verts[vs as usize..(vs + vc) as usize] {
                            bx0 = bx0.min(v[0]);
                            by0 = by0.min(v[1]);
                            bx1 = bx1.max(v[0]);
                            by1 = by1.max(v[1]);
                        }
                    }
                }
                out.push(OverlayPoly {
                    ring_start,
                    ring_count,
                    name,
                    com_code,
                    kind,
                    bbox: [bx0, by0, bx1, by1],
                });
            }
            out
        };

        let urban_polys = read_polys(urban_off, num_urban);
        let wetland_polys = read_polys(wet_off, num_wet);
        let riesgo_polys = read_polys(risk_off, num_risk);

        Ok(Self {
            loaded: true,
            props_aligned: true,
            has_origin,
            origin_mx,
            origin_my,
            props,
            frut_species,
            conaf_usos,
            prc_zones,
            remates,
            frut_texts,
            urban_polys,
            wetland_polys,
            riesgo_polys,
            rings,
            verts,
            remate_prop_idxs,
        })
    }

    /// Alinea overlays al origen Web Mercator actual de `roles.bin` y desactiva metadatos por índice
    /// si `roles.bin` cambió de tamaño (evitando descalces cuando se agrega o quita una comuna).
    pub fn align_with_dataset(&mut self, target_origin_mx: f64, target_origin_my: f64, expected_props: usize) {
        if !self.loaded {
            return;
        }
        self.props_aligned = self.props.len() == expected_props;
        if !self.props_aligned {
            self.remate_prop_idxs.clear();
        }
        if self.has_origin {
            let dx = (self.origin_mx - target_origin_mx) as f32;
            let dy = (self.origin_my - target_origin_my) as f32;
            if dx.abs() > 0.01 || dy.abs() > 0.01 {
                for v in &mut self.verts {
                    v[0] += dx;
                    v[1] += dy;
                }
                for poly in self
                    .urban_polys
                    .iter_mut()
                    .chain(self.wetland_polys.iter_mut())
                    .chain(self.riesgo_polys.iter_mut())
                {
                    poly.bbox[0] += dx;
                    poly.bbox[1] += dy;
                    poly.bbox[2] += dx;
                    poly.bbox[3] += dy;
                }
                self.origin_mx = target_origin_mx;
                self.origin_my = target_origin_my;
            }
        }
    }

    #[inline(always)]
    pub fn prop(&self, idx: u32) -> Option<&EnvPropMeta> {
        if !self.props_aligned {
            return None;
        }
        self.props.get(idx as usize)
    }

    pub fn frut_text(&self, prop_idx: u32) -> Option<&str> {
        if !self.props_aligned {
            return None;
        }
        let pos = self
            .frut_texts
            .binary_search_by_key(&prop_idx, |&(id, _)| id)
            .ok()?;
        Some(self.frut_texts[pos].1.as_str())
    }

    pub fn prc_zone(&self, zone_idx: u32) -> Option<&PrcZoneInfo> {
        if zone_idx == u32::MAX {
            return None;
        }
        self.prc_zones.get(zone_idx as usize)
    }

    pub fn remate(&self, remate_idx: u16) -> Option<&RemateInfo> {
        if remate_idx == u16::MAX {
            return None;
        }
        self.remates.get(remate_idx as usize)
    }

    #[inline(always)]
    pub fn remate_for_prop(&self, prop_idx: u32) -> Option<&RemateInfo> {
        if !self.props_aligned {
            return None;
        }
        let m = self.props.get(prop_idx as usize)?;
        self.remate(m.remate_idx)
    }

    pub fn conaf_uso_name(&self, idx: u8) -> Option<&str> {
        if idx == 255 {
            return None;
        }
        self.conaf_usos.get(idx as usize).map(|s| s.as_str())
    }

    #[allow(dead_code)]
    pub fn approx_memory_mb(&self) -> f64 {
        let bytes = self.props.len() * std::mem::size_of::<EnvPropMeta>()
            + self.rings.len() * 8
            + self.verts.len() * 8;
        bytes as f64 / (1024.0 * 1024.0)
    }

    /// Dibuja polígonos overlay (Radio Urbano, Humedales o Riesgo PRC) respetando las comunas activas.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_overlay(
        &self,
        polys: &[OverlayPoly],
        stroke_col: Color32,
        stroke_half_w: f32,
        label_col: Color32,
        show_names: bool,
        clip_rect: Rect,
        v_bounds: (f32, f32, f32, f32),
        cam_x: f32,
        cam_y: f32,
        ppm: f32,
        scr_cx: f32,
        scr_cy: f32,
        active_comuna_codes: &[u32],
        painter: &egui::Painter,
    ) {
        if polys.is_empty() {
            return;
        }
        let mut batch = MeshBatch::with_capacity(4096, 8192);
        let mut spts: Vec<Pos2> = Vec::with_capacity(128);
        let mut labels: Vec<(Pos2, &str)> = Vec::new();

        for poly in polys {
            if poly.com_code != 0
                && !active_comuna_codes.is_empty()
                && !active_comuna_codes.contains(&poly.com_code)
            {
                continue;
            }
            let b = poly.bbox;
            if b[2] < v_bounds.0 || b[0] > v_bounds.2 || b[3] < v_bounds.1 || b[1] > v_bounds.3 {
                continue;
            }
            for ri in poly.ring_start as usize..(poly.ring_start + poly.ring_count) as usize {
                let Some(&(vs, vc)) = self.rings.get(ri) else {
                    continue;
                };
                if vc < 3 {
                    continue;
                }
                spts.clear();
                for v in &self.verts[vs as usize..(vs + vc) as usize] {
                    spts.push(Pos2::new(
                        scr_cx + (v[0] - cam_x) * ppm,
                        scr_cy - (v[1] - cam_y) * ppm,
                    ));
                }
                batch.add_clipped_ring(&spts, clip_rect, stroke_half_w, stroke_col);
            }
            if show_names && !poly.name.is_empty() && labels.len() < 40 {
                let bw = (b[2] - b[0]) * ppm;
                if bw >= 55.0 {
                    let c = Pos2::new(
                        scr_cx + (0.5 * (b[0] + b[2]) - cam_x) * ppm,
                        scr_cy - (0.5 * (b[1] + b[3]) - cam_y) * ppm,
                    );
                    if clip_rect.contains(c) {
                        labels.push((c, poly.name.as_str()));
                    }
                }
            }
        }
        batch.flush(painter);

        if show_names {
            let font = egui::FontId::proportional(11.5);
            for (pos, name) in labels {
                let g = painter.layout_no_wrap(name.to_owned(), font.clone(), label_col);
                let sz = g.size();
                let tl = Pos2::new(pos.x - 0.5 * sz.x, pos.y - 0.5 * sz.y);
                let bg = Rect::from_min_size(tl, sz).expand2(egui::vec2(4.0, 2.0));
                painter.rect_filled(bg, 3.0, Color32::from_rgba_unmultiplied(15, 23, 42, 185));
                painter.galley(tl, g, label_col);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum UrbanMode {
    All,
    Inside,
    Outside,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum TriMode {
    All,
    OnlyYes,
    OnlyNo,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum HumedalMode {
    All,
    Inside,
    InOrNear200,
    ExcludeInAndNear,
}

pub struct EntornoFilterState {
    pub urban_mode: UrbanMode,
    pub dist_urb_max_str: String,
    pub dist_urb_max_m: f32,
    pub prc_riesgo: TriMode,
    pub only_remate: bool,
    pub humedal_mode: HumedalMode,
    pub frutal_mode: TriMode,
    pub frut_mask: u32,
    pub conaf_flags_mask: u16, // 0 = sin filtro; bits: BOSQUE_NATIVO | PLANTACION | USO_AGRICOLA
}

impl Default for EntornoFilterState {
    fn default() -> Self {
        Self {
            urban_mode: UrbanMode::All,
            dist_urb_max_str: String::new(),
            dist_urb_max_m: f32::INFINITY,
            prc_riesgo: TriMode::All,
            only_remate: false,
            humedal_mode: HumedalMode::All,
            frutal_mode: TriMode::All,
            frut_mask: u32::MAX,
            conaf_flags_mask: 0,
        }
    }
}

impl EntornoFilterState {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn sync_parsed(&mut self) {
        let s = self.dist_urb_max_str.trim().replace(' ', "").replace(',', ".");
        self.dist_urb_max_m = if s.is_empty() {
            f32::INFINITY
        } else {
            s.parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(f32::INFINITY)
        };
    }

    #[inline(always)]
    pub fn has_urban_filter(&self) -> bool {
        self.urban_mode != UrbanMode::All
            || self.dist_urb_max_m.is_finite()
            || self.prc_riesgo != TriMode::All
    }

    #[inline(always)]
    pub fn has_humedal_filter(&self) -> bool {
        self.humedal_mode != HumedalMode::All
    }

    #[inline(always)]
    pub fn has_cultivo_filter(&self) -> bool {
        self.frutal_mode != TriMode::All
            || self.frut_mask != u32::MAX
            || self.conaf_flags_mask != 0
    }

    #[inline(always)]
    pub fn is_active(&self) -> bool {
        self.has_urban_filter()
            || self.only_remate
            || self.has_humedal_filter()
            || self.has_cultivo_filter()
    }

    pub fn active_group_count(&self) -> usize {
        let mut n = 0usize;
        if self.has_urban_filter() {
            n += 1;
        }
        if self.only_remate {
            n += 1;
        }
        if self.has_humedal_filter() {
            n += 1;
        }
        if self.has_cultivo_filter() {
            n += 1;
        }
        n
    }

    pub fn hash_into(&self, h: &mut impl Hasher) {
        self.urban_mode.hash(h);
        self.dist_urb_max_m.to_bits().hash(h);
        self.prc_riesgo.hash(h);
        self.only_remate.hash(h);
        self.humedal_mode.hash(h);
        self.frutal_mode.hash(h);
        self.frut_mask.hash(h);
        self.conaf_flags_mask.hash(h);
    }

    #[inline(always)]
    pub fn matches(&self, m: &EnvPropMeta) -> bool {
        match self.urban_mode {
            UrbanMode::All => {}
            UrbanMode::Inside => {
                if !m.in_urbano() {
                    return false;
                }
            }
            UrbanMode::Outside => {
                if m.in_urbano() {
                    return false;
                }
            }
        }
        if self.dist_urb_max_m.is_finite() {
            if m.dist_urbano_m < 0.0 || m.dist_urbano_m > self.dist_urb_max_m {
                return false;
            }
        }
        match self.prc_riesgo {
            TriMode::All => {}
            TriMode::OnlyYes => {
                if !m.in_prc_riesgo() {
                    return false;
                }
            }
            TriMode::OnlyNo => {
                if m.in_prc_riesgo() {
                    return false;
                }
            }
        }
        if self.only_remate && !m.en_remate() {
            return false;
        }
        match self.humedal_mode {
            HumedalMode::All => {}
            HumedalMode::Inside => {
                if !m.in_humedal() {
                    return false;
                }
            }
            HumedalMode::InOrNear200 => {
                if !m.in_humedal() && !m.near_humedal_200() {
                    return false;
                }
            }
            HumedalMode::ExcludeInAndNear => {
                if m.in_humedal() || m.near_humedal_200() {
                    return false;
                }
            }
        }
        match self.frutal_mode {
            TriMode::All => {}
            TriMode::OnlyYes => {
                if !m.has_frutal() {
                    return false;
                }
            }
            TriMode::OnlyNo => {
                if m.has_frutal() {
                    return false;
                }
            }
        }
        if self.frut_mask != u32::MAX && (m.frut_mask & self.frut_mask) == 0 {
            return false;
        }
        if self.conaf_flags_mask != 0 && (m.flags & self.conaf_flags_mask) == 0 {
            return false;
        }
        true
    }
}

pub fn draw_entorno_filters_ui(
    ui: &mut egui::Ui,
    state: &mut EntornoFilterState,
    store: &EntornoStore,
    in_popout: bool,
) -> bool {
    if !store.loaded {
        return false;
    }
    let mut changed = false;
    let id_sfx = if in_popout { "_pop" } else { "_side" };

    ui.add_space(4.0);
    ui.label(
        RichText::new("Entorno V2 (MINVU, CIREN, CONAF, TGR)")
            .small()
            .strong()
            .color(Color32::from_rgb(45, 212, 191)),
    );

    // 1. Radio Urbano y PRC
    let urb_lbl = if state.has_urban_filter() {
        "Radio Urbano y PRC ●"
    } else {
        "Radio Urbano y PRC"
    };
    egui::CollapsingHeader::new(RichText::new(urb_lbl).small().strong())
        .id_salt(format!("env_flt_urb{id_sfx}"))
        .default_open(false)
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (lbl, v) in [
                    ("Todos", UrbanMode::All),
                    ("Dentro urbano", UrbanMode::Inside),
                    ("Fuera (rural)", UrbanMode::Outside),
                ] {
                    if ui.selectable_label(state.urban_mode == v, lbl).clicked() {
                        state.urban_mode = v;
                        changed = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("Dist. máx borde (m):");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut state.dist_urb_max_str)
                            .id(egui::Id::new(format!("env_dist_urb{id_sfx}")))
                            .hint_text("Ej: 1000")
                            .desired_width(68.0),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(!state.dist_urb_max_m.is_finite(), "Todas")
                    .clicked()
                {
                    state.dist_urb_max_str.clear();
                    changed = true;
                }
                for (lbl, v) in [("≤500 m", "500"), ("≤1 km", "1000"), ("≤2 km", "2000"), ("≤5 km", "5000")] {
                    let vm = v.parse::<f32>().unwrap();
                    if ui
                        .selectable_label((state.dist_urb_max_m - vm).abs() < 0.5, lbl)
                        .clicked()
                    {
                        state.dist_urb_max_str = v.into();
                        changed = true;
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Riesgo PRC:").small());
                for (lbl, v) in [
                    ("Todos", TriMode::All),
                    ("En riesgo", TriMode::OnlyYes),
                    ("Sin riesgo", TriMode::OnlyNo),
                ] {
                    if ui.selectable_label(state.prc_riesgo == v, lbl).clicked() {
                        state.prc_riesgo = v;
                        changed = true;
                    }
                }
            });
        });

    // 2. Remates TGR
    if ui
        .checkbox(
            &mut state.only_remate,
            format!("Solo en Remate TGR ({})", store.remates.len()),
        )
        .on_hover_text("Filtra predios cruzados desde data/entorno/remates_tgr.csv o .json")
        .changed()
    {
        changed = true;
    }

    // 3. Humedales
    let hum_lbl = if state.has_humedal_filter() {
        "Humedales (CONAF / MMA) ●"
    } else {
        "Humedales (CONAF / MMA)"
    };
    egui::CollapsingHeader::new(RichText::new(hum_lbl).small().strong())
        .id_salt(format!("env_flt_hum{id_sfx}"))
        .default_open(false)
        .show(ui, |ui| {
            for (lbl, v) in [
                ("Todos", HumedalMode::All),
                ("En humedal", HumedalMode::Inside),
                ("En o ≤200 m de humedal", HumedalMode::InOrNear200),
                ("Excluir humedal (≤200 m)", HumedalMode::ExcludeInAndNear),
            ] {
                if ui.selectable_label(state.humedal_mode == v, lbl).clicked() {
                    state.humedal_mode = v;
                    changed = true;
                }
            }
        });

    // 4. Cultivos CIREN 2024 y Uso CONAF 2021
    let cult_lbl = if state.has_cultivo_filter() {
        "Cultivos Frutícolas y Uso CONAF ●"
    } else {
        "Cultivos Frutícolas y Uso CONAF"
    };
    egui::CollapsingHeader::new(RichText::new(cult_lbl).small().strong())
        .id_salt(format!("env_flt_cult{id_sfx}"))
        .default_open(false)
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (lbl, v) in [
                    ("Todos", TriMode::All),
                    ("Con frutales", TriMode::OnlyYes),
                    ("Sin frutales", TriMode::OnlyNo),
                ] {
                    if ui.selectable_label(state.frutal_mode == v, lbl).clicked() {
                        state.frutal_mode = v;
                        changed = true;
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                for (lbl, bit) in [
                    ("Bosque Nativo", ENV_HAS_BOSQUE_NATIVO),
                    ("Plantación", ENV_HAS_PLANTACION),
                    ("Uso Agrícola", ENV_HAS_USO_AGRICOLA),
                ] {
                    let mut on = (state.conaf_flags_mask & bit) != 0;
                    if ui.checkbox(&mut on, lbl).changed() {
                        if on {
                            state.conaf_flags_mask |= bit;
                        } else {
                            state.conaf_flags_mask &= !bit;
                        }
                        changed = true;
                    }
                }
            });
            if !store.frut_species.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Especie frutícola:").small().strong());
                    if ui.small_button("Todas").clicked() {
                        state.frut_mask = u32::MAX;
                        changed = true;
                    }
                    if ui.small_button("Ninguna").clicked() {
                        state.frut_mask = 0;
                        changed = true;
                    }
                });
                let all_bits = if store.frut_species.len() >= 31 {
                    0xFFFF_FFFFu32
                } else {
                    ((1u32 << store.frut_species.len()) - 1) | (1u32 << 31)
                };
                for (i, sp) in store.frut_species.iter().enumerate() {
                    let bit = 1u32 << i;
                    let mut on = (state.frut_mask & bit) != 0;
                    if ui.checkbox(&mut on, sp).changed() {
                        if state.frut_mask == u32::MAX {
                            state.frut_mask = all_bits;
                        }
                        if on {
                            state.frut_mask |= bit;
                        } else {
                            state.frut_mask &= !bit;
                        }
                        changed = true;
                    }
                }
            }
        });

    if changed {
        state.sync_parsed();
    }
    changed
}

pub fn format_remate_short(r: &RemateInfo) -> String {
    let tas = if r.tasacion > 0 {
        formatear_clp(r.tasacion)
    } else {
        "Sin dato".into()
    };
    if !r.fecha.is_empty() {
        format!("Remate {} · Tasación {tas}", r.fecha)
    } else {
        format!("En Remate TGR · Tasación {tas}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entorno_filter_matcher_works() {
        let m = EnvPropMeta {
            dist_urbano_m: 850.0,
            prc_zone_idx: 0,
            frut_mask: 1 << 2,
            flags: ENV_HAS_FRUTAL | ENV_HAS_BOSQUE_NATIVO | ENV_NEAR_HUMEDAL_200 | ENV_EN_REMATE_TGR,
            dist_humedal_m: 120,
            remate_idx: 0,
            conaf_uso_idx: 0,
        };
        let mut f = EntornoFilterState::default();
        assert!(!f.is_active());
        f.urban_mode = UrbanMode::Outside;
        f.dist_urb_max_m = 1000.0;
        assert!(f.matches(&m));
        f.dist_urb_max_m = 500.0;
        assert!(!f.matches(&m));
        f.dist_urb_max_m = f32::INFINITY;

        f.humedal_mode = HumedalMode::ExcludeInAndNear;
        assert!(!f.matches(&m));
        f.humedal_mode = HumedalMode::InOrNear200;
        assert!(f.matches(&m));

        f.only_remate = true;
        f.frut_mask = 1 << 2;
        f.conaf_flags_mask = ENV_HAS_BOSQUE_NATIVO;
        assert!(f.matches(&m));
        f.frut_mask = 1 << 1;
        assert!(!f.matches(&m));
    }

    #[test]
    fn real_entorno_v2_bin_loads_if_present() {
        let p = std::path::PathBuf::from("data/entorno_v2.bin");
        if !p.exists() {
            return;
        }
        let s = EntornoStore::load(&p).expect("load real entorno_v2.bin");
        assert!(s.loaded);
        assert!(!s.urban_polys.is_empty());
        assert!(!s.wetland_polys.is_empty());
        assert!(!s.frut_species.is_empty());
    }
}
