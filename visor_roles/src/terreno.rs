//! Módulo nativo 100% Rust de **Terreno (Copernicus GLO-30 COG)** e **Hidrografía oficial (DGA/MOP)**.
//!
//! Diseño orientado a velocidad extrema y uso real en agro/inmobiliario:
//! - **Sin Python, sin GDAL, sin miles de PNGs sueltos en OneDrive.**
//! - Decoder Classic TIFF/COG `Float32` + `DEFLATE` (`flate2`) + `Predictor=3` con descargas
//!   **HTTP Range** de solo los subtiles `1024×1024` que intersectan cada comuna.
//! - Gradiente de **Horn 3×3** con métricas geodésicas locales `dx = R·cos(lat)·dλ`, `dy = R·dφ`
//!   (exacto desde Arica hasta Magallanes, sin hardcodear UTM 19S).
//! - **Sombreado multidireccional** (4 acimuts ponderados) sin sombras negras muertas.
//! - **Scanline polygon rasterization** + **quickselect O(K)** para estadísticas por predio (`12 B/predio`).
//! - Sharding binario por comuna:
//!   - `data/comunas/<KEY>/terreno.tbin` (`TERR01`): stats SoA + raster comprimido `2 B/celda`
//!     (1 textura GPU `ColorImage` por comuna/overlay → `O(1)` draw call, cero LRU thrashing).
//!   - `data/comunas/<KEY>/hidro.hbin` (`HIDR01`): distancia al río DGA más cercano (`2 B/predio`,
//!     calculada con grilla espacial de segmentos) + polilíneas simplificadas Douglas-Peucker.
//!
//! Atribución obligatoria:
//! *Contains modified Copernicus DEM GLO-30 © DLR e.V. 2010-2014 and © Airbus Defence and Space
//! GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved.*

use crate::data::{ActiveComunaEntry, Dataset};
use crate::etl_sii::EtlProgress;
use crate::geo::{lonlat_to_mercator, mercator_to_lonlat, MERCATOR_R};
use eframe::egui::{self, Color32, ColorImage, Context, Pos2, Rect, RichText, TextureHandle, TextureOptions};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

pub const TERRENO_MAGIC: &[u8; 8] = b"TERR01\0\0";
pub const HIDRO_MAGIC: &[u8; 8] = b"HIDR01\0\0";
pub const NO_DIST_RIO: u16 = u16::MAX;
pub const COPERNICUS_ATTRIBUTION: &str =
    "Contains modified Copernicus DEM GLO-30 © DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved.";

const COPERNICUS_BASE: &str = "https://copernicus-dem-30m.s3.amazonaws.com";
const MOP_HIDRO_L16: &str =
    "https://rest-sit.mop.gob.cl/arcgis/rest/services/MAPA_BASE/RED_HIDROGRAFICA/MapServer/16/query";

pub const ORIENT_LABELS: [&str; 9] = ["Plano", "N", "NE", "E", "SE", "S", "SO", "O", "NO"];

/// Registro compacto por predio (12 bytes, alineado a caché CPU).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerrenoPropStats {
    pub alt_min_m: i16,
    pub alt_med_m: i16,
    pub alt_max_m: i16,
    /// Pendiente media en décimas de grado (`152` = `15.2°`).
    pub pend_media_x10: u16,
    /// Porcentaje del predio con pendiente `< 15°` (`0..=100`).
    pub pct_menor_15: u8,
    /// `0` = Plano (`< 2°`), `1..=8` = `N, NE, E, SE, S, SO, O, NO`, `255` = sin datos.
    pub orient: u8,
    /// Cantidad de celdas/muestras evaluadas (`0` = sin cobertura DEM).
    pub muestras: u16,
}

impl TerrenoPropStats {
    pub const EMPTY: Self = Self {
        alt_min_m: 0,
        alt_med_m: 0,
        alt_max_m: 0,
        pend_media_x10: 0,
        pct_menor_15: 0,
        orient: 255,
        muestras: 0,
    };

    #[inline]
    pub fn has_data(&self) -> bool {
        self.muestras > 0 && self.orient != 255
    }

    #[inline]
    pub fn pend_deg(&self) -> f32 {
        self.pend_media_x10 as f32 * 0.1
    }

    #[inline]
    pub fn orient_label(&self) -> &'static str {
        match self.orient as usize {
            0..=8 => ORIENT_LABELS[self.orient as usize],
            _ => "S/I",
        }
    }
}

/// Raster cuantizado de una comuna (`2 B/celda`: `pend_u8` + `hill_u8`).
#[derive(Clone)]
pub struct TerrenoRaster {
    pub width: u32,
    pub height: u32,
    /// BBox en Web Mercator absoluto (`min_mx, min_my, max_mx, max_my`).
    pub merc_bounds: [f64; 4],
    /// `width * height` bytes: `0` = sin datos/nodata, `1..=255` = `pend_deg` mapeado a `[0..=60°]`.
    pub pend_u8: Vec<u8>,
    /// `width * height` bytes: `0` = sin datos, `1..=255` = sombreado multidireccional.
    pub hill_u8: Vec<u8>,
    pub slope_tex: Option<TextureHandle>,
    pub relief_tex: Option<TextureHandle>,
}

/// Polilínea de río oficial DGA en coordenadas Web Mercator relativas al origen del dataset.
#[derive(Clone)]
pub struct RioPolyline {
    pub pts_rel: Vec<[f32; 2]>,
    pub bbox_rel: [f32; 4],
}

/// Estado completo en RAM alineado 1:1 con `dataset.props`.
#[derive(Default)]
pub struct TerrenoStore {
    pub loaded_terreno: bool,
    pub loaded_hidro: bool,
    /// Paralelo a `dataset.props` cuando `loaded_terreno == true`.
    pub props: Vec<TerrenoPropStats>,
    /// Paralelo a `dataset.props` cuando `loaded_hidro == true` (`NO_DIST_RIO` si sin dato).
    pub dist_rio_m: Vec<u16>,
    /// Rasters por comuna para overlays `O(1)` en GPU (sin competir con `TileManager`).
    pub rasters: Vec<TerrenoRaster>,
    /// Polilíneas simplificadas de la red hidrográfica oficial DGA/MOP.
    pub rios: Vec<RioPolyline>,
    pub rio_count: usize,
    #[allow(dead_code)]
    pub stats_valid_count: usize,
    #[allow(dead_code)]
    pub hidro_valid_count: usize,
}

/// Filtros instantáneos de terreno e hidrografía (evaluados zero-alloc en paralelo).
#[derive(Clone, Debug)]
pub struct TerrenoFilterState {
    pub pend_max_str: String,
    pub pend_max_x10: u16,
    pub pct_plano_min: u8,
    pub alt_min_str: String,
    pub alt_max_str: String,
    pub alt_min_m: i32,
    pub alt_max_m: i32,
    /// Bitmask de orientaciones (`0` o `0x1FF` = todas). Bit `i` = `ORIENT_LABELS[i]`.
    pub orient_mask: u16,
    pub dist_rio_max_str: String,
    pub dist_rio_max_m: u16,
}

impl Default for TerrenoFilterState {
    fn default() -> Self {
        Self {
            pend_max_str: String::new(),
            pend_max_x10: u16::MAX,
            pct_plano_min: 0,
            alt_min_str: String::new(),
            alt_max_str: String::new(),
            alt_min_m: i32::MIN,
            alt_max_m: i32::MAX,
            orient_mask: 0x1FF,
            dist_rio_max_str: String::new(),
            dist_rio_max_m: u16::MAX,
        }
    }
}

impl TerrenoFilterState {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn sync_parsed(&mut self) {
        self.pend_max_x10 = self
            .pend_max_str
            .trim()
            .replace(',', ".")
            .parse::<f32>()
            .ok()
            .filter(|v| *v >= 0.0 && v.is_finite())
            .map(|v| (v * 10.0).round().clamp(0.0, 900.0) as u16)
            .unwrap_or(u16::MAX);
        self.alt_min_m = self
            .alt_min_str
            .trim()
            .replace('.', "")
            .parse::<i32>()
            .ok()
            .unwrap_or(i32::MIN);
        self.alt_max_m = self
            .alt_max_str
            .trim()
            .replace('.', "")
            .parse::<i32>()
            .ok()
            .unwrap_or(i32::MAX);
        self.dist_rio_max_m = self
            .dist_rio_max_str
            .trim()
            .replace('.', "")
            .parse::<u32>()
            .ok()
            .map(|v| v.min(65_000) as u16)
            .unwrap_or(u16::MAX);
    }

    #[inline]
    pub fn is_terreno_active(&self) -> bool {
        self.pend_max_x10 < u16::MAX
            || self.pct_plano_min > 0
            || self.alt_min_m > i32::MIN
            || self.alt_max_m < i32::MAX
            || (self.orient_mask & 0x1FF) != 0x1FF
    }

    #[inline]
    pub fn is_hidro_active(&self) -> bool {
        self.dist_rio_max_m < u16::MAX
    }

    pub fn active_group_count(&self) -> usize {
        let mut n = 0;
        if self.pend_max_x10 < u16::MAX {
            n += 1;
        }
        if self.pct_plano_min > 0 {
            n += 1;
        }
        if self.alt_min_m > i32::MIN || self.alt_max_m < i32::MAX {
            n += 1;
        }
        if (self.orient_mask & 0x1FF) != 0x1FF {
            n += 1;
        }
        if self.dist_rio_max_m < u16::MAX {
            n += 1;
        }
        n
    }

    pub fn hash_into(&self, h: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        self.pend_max_x10.hash(h);
        self.pct_plano_min.hash(h);
        self.alt_min_m.hash(h);
        self.alt_max_m.hash(h);
        self.orient_mask.hash(h);
        self.dist_rio_max_m.hash(h);
    }

    #[inline(always)]
    pub fn matches_terreno(&self, st: TerrenoPropStats) -> bool {
        if !st.has_data() {
            return false;
        }
        if st.pend_media_x10 > self.pend_max_x10 {
            return false;
        }
        if st.pct_menor_15 < self.pct_plano_min {
            return false;
        }
        let alt = st.alt_med_m as i32;
        if alt < self.alt_min_m || alt > self.alt_max_m {
            return false;
        }
        if st.orient <= 8 && (self.orient_mask & (1u16 << st.orient)) == 0 {
            return false;
        }
        true
    }

    #[inline(always)]
    pub fn matches_hidro(&self, dist_m: u16) -> bool {
        dist_m != NO_DIST_RIO && dist_m <= self.dist_rio_max_m
    }
}

impl TerrenoStore {
    pub fn empty() -> Self {
        Self::default()
    }

    #[inline]
    pub fn prop(&self, idx: u32) -> Option<TerrenoPropStats> {
        if !self.loaded_terreno {
            return None;
        }
        let st = *self.props.get(idx as usize)?;
        if st.has_data() {
            Some(st)
        } else {
            None
        }
    }

    #[inline]
    pub fn dist_rio(&self, idx: u32) -> Option<u16> {
        if !self.loaded_hidro {
            return None;
        }
        let d = *self.dist_rio_m.get(idx as usize)?;
        if d == NO_DIST_RIO {
            None
        } else {
            Some(d)
        }
    }

    /// Carga instantánea de todos los shards `terreno.tbin` y `hidro.hbin` alineados al `Dataset` activo.
    pub fn load_sharded(comunas_dir: &Path, active: &[ActiveComunaEntry], dataset: &Dataset) -> Self {
        let n_props = dataset.props.len();
        if n_props == 0 || active.is_empty() {
            return Self::empty();
        }

        // Mapear `comuna_code -> (rango de índices en dataset.props)` en un solo barrido O(N)
        let mut com_ranges: HashMap<u32, (usize, usize)> = HashMap::with_capacity(active.len());
        let mut ci = 0usize;
        while ci < n_props {
            let code = dataset.comunas[dataset.props[ci].comuna_idx as usize].code;
            let start = ci;
            while ci < n_props && dataset.comunas[dataset.props[ci].comuna_idx as usize].code == code {
                ci += 1;
            }
            com_ranges.entry(code).or_insert((start, ci));
        }

        let mut store = Self {
            props: vec![TerrenoPropStats::EMPTY; n_props],
            dist_rio_m: vec![NO_DIST_RIO; n_props],
            ..Default::default()
        };

        for entry in active {
            let Some(&(start, end)) = com_ranges.get(&entry.code) else {
                continue;
            };
            let local_n = end - start;
            let cdir = comunas_dir.join(&entry.key);

            let tpath = cdir.join("terreno.tbin");
            if tpath.exists() {
                if let Ok((st_vec, raster_opt)) = read_terreno_bin(&tpath, local_n) {
                    let mut valid = 0usize;
                    for (k, st) in st_vec.into_iter().enumerate() {
                        if st.has_data() {
                            valid += 1;
                        }
                        store.props[start + k] = st;
                    }
                    store.stats_valid_count += valid;
                    store.loaded_terreno = true;
                    if let Some(r) = raster_opt {
                        store.rasters.push(r);
                    }
                }
            }

            let hpath = cdir.join("hidro.hbin");
            if hpath.exists() {
                if let Ok((dists, lines_abs)) = read_hidro_bin(&hpath, local_n) {
                    let mut valid = 0usize;
                    for (k, d) in dists.into_iter().enumerate() {
                        if d != NO_DIST_RIO {
                            valid += 1;
                        }
                        store.dist_rio_m[start + k] = d;
                    }
                    store.hidro_valid_count += valid;
                    store.loaded_hidro = true;
                    for line in lines_abs {
                        if line.len() < 2 {
                            continue;
                        }
                        let mut pts_rel = Vec::with_capacity(line.len());
                        let (mut mn_x, mut mn_y, mut mx_x, mut mx_y) =
                            (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
                        for [amx, amy] in line {
                            let rx = (amx - dataset.origin_mx) as f32;
                            let ry = (amy - dataset.origin_my) as f32;
                            mn_x = mn_x.min(rx);
                            mn_y = mn_y.min(ry);
                            mx_x = mx_x.max(rx);
                            mx_y = mx_y.max(ry);
                            pts_rel.push([rx, ry]);
                        }
                        store.rio_count += 1;
                        store.rios.push(RioPolyline {
                            pts_rel,
                            bbox_rel: [mn_x, mn_y, mx_x, mx_y],
                        });
                    }
                }
            }
        }

        if !store.loaded_terreno {
            store.props.clear();
        }
        if !store.loaded_hidro {
            store.dist_rio_m.clear();
        }
        store
    }

    /// Libera texturas GPU si se va a recargar.
    #[allow(dead_code)]
    pub fn drop_textures(&mut self) {
        for r in &mut self.rasters {
            r.slope_tex = None;
            r.relief_tex = None;
        }
    }

    /// Dibuja en `O(1)` por comuna los overlays de **Relieve (Hillshade)** y/o **Pendiente**.
    pub fn draw_overlays(
        &mut self,
        ctx: &Context,
        painter: &egui::Painter,
        rect: Rect,
        origin_mx: f64,
        origin_my: f64,
        world_to_screen: impl Fn(f64, f64) -> Pos2,
        show_relief: bool,
        show_slope: bool,
        alpha: f32,
    ) {
        if !show_relief && !show_slope {
            return;
        }
        let a_u8 = (alpha.clamp(0.05, 1.0) * 255.0) as u8;
        let tint = Color32::from_white_alpha(a_u8);
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));

        for (ri, r) in self.rasters.iter_mut().enumerate() {
            let [mx0, my0, mx1, my1] = r.merc_bounds;
            let p_tl = world_to_screen(mx0 - origin_mx, my1 - origin_my);
            let p_br = world_to_screen(mx1 - origin_mx, my0 - origin_my);
            let dst = Rect::from_min_max(p_tl, p_br);
            if !dst.intersects(rect) {
                continue;
            }
            if show_relief {
                if r.relief_tex.is_none() {
                    let img = build_relief_image(r.width as usize, r.height as usize, &r.hill_u8);
                    r.relief_tex = Some(ctx.load_texture(
                        format!("terreno_relief_{ri}"),
                        img,
                        TextureOptions::LINEAR,
                    ));
                }
                if let Some(tex) = &r.relief_tex {
                    painter.image(tex.id(), dst, uv, tint);
                }
            }
            if show_slope {
                if r.slope_tex.is_none() {
                    let img = build_slope_image(r.width as usize, r.height as usize, &r.pend_u8);
                    r.slope_tex = Some(ctx.load_texture(
                        format!("terreno_slope_{ri}"),
                        img,
                        TextureOptions::LINEAR,
                    ));
                }
                if let Some(tex) = &r.slope_tex {
                    painter.image(tex.id(), dst, uv, tint);
                }
            }
        }
    }

    /// Dibuja la red hidrográfica oficial DGA/MOP en coordenadas de pantalla con clipping rápido.
    pub fn draw_rios(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        cam_x: f32,
        cam_y: f32,
        ppm: f32,
        scr_cx: f32,
        scr_cy: f32,
    ) {
        if !self.loaded_hidro || self.rios.is_empty() {
            return;
        }
        let inv_ppm = 1.0 / ppm.max(1e-6);
        let vmin_x = cam_x - (scr_cx - rect.left()) * inv_ppm;
        let vmax_x = cam_x + (rect.right() - scr_cx) * inv_ppm;
        let vmin_y = cam_y - (rect.bottom() - scr_cy) * inv_ppm;
        let vmax_y = cam_y + (scr_cy - rect.top()) * inv_ppm;

        let width: f32 = if ppm > 0.25 { 2.0 } else if ppm > 0.05 { 1.4 } else { 1.0 };
        let stroke = egui::Stroke::new(width, Color32::from_rgba_unmultiplied(56, 189, 248, 215));
        let mut pts_buf: Vec<Pos2> = Vec::with_capacity(64);
        for rio in &self.rios {
            let b = rio.bbox_rel;
            if b[2] < vmin_x || b[0] > vmax_x || b[3] < vmin_y || b[1] > vmax_y {
                continue;
            }
            if (b[2] - b[0]) * ppm < 1.8 && (b[3] - b[1]) * ppm < 1.8 {
                continue;
            }
            pts_buf.clear();
            let mut last: Option<Pos2> = None;
            for &[rx, ry] in &rio.pts_rel {
                let p = Pos2::new(scr_cx + (rx - cam_x) * ppm, scr_cy - (ry - cam_y) * ppm);
                // Decimación sub-píxel al hacer zoom out para mantener 60+ FPS
                if let Some(lp) = last {
                    if (p.x - lp.x).abs() < 1.2 && (p.y - lp.y).abs() < 1.2 {
                        continue;
                    }
                }
                pts_buf.push(p);
                last = Some(p);
            }
            if pts_buf.len() >= 2 {
                painter.add(egui::Shape::line(pts_buf.clone(), stroke));
            }
        }
    }
}

#[inline]
fn slope_color(pend_deg: f32) -> Color32 {
    if pend_deg < 10.0 {
        Color32::from_rgba_unmultiplied(34, 197, 94, 175)
    } else if pend_deg < 15.0 {
        Color32::from_rgba_unmultiplied(132, 204, 22, 180)
    } else if pend_deg < 20.0 {
        Color32::from_rgba_unmultiplied(250, 204, 21, 190)
    } else if pend_deg < 30.0 {
        Color32::from_rgba_unmultiplied(249, 115, 22, 205)
    } else {
        Color32::from_rgba_unmultiplied(239, 68, 68, 220)
    }
}

fn build_slope_image(w: usize, h: usize, pend_u8: &[u8]) -> ColorImage {
    let mut pixels = vec![Color32::TRANSPARENT; w * h];
    for (i, &p) in pend_u8.iter().enumerate().take(w * h) {
        if p == 0 {
            continue;
        }
        let deg = (p as f32 - 1.0) * (60.0 / 254.0);
        pixels[i] = slope_color(deg);
    }
    ColorImage {
        size: [w, h],
        pixels,
    }
}

fn build_relief_image(w: usize, h: usize, hill_u8: &[u8]) -> ColorImage {
    let mut pixels = vec![Color32::TRANSPARENT; w * h];
    for (i, &v) in hill_u8.iter().enumerate().take(w * h) {
        if v == 0 {
            continue;
        }
        pixels[i] = Color32::from_rgba_unmultiplied(v, v, v, 195);
    }
    ColorImage {
        size: [w, h],
        pixels,
    }
}

/// UI compacta de filtros de Terreno e Hidrografía DGA en el panel lateral/pop-up.
pub fn draw_terreno_filters_ui(
    ui: &mut egui::Ui,
    flt: &mut TerrenoFilterState,
    store: &TerrenoStore,
    in_popout: bool,
) -> bool {
    if !store.loaded_terreno && !store.loaded_hidro {
        return false;
    }
    let mut changed = false;
    let id_tag = if in_popout { "terreno_flt_pop" } else { "terreno_flt_side" };

    egui::CollapsingHeader::new(
        RichText::new("Relieve del Terreno y Ríos")
            .strong()
            .color(Color32::from_rgb(134, 239, 172)),
    )
    .id_salt(id_tag)
    .default_open(flt.is_terreno_active() || flt.is_hidro_active())
    .show(ui, |ui| {
        if store.loaded_terreno {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Inclinación máx. (°):").small());
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut flt.pend_max_str)
                            .hint_text("ej. 15")
                            .desired_width(56.0),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("Mínimo terreno plano:").small());
                let mut pct = flt.pct_plano_min as u32;
                if ui.add(egui::Slider::new(&mut pct, 0..=100).suffix("%")).changed() {
                    flt.pct_plano_min = pct as u8;
                    changed = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("Altitud (m):").small());
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut flt.alt_min_str)
                            .hint_text("mín")
                            .desired_width(52.0),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.label("-");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut flt.alt_max_str)
                            .hint_text("máx")
                            .desired_width(52.0),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.label(RichText::new("Exposición al sol:").small().weak());
            ui.horizontal_wrapped(|ui| {
                for (i, lbl) in ORIENT_LABELS.iter().enumerate() {
                    let bit = 1u16 << i;
                    let on = (flt.orient_mask & bit) != 0;
                    if ui.selectable_label(on, *lbl).clicked() {
                        flt.orient_mask ^= bit;
                        changed = true;
                    }
                }
                if ui.small_button("Todas").clicked() {
                    flt.orient_mask = 0x1FF;
                    changed = true;
                }
            });
        }
        if store.loaded_hidro {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Distancia máx. a río (m):").small());
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut flt.dist_rio_max_str)
                            .hint_text("ej. 500")
                            .desired_width(64.0),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
        }
        if (flt.is_terreno_active() || flt.is_hidro_active()) && ui.small_button("Limpiar terreno").clicked() {
            flt.reset();
            changed = true;
        }
    });

    if changed {
        flt.sync_parsed();
    }
    changed
}

// ---------------------------------------------------------------------------
// Pipeline ETL 100% Rust: Copernicus GLO-30 COG (HTTP Range) + DGA Ríos
// ---------------------------------------------------------------------------

/// Cuenta cuántos shards `terreno.tbin` e `hidro.hbin` existen para las comunas activas.
pub fn count_existing_shards(comunas_dir: &Path, active: &[ActiveComunaEntry]) -> (usize, usize) {
    let mut t = 0usize;
    let mut h = 0usize;
    for e in active {
        let d = comunas_dir.join(&e.key);
        if d.join("terreno.tbin").exists() {
            t += 1;
        }
        if d.join("hidro.hbin").exists() {
            h += 1;
        }
    }
    (t, h)
}

/// Construye incrementalmente los shards `terreno.tbin` y/o `hidro.hbin` para las comunas activas.
/// Salta en 0 ms toda comuna ya procesada cuyo shard coincida con el `roles.rc2` actual.
pub fn build_terreno_hidro_comuna_shards(
    comunas_dir: &Path,
    active: &[ActiveComunaEntry],
    dem_cache_dir: &Path,
    build_dem: bool,
    build_hidro: bool,
    force: bool,
    cancel: &AtomicBool,
    tx: &Sender<EtlProgress>,
) -> Result<bool, String> {
    if active.is_empty() || (!build_dem && !build_hidro) {
        return Ok(false);
    }
    let _ = fs::create_dir_all(dem_cache_dir);
    let agent = ureq::builder()
        .timeout(Duration::from_secs(60))
        .user_agent("VisorRolesRust/3.2 (Windows)")
        .build();

    let mut any_updated = false;
    let mut cog_hdr_cache: HashMap<String, Option<CogHeader>> = HashMap::new();
    let total = active.len();

    for (ci, entry) in active.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Operación cancelada por el usuario.".into());
        }
        let cdir = comunas_dir.join(&entry.key);
        let rc2_path = cdir.join("roles.rc2");
        if !rc2_path.exists() {
            continue;
        }
        let base_frac = ci as f32 / total as f32;
        let span = 1.0 / total as f32;

        let tbin_path = cdir.join("terreno.tbin");
        let hbin_path = cdir.join("hidro.hbin");

        let header_count_matches = |p: &Path, magic: &[u8; 8], expected: u32| -> bool {
            if expected == 0 {
                return p.exists();
            }
            let Ok(mut f) = File::open(p) else { return false };
            let mut hdr = [0u8; 12];
            if f.read_exact(&mut hdr).is_err() {
                return false;
            }
            &hdr[0..8] == magic && u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) == expected
        };

        let need_dem = build_dem && (force || !header_count_matches(&tbin_path, TERRENO_MAGIC, entry.num_props));
        let need_hidro = build_hidro && (force || !header_count_matches(&hbin_path, HIDRO_MAGIC, entry.num_props));
        if !need_dem && !need_hidro {
            continue;
        }

        let _ = tx.send(EtlProgress::Stage {
            label: format!("Analizando relieve y ríos de {} ({} de {total})...", entry.name, ci + 1),
            frac: base_frac + span * 0.1,
        });

        let tmp_bvh = dem_cache_dir.join(format!(".tmp_terreno_bvh_{}.bin", entry.code));
        let ds = Dataset::load_comuna_shards(comunas_dir, std::slice::from_ref(entry), &tmp_bvh)
            .map_err(|e| format!("No pudimos abrir el mapa de {}: {e}", entry.name))?;
        let _ = fs::remove_file(&tmp_bvh);
        let (min_x, min_y, max_x, max_y) = ds.global_bounds;
        let (lon0, lat0) = mercator_to_lonlat(min_x as f64 + ds.origin_mx, min_y as f64 + ds.origin_my);
        let (lon1, lat1) = mercator_to_lonlat(max_x as f64 + ds.origin_mx, max_y as f64 + ds.origin_my);
        let pad = 0.02;
        let (w_lon, e_lon) = (lon0.min(lon1) - pad, lon0.max(lon1) + pad);
        let (s_lat, n_lat) = (lat0.min(lat1) - pad, lat0.max(lat1) + pad);

        if need_dem {
            let _ = tx.send(EtlProgress::Log(format!(
                "  Descargando relieve del terreno para {}...",
                entry.name
            )));
            match build_one_comuna_terreno(
                &agent,
                dem_cache_dir,
                &mut cog_hdr_cache,
                &ds,
                w_lon,
                s_lat,
                e_lon,
                n_lat,
                &tbin_path,
                cancel,
            ) {
                Ok(valid) => {
                    any_updated = true;
                    let _ = tx.send(EtlProgress::Log(format!(
                        "  ✓ {}: relieve calculado en {valid} de {} propiedades.",
                        entry.name,
                        ds.props.len()
                    )));
                }
                Err(e) => {
                    let _ = tx.send(EtlProgress::Log(format!("  Aviso en relieve de {}: {e}", entry.name)));
                }
            }
        }

        if need_hidro {
            let _ = tx.send(EtlProgress::Stage {
                label: format!("Consultando ríos y esteros de {} ({} de {total})...", entry.name, ci + 1),
                frac: base_frac + span * 0.65,
            });
            match build_one_comuna_hidro(&agent, &ds, w_lon, s_lat, e_lon, n_lat, &hbin_path, cancel) {
                Ok((n_rios, _n_valid)) => {
                    any_updated = true;
                    let _ = tx.send(EtlProgress::Log(format!(
                        "  ✓ {}: {n_rios} ríos o esteros ubicados cerca de las propiedades.",
                        entry.name
                    )));
                }
                Err(e) => {
                    let _ = tx.send(EtlProgress::Log(format!("  Aviso en ríos de {}: {e}", entry.name)));
                }
            }
        }
    }

    Ok(any_updated)
}

// ---------------------------------------------------------------------------
// Decoder COG/GeoTIFF Copernicus GLO-30 (Classic TIFF LE, Float32, DEFLATE, Predictor=3)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CogHeader {
    width: usize,
    height: usize,
    tile_w: usize,
    tile_h: usize,
    tiles_x: usize,
    tiles_y: usize,
    scale_x: f64,
    scale_y: f64,
    origin_lon: f64,
    origin_lat: f64,
    compression: u16,
    predictor: u16,
    tile_offsets: Vec<u64>,
    tile_counts: Vec<u64>,
}

fn copernicus_tile_name(lat_floor: i32, lon_floor: i32) -> String {
    let ns = if lat_floor >= 0 { 'N' } else { 'S' };
    let ew = if lon_floor >= 0 { 'E' } else { 'W' };
    format!(
        "Copernicus_DSM_COG_10_{ns}{:02}_00_{ew}{:03}_00_DEM",
        lat_floor.abs(),
        lon_floor.abs()
    )
}

fn copernicus_tile_url(tile_name: &str) -> String {
    format!("{COPERNICUS_BASE}/{tile_name}/{tile_name}.tif")
}

fn http_range(agent: &ureq::Agent, url: &str, start: u64, end_incl: u64) -> Result<Vec<u8>, String> {
    let resp = agent
        .get(url)
        .set("Range", &format!("bytes={start}-{end_incl}"))
        .call()
        .map_err(|e| format!("HTTP Range error {url}: {e}"))?;
    let status = resp.status();
    if status != 206 && status != 200 {
        return Err(format!("HTTP {status} en {url}"));
    }
    let mut buf = Vec::with_capacity((end_incl - start + 1) as usize);
    resp.into_reader()
        .read_to_end(&mut buf)
        .map_err(|e| format!("Error leyendo bytes de {url}: {e}"))?;
    Ok(buf)
}

fn fetch_cog_header(
    agent: &ureq::Agent,
    dem_cache_dir: &Path,
    tile_name: &str,
) -> Result<Option<CogHeader>, String> {
    let url = copernicus_tile_url(tile_name);
    let hdr_path = dem_cache_dir.join(format!("{tile_name}.hdr"));
    let hdr_bytes = if hdr_path.exists() {
        fs::read(&hdr_path).map_err(|e| e.to_string())?
    } else {
        match http_range(agent, &url, 0, 16383) {
            Ok(b) => {
                let _ = fs::write(&hdr_path, &b);
                b
            }
            Err(e) if e.contains("404") => return Ok(None),
            Err(e) => return Err(e),
        }
    };
    if hdr_bytes.len() < 16 || &hdr_bytes[0..2] != b"II" {
        return Ok(None);
    }
    let parsed = parse_tiff_header(&hdr_bytes)?;
    Ok(Some(parsed))
}

fn parse_tiff_header(buf: &[u8]) -> Result<CogHeader, String> {
    let rd16 = |o: usize| -> Result<u16, String> {
        buf.get(o..o + 2)
            .map(|s| u16::from_le_bytes([s[0], s[1]]))
            .ok_or_else(|| "IFD truncado (u16)".into())
    };
    let rd32 = |o: usize| -> Result<u32, String> {
        buf.get(o..o + 4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            .ok_or_else(|| "IFD truncado (u32)".into())
    };
    let rd64 = |o: usize| -> Result<f64, String> {
        buf.get(o..o + 8)
            .map(|s| f64::from_le_bytes(s.try_into().unwrap()))
            .ok_or_else(|| "IFD truncado (f64)".into())
    };

    if rd16(2)? != 42 {
        return Err("Solo Classic TIFF v42 soportado".into());
    }
    let ifd = rd32(4)? as usize;
    let n_entries = rd16(ifd)? as usize;

    let mut width = 0usize;
    let mut height = 0usize;
    let mut tile_w = 0usize;
    let mut tile_h = 0usize;
    let mut compression = 1u16;
    let mut predictor = 1u16;
    let mut off_ptr = 0usize;
    let mut off_cnt = 0usize;
    let mut off_type = 4u16;
    let mut bc_ptr = 0usize;
    let mut bc_cnt = 0usize;
    let mut bc_type = 4u16;
    let mut scale_x = 1.0 / 3600.0;
    let mut scale_y = 1.0 / 3600.0;
    let mut origin_lon = 0.0;
    let mut origin_lat = 0.0;

    for i in 0..n_entries {
        let eo = ifd + 2 + i * 12;
        let tag = rd16(eo)?;
        let typ = rd16(eo + 2)?;
        let cnt = rd32(eo + 4)? as usize;
        let val_off = eo + 8;
        let val_u32 = rd32(val_off)?;
        match tag {
            256 => width = if typ == 3 { rd16(val_off)? as usize } else { val_u32 as usize },
            257 => height = if typ == 3 { rd16(val_off)? as usize } else { val_u32 as usize },
            259 => compression = rd16(val_off)?,
            317 => predictor = rd16(val_off)?,
            322 => tile_w = if typ == 3 { rd16(val_off)? as usize } else { val_u32 as usize },
            323 => tile_h = if typ == 3 { rd16(val_off)? as usize } else { val_u32 as usize },
            324 => {
                off_type = typ;
                off_cnt = cnt;
                off_ptr = if cnt == 1 { val_off } else { val_u32 as usize };
            }
            325 => {
                bc_type = typ;
                bc_cnt = cnt;
                bc_ptr = if cnt == 1 { val_off } else { val_u32 as usize };
            }
            33550 if cnt >= 2 => {
                let p = val_u32 as usize;
                scale_x = rd64(p)?;
                scale_y = rd64(p + 8)?;
            }
            33922 if cnt >= 6 => {
                let p = val_u32 as usize;
                origin_lon = rd64(p + 24)?;
                origin_lat = rd64(p + 32)?;
            }
            _ => {}
        }
    }

    if width == 0 || height == 0 || tile_w == 0 || tile_h == 0 || off_cnt == 0 || bc_cnt == 0 {
        return Err("Cabecera GeoTIFF incompleta (se requiere COG tiled)".into());
    }
    let read_arr = |ptr: usize, cnt: usize, typ: u16| -> Result<Vec<u64>, String> {
        let mut out = Vec::with_capacity(cnt);
        for i in 0..cnt {
            let v = if typ == 3 {
                rd16(ptr + i * 2)? as u64
            } else if typ == 4 {
                rd32(ptr + i * 4)? as u64
            } else if typ == 16 {
                let lo = rd32(ptr + i * 8)? as u64;
                let hi = rd32(ptr + i * 8 + 4)? as u64;
                lo | (hi << 32)
            } else {
                return Err(format!("Tipo TIFF no soportado: {typ}"));
            };
            out.push(v);
        }
        Ok(out)
    };

    let tile_offsets = read_arr(off_ptr, off_cnt, off_type)?;
    let tile_counts = read_arr(bc_ptr, bc_cnt, bc_type)?;
    let tiles_x = (width + tile_w - 1) / tile_w;
    let tiles_y = (height + tile_h - 1) / tile_h;

    Ok(CogHeader {
        width,
        height,
        tile_w,
        tile_h,
        tiles_x,
        tiles_y,
        scale_x,
        scale_y,
        origin_lon,
        origin_lat,
        compression,
        predictor,
        tile_offsets,
        tile_counts,
    })
}

/// Revierte el **Floating-Point Horizontal Predictor (TIFF Predictor=3)** descrito en
/// Adobe TIFF Technical Note 3.
pub fn undo_float32_predictor(raw: &mut [u8], width: usize, height: usize) {
    let row_bytes = width * 4;
    let mut row_tmp = vec![0u8; row_bytes];
    for r in 0..height {
        let st = r * row_bytes;
        if st + row_bytes > raw.len() {
            break;
        }
        let row = &mut raw[st..st + row_bytes];
        // 1. Prefix-sum byte a byte
        for i in 1..row_bytes {
            row[i] = row[i].wrapping_add(row[i - 1]);
        }
        // 2. Unshuffle desde 4 planos big-endian [MSB..LSB] a Float32 little-endian
        row_tmp.copy_from_slice(row);
        for c in 0..width {
            // Adobe TN3 almacena planos en orden MSB -> LSB
            row[c * 4 + 3] = row_tmp[c];
            row[c * 4 + 2] = row_tmp[width + c];
            row[c * 4 + 1] = row_tmp[2 * width + c];
            row[c * 4] = row_tmp[3 * width + c];
        }
    }
}

/// Descarga (o lee de caché) un único subtile COG `1024×1024` y lo devuelve como `Vec<i16>`
/// cuantizado a `0.25 m` (`i16::MIN` = nodata). Ocupa la mitad de RAM/disco que `f32`!
fn fetch_cog_subtile_q25(
    agent: &ureq::Agent,
    dem_cache_dir: &Path,
    tile_name: &str,
    hdr: &CogHeader,
    tidx: usize,
) -> Result<Vec<i16>, String> {
    let cache_p = dem_cache_dir.join(format!("{tile_name}_t{tidx}.q25"));
    let n_pix = hdr.tile_w * hdr.tile_h;
    if cache_p.exists() {
        if let Ok(bytes) = fs::read(&cache_p) {
            if bytes.len() == n_pix * 2 {
                let mut out = Vec::with_capacity(n_pix);
                for ch in bytes.chunks_exact(2) {
                    out.push(i16::from_le_bytes([ch[0], ch[1]]));
                }
                return Ok(out);
            }
        }
    }

    let off = hdr.tile_offsets[tidx];
    let cnt = hdr.tile_counts[tidx];
    if off == 0 || cnt == 0 {
        return Ok(vec![i16::MIN; n_pix]);
    }
    let url = copernicus_tile_url(tile_name);
    let compressed = http_range(agent, &url, off, off + cnt - 1)?;

    let mut raw = if hdr.compression == 8 {
        let mut dec = ZlibDecoder::new(compressed.as_slice());
        let mut out = Vec::with_capacity(n_pix * 4);
        dec.read_to_end(&mut out)
            .map_err(|e| format!("Error descomprimiendo DEFLATE en {tile_name}#{tidx}: {e}"))?;
        out
    } else if hdr.compression == 1 {
        compressed
    } else {
        return Err(format!(
            "Compresión TIFF {} no soportada en {tile_name}",
            hdr.compression
        ));
    };

    if raw.len() < n_pix * 4 {
        return Err(format!(
            "Subtile truncado en {tile_name}#{tidx}: {} < {}",
            raw.len(),
            n_pix * 4
        ));
    }
    if hdr.predictor == 3 {
        undo_float32_predictor(&mut raw, hdr.tile_w, hdr.tile_h);
    }

    let mut q = Vec::with_capacity(n_pix);
    let mut disk = Vec::with_capacity(n_pix * 2);
    for ch in raw[..n_pix * 4].chunks_exact(4) {
        let z = f32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
        let v = if !z.is_finite() || z < -500.0 || z > 9000.0 {
            i16::MIN
        } else {
            (z * 4.0).round().clamp(-30_000.0, 32_760.0) as i16
        };
        q.push(v);
        disk.extend_from_slice(&v.to_le_bytes());
    }
    let _ = fs::write(&cache_p, &disk);
    Ok(q)
}

/// Mosaico `f32` en grilla regular WGS84 (`NaN` = nodata/mar/borde).
struct DemGrid {
    w: usize,
    h: usize,
    lon0: f64,
    lat_top: f64,
    dlon: f64,
    dlat: f64,
    z: Vec<f32>,
}

impl DemGrid {
    #[inline]
    fn sample_bilinear(&self, lon: f64, lat: f64) -> Option<f32> {
        let fx = (lon - self.lon0) / self.dlon;
        let fy = (self.lat_top - lat) / self.dlat;
        if fx < 0.0 || fy < 0.0 || fx > (self.w - 1) as f64 || fy > (self.h - 1) as f64 {
            return None;
        }
        let x0 = fx.floor() as usize;
        let y0 = fy.floor() as usize;
        let x1 = (x0 + 1).min(self.w - 1);
        let y1 = (y0 + 1).min(self.h - 1);
        let tx = (fx - x0 as f64) as f32;
        let ty = (fy - y0 as f64) as f32;
        let v00 = self.z[y0 * self.w + x0];
        let v10 = self.z[y0 * self.w + x1];
        let v01 = self.z[y1 * self.w + x0];
        let v11 = self.z[y1 * self.w + x1];
        if v00.is_finite() && v10.is_finite() && v01.is_finite() && v11.is_finite() {
            let a = v00 + (v10 - v00) * tx;
            let b = v01 + (v11 - v01) * tx;
            Some(a + (b - a) * ty)
        } else {
            let nx = fx.round().clamp(0.0, (self.w - 1) as f64) as usize;
            let ny = fy.round().clamp(0.0, (self.h - 1) as f64) as usize;
            let v = self.z[ny * self.w + nx];
            v.is_finite().then_some(v)
        }
    }
}

fn fetch_dem_mosaic(
    agent: &ureq::Agent,
    dem_cache_dir: &Path,
    hdr_cache: &mut HashMap<String, Option<CogHeader>>,
    w_lon: f64,
    s_lat: f64,
    e_lon: f64,
    n_lat: f64,
    cancel: &AtomicBool,
) -> Result<DemGrid, String> {
    // Paso de grilla ~30 m (1/3600°) — se incrementa a 60 m solo si el bbox es gigante
    let span_lon = (e_lon - w_lon).max(0.01);
    let span_lat = (n_lat - s_lat).max(0.01);
    let base_step = 1.0 / 3600.0;
    let raw_w = (span_lon / base_step).ceil() as usize;
    let raw_h = (span_lat / base_step).ceil() as usize;
    let stride = ((raw_w.max(raw_h) + 3999) / 4000).max(1);
    let dlon = base_step * stride as f64;
    let dlat = base_step * stride as f64;
    let gw = ((span_lon / dlon).ceil() as usize).max(4);
    let gh = ((span_lat / dlat).ceil() as usize).max(4);
    let mut grid = vec![f32::NAN; gw * gh];

    let lat_min_i = s_lat.floor() as i32;
    let lat_max_i = n_lat.floor() as i32;
    let lon_min_i = w_lon.floor() as i32;
    let lon_max_i = e_lon.floor() as i32;

    for lat_i in lat_min_i..=lat_max_i {
        for lon_i in lon_min_i..=lon_max_i {
            if cancel.load(Ordering::Relaxed) {
                return Err("Operación cancelada por el usuario.".into());
            }
            let tname = copernicus_tile_name(lat_i, lon_i);
            let hdr_opt = if let Some(cached) = hdr_cache.get(&tname) {
                cached.clone()
            } else {
                let loaded = fetch_cog_header(agent, dem_cache_dir, &tname)?;
                hdr_cache.insert(tname.clone(), loaded.clone());
                loaded
            };
            let Some(hdr) = hdr_opt else {
                continue;
            };

            let x_min_px = ((w_lon - hdr.origin_lon) / hdr.scale_x).floor().max(0.0) as usize;
            let x_max_px = ((e_lon - hdr.origin_lon) / hdr.scale_x)
                .ceil()
                .min((hdr.width - 1) as f64) as usize;
            let y_min_px = ((hdr.origin_lat - n_lat) / hdr.scale_y).floor().max(0.0) as usize;
            let y_max_px = ((hdr.origin_lat - s_lat) / hdr.scale_y)
                .ceil()
                .min((hdr.height - 1) as f64) as usize;

            if x_min_px >= hdr.width || y_min_px >= hdr.height || x_max_px < x_min_px || y_max_px < y_min_px {
                continue;
            }
            let tx0 = x_min_px / hdr.tile_w;
            let tx1 = (x_max_px / hdr.tile_w).min(hdr.tiles_x - 1);
            let ty0 = y_min_px / hdr.tile_h;
            let ty1 = (y_max_px / hdr.tile_h).min(hdr.tiles_y - 1);

            for ty in ty0..=ty1 {
                for tx in tx0..=tx1 {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Operación cancelada por el usuario.".into());
                    }
                    let tidx = ty * hdr.tiles_x + tx;
                    let sub = fetch_cog_subtile_q25(agent, dem_cache_dir, &tname, &hdr, tidx)?;
                    let base_px = tx * hdr.tile_w;
                    let base_py = ty * hdr.tile_h;
                    let px_end = (base_px + hdr.tile_w).min(hdr.width);
                    let py_end = (base_py + hdr.tile_h).min(hdr.height);

                    for py in base_py.max(y_min_px)..py_end.min(y_max_px + 1) {
                        let lat = hdr.origin_lat - (py as f64 + 0.5) * hdr.scale_y;
                        let gy_f = (n_lat - lat) / dlat;
                        if gy_f < 0.0 || gy_f >= gh as f64 {
                            continue;
                        }
                        let gy = gy_f as usize;
                        let ly = py - base_py;
                        for px in (base_px.max(x_min_px)..px_end.min(x_max_px + 1)).step_by(stride) {
                            let lon = hdr.origin_lon + (px as f64 + 0.5) * hdr.scale_x;
                            let gx_f = (lon - w_lon) / dlon;
                            if gx_f < 0.0 || gx_f >= gw as f64 {
                                continue;
                            }
                            let gx = gx_f as usize;
                            let q = sub[ly * hdr.tile_w + (px - base_px)];
                            if q != i16::MIN {
                                let z = q as f32 * 0.25;
                                // Enmascarar mar / vacíos exactos 0.0
                                if z > 0.05 {
                                    grid[gy * gw + gx] = z;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(DemGrid {
        w: gw,
        h: gh,
        lon0: w_lon,
        lat_top: n_lat,
        dlon,
        dlat,
        z: grid,
    })
}

/// Calcula pendiente en grados y orientación (`0..=8`) usando **Horn 3×3** con métricas reales locales.
pub fn compute_horn_slope_aspect(
    dem_z: &[f32],
    w: usize,
    h: usize,
    lat_top: f64,
    dlon: f64,
    dlat: f64,
) -> (Vec<f32>, Vec<u8>, Vec<u8>) {
    let n = w * h;
    let mut slope = vec![f32::NAN; n];
    let mut orient = vec![255u8; n];
    let mut hill = vec![0u8; n];

    let dy_m = dlat.to_radians() * MERCATOR_R;
    // 4 acimuts ponderados (N, NO, O, NE) a elevación 45° para relieve sin sombras muertas
    let elev = 45.0_f64.to_radians();
    let cos_z = (std::f64::consts::FRAC_PI_2 - elev).cos() as f32;
    let sin_z = (std::f64::consts::FRAC_PI_2 - elev).sin() as f32;
    let az_dirs: [(f32, f32, f32); 4] = [
        (0.0, 1.0, 0.20),
        (-0.7071, 0.7071, 0.35),
        (-1.0, 0.0, 0.25),
        (0.7071, 0.7071, 0.20),
    ];

    for y in 1..(h.saturating_sub(1)) {
        let lat = lat_top - (y as f64 + 0.5) * dlat;
        let dx_m = (dlon.to_radians() * MERCATOR_R * lat.to_radians().cos()).abs().max(1.0);
        let inv_8dx = 1.0 / (8.0 * dx_m as f32);
        let inv_8dy = 1.0 / (8.0 * dy_m as f32);

        for x in 1..(w.saturating_sub(1)) {
            let idx = y * w + x;
            let zc = dem_z[idx];
            if !zc.is_finite() {
                continue;
            }
            let znw = dem_z[idx - w - 1];
            let zn = dem_z[idx - w];
            let zne = dem_z[idx - w + 1];
            let zw = dem_z[idx - 1];
            let ze = dem_z[idx + 1];
            let zsw = dem_z[idx + w - 1];
            let zs = dem_z[idx + w];
            let zse = dem_z[idx + w + 1];
            if !znw.is_finite()
                || !zn.is_finite()
                || !zne.is_finite()
                || !zw.is_finite()
                || !ze.is_finite()
                || !zsw.is_finite()
                || !zs.is_finite()
                || !zse.is_finite()
            {
                continue;
            }
            let dzdx = ((zne + 2.0 * ze + zse) - (znw + 2.0 * zw + zsw)) * inv_8dx;
            let dzdy = ((zsw + 2.0 * zs + zse) - (znw + 2.0 * zn + zne)) * inv_8dy;
            let grad = (dzdx * dzdx + dzdy * dzdy).sqrt();
            let s_rad = grad.atan();
            let s_deg = s_rad.to_degrees();
            slope[idx] = s_deg;

            orient[idx] = if s_deg < 2.0 {
                0 // Plano
            } else {
                // Vector hacia abajo (aspect): x = -dzdx (este +), y = +dzdy (sur +, invertir para norte +)
                let aspect = (-dzdx).atan2(-dzdy).to_degrees().rem_euclid(360.0);
                let sector = ((aspect + 22.5) / 45.0).floor() as usize % 8;
                (1 + sector) as u8
            };

            let nx = -dzdx;
            let ny = dzdy;
            let inv_len = 1.0 / (nx * nx + ny * ny + 1.0).sqrt();
            let (nnx, nny, nnz) = (nx * inv_len, ny * inv_len, inv_len);
            let mut hs = 0.0_f32;
            for &(ax, ay, wt) in &az_dirs {
                let dot = (cos_z * nnz + sin_z * (nnx * ax + nny * ay)).clamp(0.0, 1.0);
                hs += wt * dot;
            }
            hill[idx] = (hs * 254.0).round().clamp(1.0, 255.0) as u8;
        }
    }

    (slope, orient, hill)
}

/// Mediana exacta en `O(K)` promedio mediante `select_nth_unstable_by`.
fn median_f32(vals: &mut [f32]) -> f32 {
    if vals.is_empty() {
        return 0.0;
    }
    let mid = vals.len() / 2;
    vals.select_nth_unstable_by(mid, |a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    vals[mid]
}

fn build_one_comuna_terreno(
    agent: &ureq::Agent,
    dem_cache_dir: &Path,
    hdr_cache: &mut HashMap<String, Option<CogHeader>>,
    ds: &Dataset,
    w_lon: f64,
    s_lat: f64,
    e_lon: f64,
    n_lat: f64,
    out_path: &Path,
    cancel: &AtomicBool,
) -> Result<usize, String> {
    let dem = fetch_dem_mosaic(agent, dem_cache_dir, hdr_cache, w_lon, s_lat, e_lon, n_lat, cancel)?;
    let (slope, orient, hill) =
        compute_horn_slope_aspect(&dem.z, dem.w, dem.h, dem.lat_top, dem.dlon, dem.dlat);

    // 1. Estadísticas por predio (scanline polygon rasterization + fallback bilineal en centroide)
    let mut stats = Vec::with_capacity(ds.props.len());
    let mut alt_buf = Vec::with_capacity(128);
    let mut x_inters = Vec::with_capacity(32);
    let mut valid_count = 0usize;

    for (pi, p) in ds.props.iter().enumerate() {
        if (pi & 8191) == 0 && cancel.load(Ordering::Relaxed) {
            return Err("Operación cancelada por el usuario.".into());
        }
        let b = ds.bboxes[pi];
        let (plon0, plat0) = mercator_to_lonlat(b[0] as f64 + ds.origin_mx, b[1] as f64 + ds.origin_my);
        let (plon1, plat1) = mercator_to_lonlat(b[2] as f64 + ds.origin_mx, b[3] as f64 + ds.origin_my);
        let gx0 = ((plon0.min(plon1) - dem.lon0) / dem.dlon).floor().max(0.0) as usize;
        let gx1 = ((plon0.max(plon1) - dem.lon0) / dem.dlon).ceil().min((dem.w - 1) as f64) as usize;
        let gy0 = ((dem.lat_top - plat0.max(plat1)) / dem.dlat).floor().max(0.0) as usize;
        let gy1 = ((dem.lat_top - plat0.min(plat1)) / dem.dlat).ceil().min((dem.h - 1) as f64) as usize;

        alt_buf.clear();
        let mut s_sum = 0.0_f64;
        let mut s_cnt = 0u32;
        let mut flat_15 = 0u32;
        let mut o_hist = [0u32; 9];
        let mut alt_min = f32::INFINITY;
        let mut alt_max = f32::NEG_INFINITY;

        // Scanline O(1) sin trigonométricas: `ry` precalculado por fila y longitud lineal en Mercator
        if gx1 > gx0 && gy1 > gy0 && (gx1 - gx0) * (gy1 - gy0) <= 40_000 {
            let ps = p.poly_start as usize;
            let pe = ps + p.poly_count as usize;
            let rad_to_deg_over_r = 180.0 / (std::f64::consts::PI * crate::geo::MERCATOR_R);
            for part in &ds.polys[ps..pe] {
                if part.ring_count == 0 {
                    continue;
                }
                let ring = &ds.rings[part.ring_start as usize];
                let verts = ds.ring_verts(ring);
                if verts.len() < 3 {
                    continue;
                }
                for gy in gy0..=gy1 {
                    let lat = dem.lat_top - (gy as f64 + 0.5) * dem.dlat;
                    let (_, my_abs) = lonlat_to_mercator(0.0, lat);
                    let ry = (my_abs - ds.origin_my) as f32;
                    x_inters.clear();
                    let mut prev = verts[verts.len() - 1];
                    for &cur in verts {
                        if (prev[1] <= ry && cur[1] > ry) || (cur[1] <= ry && prev[1] > ry) {
                            let t = (ry - prev[1]) / (cur[1] - prev[1]);
                            x_inters.push(prev[0] + t * (cur[0] - prev[0]));
                        }
                        prev = cur;
                    }
                    x_inters.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    for pair in x_inters.chunks_exact(2) {
                        let l0 = (pair[0] as f64 + ds.origin_mx) * rad_to_deg_over_r;
                        let l1 = (pair[1] as f64 + ds.origin_mx) * rad_to_deg_over_r;
                        let ix0 = ((l0.min(l1) - dem.lon0) / dem.dlon).ceil().max(0.0) as usize;
                        let ix1 = ((l0.max(l1) - dem.lon0) / dem.dlon).floor().min((dem.w - 1) as f64) as usize;
                        for gx in ix0..=ix1 {
                            let k = gy * dem.w + gx;
                            let z = dem.z[k];
                            if !z.is_finite() {
                                continue;
                            }
                            alt_buf.push(z);
                            if z < alt_min { alt_min = z; }
                            if z > alt_max { alt_max = z; }
                            let sd = slope[k];
                            if sd.is_finite() {
                                s_sum += sd as f64;
                                s_cnt += 1;
                                if sd < 15.0 { flat_15 += 1; }
                                let o = orient[k] as usize;
                                if o <= 8 { o_hist[o] += 1; }
                            }
                        }
                    }
                }
            }
        }

        // Fallback: muestreo bilineal en centroide (predios urbanos chicos o muy irregulares)
        if alt_buf.is_empty() {
            let clon = 0.5 * (plon0 + plon1);
            let clat = 0.5 * (plat0 + plat1);
            if let Some(z) = dem.sample_bilinear(clon, clat) {
                alt_buf.push(z);
                alt_min = z;
                alt_max = z;
                let gx = ((clon - dem.lon0) / dem.dlon).round().clamp(0.0, (dem.w - 1) as f64) as usize;
                let gy = ((dem.lat_top - clat) / dem.dlat).round().clamp(0.0, (dem.h - 1) as f64) as usize;
                let k = gy * dem.w + gx;
                if slope[k].is_finite() {
                    s_sum = slope[k] as f64;
                    s_cnt = 1;
                    if slope[k] < 15.0 { flat_15 = 1; }
                    let o = orient[k] as usize;
                    if o <= 8 { o_hist[o] = 1; }
                }
            }
        }

        if alt_buf.is_empty() {
            stats.push(TerrenoPropStats::EMPTY);
        } else {
            let med = median_f32(&mut alt_buf);
            let pend_x10 = if s_cnt > 0 {
                ((s_sum / s_cnt as f64) * 10.0).round().clamp(0.0, 900.0) as u16
            } else {
                0
            };
            let pct_15 = if s_cnt > 0 {
                ((flat_15 as f64 * 100.0) / s_cnt as f64).round().clamp(0.0, 100.0) as u8
            } else {
                0
            };
            let dom_orient = o_hist
                .iter()
                .enumerate()
                .max_by_key(|&(_, &c)| c)
                .filter(|&(_, &c)| c > 0)
                .map(|(i, _)| i as u8)
                .unwrap_or(255);

            valid_count += 1;
            stats.push(TerrenoPropStats {
                alt_min_m: alt_min.round().clamp(-30_000.0, 30_000.0) as i16,
                alt_med_m: med.round().clamp(-30_000.0, 30_000.0) as i16,
                alt_max_m: alt_max.round().clamp(-30_000.0, 30_000.0) as i16,
                pend_media_x10: pend_x10,
                pct_menor_15: pct_15,
                orient: dom_orient,
                muestras: alt_buf.len().min(u16::MAX as usize) as u16,
            });
        }
    }

    // 2. Empaquetar mini-raster para overlay GPU (tope 1024 px lado mayor, ~1–2 MB comprimido)
    let r_step = ((dem.w.max(dem.h) + 1023) / 1024).max(1);
    let rw = (dem.w + r_step - 1) / r_step;
    let rh = (dem.h + r_step - 1) / r_step;
    let mut pend_u8 = vec![0u8; rw * rh];
    let mut hill_u8 = vec![0u8; rw * rh];
    for ry in 0..rh {
        let sy = (ry * r_step).min(dem.h - 1);
        for rx in 0..rw {
            let sx = (rx * r_step).min(dem.w - 1);
            let k = sy * dem.w + sx;
            if slope[k].is_finite() {
                pend_u8[ry * rw + rx] = 1 + (slope[k].clamp(0.0, 60.0) * (254.0 / 60.0)).round() as u8;
            }
            hill_u8[ry * rw + rx] = hill[k];
        }
    }
    let (mx0, my0) = lonlat_to_mercator(dem.lon0, dem.lat_top - dem.h as f64 * dem.dlat);
    let (mx1, my1) = lonlat_to_mercator(dem.lon0 + dem.w as f64 * dem.dlon, dem.lat_top);

    write_terreno_bin(out_path, &stats, rw as u32, rh as u32, [mx0, my0, mx1, my1], &pend_u8, &hill_u8)?;
    Ok(valid_count)
}

fn write_terreno_bin(
    path: &Path,
    stats: &[TerrenoPropStats],
    rw: u32,
    rh: u32,
    merc_bounds: [f64; 4],
    pend_u8: &[u8],
    hill_u8: &[u8],
) -> Result<(), String> {
    let mut raw_raster = Vec::with_capacity(pend_u8.len() + hill_u8.len());
    raw_raster.extend_from_slice(pend_u8);
    raw_raster.extend_from_slice(hill_u8);
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&raw_raster).map_err(|e| e.to_string())?;
    let comp = enc.finish().map_err(|e| e.to_string())?;

    let tmp = path.with_extension("tbin.tmp");
    let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
    f.write_all(TERRENO_MAGIC).map_err(|e| e.to_string())?;
    f.write_all(&(stats.len() as u32).to_le_bytes()).map_err(|e| e.to_string())?;
    f.write_all(&rw.to_le_bytes()).map_err(|e| e.to_string())?;
    f.write_all(&rh.to_le_bytes()).map_err(|e| e.to_string())?;
    for v in merc_bounds {
        f.write_all(&v.to_le_bytes()).map_err(|e| e.to_string())?;
    }
    f.write_all(&(comp.len() as u32).to_le_bytes()).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity(stats.len() * 12);
    for st in stats {
        buf.extend_from_slice(&st.alt_min_m.to_le_bytes());
        buf.extend_from_slice(&st.alt_med_m.to_le_bytes());
        buf.extend_from_slice(&st.alt_max_m.to_le_bytes());
        buf.extend_from_slice(&st.pend_media_x10.to_le_bytes());
        buf.push(st.pct_menor_15);
        buf.push(st.orient);
        buf.extend_from_slice(&st.muestras.to_le_bytes());
    }
    f.write_all(&buf).map_err(|e| e.to_string())?;
    f.write_all(&comp).map_err(|e| e.to_string())?;
    f.flush().map_err(|e| e.to_string())?;
    drop(f);
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

fn read_terreno_bin(
    path: &Path,
    expected_n: usize,
) -> Result<(Vec<TerrenoPropStats>, Option<TerrenoRaster>), String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut r = BufReader::new(f);
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic).map_err(|e| e.to_string())?;
    if &magic != TERRENO_MAGIC {
        return Err("Magic TERR01 inválido".into());
    }
    let mut hdr = [0u8; 48];
    r.read_exact(&mut hdr).map_err(|e| e.to_string())?;
    let n = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
    if n != expected_n {
        return Err(format!("Shard terreno desalineado ({n} vs {expected_n})"));
    }
    let rw = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
    let rh = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
    let merc_bounds = [
        f64::from_le_bytes(hdr[12..20].try_into().unwrap()),
        f64::from_le_bytes(hdr[20..28].try_into().unwrap()),
        f64::from_le_bytes(hdr[28..36].try_into().unwrap()),
        f64::from_le_bytes(hdr[36..44].try_into().unwrap()),
    ];
    let comp_len = u32::from_le_bytes(hdr[44..48].try_into().unwrap()) as usize;

    let mut raw_stats = vec![0u8; n * 12];
    r.read_exact(&mut raw_stats).map_err(|e| e.to_string())?;
    let mut stats = Vec::with_capacity(n);
    for ch in raw_stats.chunks_exact(12) {
        stats.push(TerrenoPropStats {
            alt_min_m: i16::from_le_bytes([ch[0], ch[1]]),
            alt_med_m: i16::from_le_bytes([ch[2], ch[3]]),
            alt_max_m: i16::from_le_bytes([ch[4], ch[5]]),
            pend_media_x10: u16::from_le_bytes([ch[6], ch[7]]),
            pct_menor_15: ch[8],
            orient: ch[9],
            muestras: u16::from_le_bytes([ch[10], ch[11]]),
        });
    }

    let raster = if rw > 0 && rh > 0 && comp_len > 0 {
        let mut comp = vec![0u8; comp_len];
        r.read_exact(&mut comp).map_err(|e| e.to_string())?;
        let mut dec = ZlibDecoder::new(comp.as_slice());
        let expected_r = (rw as usize) * (rh as usize);
        let mut raw_r = Vec::with_capacity(expected_r * 2);
        dec.read_to_end(&mut raw_r).map_err(|e| e.to_string())?;
        if raw_r.len() == expected_r * 2 {
            let hill_u8 = raw_r.split_off(expected_r);
            Some(TerrenoRaster {
                width: rw,
                height: rh,
                merc_bounds,
                pend_u8: raw_r,
                hill_u8,
                slope_tex: None,
                relief_tex: None,
            })
        } else {
            None
        }
    } else {
        None
    };

    Ok((stats, raster))
}

// ---------------------------------------------------------------------------
// Red hidrográfica oficial DGA/MOP (ArcGIS Layer 16 + Douglas-Peucker + Grid de distancias)
// ---------------------------------------------------------------------------

fn perp_dist_sq(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-12 {
        return (p[0] - a[0]).powi(2) + (p[1] - a[1]).powi(2);
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0);
    let qx = a[0] + t * dx;
    let qy = a[1] + t * dy;
    (p[0] - qx).powi(2) + (p[1] - qy).powi(2)
}

/// Simplificación Douglas-Peucker iterativa (no desborda pila en ríos largos).
pub fn simplify_polyline(pts: &[[f64; 2]], tol_m: f64) -> Vec<[f64; 2]> {
    if pts.len() <= 2 {
        return pts.to_vec();
    }
    let tol2 = tol_m * tol_m;
    let mut keep = vec![false; pts.len()];
    keep[0] = true;
    keep[pts.len() - 1] = true;
    let mut stack = vec![(0usize, pts.len() - 1)];
    while let Some((lo, hi)) = stack.pop() {
        if hi <= lo + 1 {
            continue;
        }
        let mut best_d2 = -1.0;
        let mut best_i = lo;
        let a = pts[lo];
        let b = pts[hi];
        for (i, &p) in pts.iter().enumerate().take(hi).skip(lo + 1) {
            let d2 = perp_dist_sq(p, a, b);
            if d2 > best_d2 {
                best_d2 = d2;
                best_i = i;
            }
        }
        if best_d2 > tol2 {
            keep[best_i] = true;
            stack.push((lo, best_i));
            stack.push((best_i, hi));
        }
    }
    pts.iter()
        .enumerate()
        .filter_map(|(i, &p)| keep[i].then_some(p))
        .collect()
}

/// Grilla espacial uniforme de segmentos para calcular la distancia al río más cercano en `O(1)` amortizado.
fn compute_distances_to_segments(
    ds: &Dataset,
    lines_abs: &[Vec<[f64; 2]>],
    max_search_m: f64,
) -> (Vec<u16>, usize) {
    if lines_abs.is_empty() {
        return (vec![NO_DIST_RIO; ds.props.len()], 0);
    }
    let cell = 1000.0_f64; // celda de 1 km en Web Mercator
    let mut segs: Vec<([f32; 2], [f32; 2])> = Vec::new();
    let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();

    for line in lines_abs {
        for win in line.windows(2) {
            let ax = (win[0][0] - ds.origin_mx) as f32;
            let ay = (win[0][1] - ds.origin_my) as f32;
            let bx = (win[1][0] - ds.origin_mx) as f32;
            let by = (win[1][1] - ds.origin_my) as f32;
            let sid = segs.len() as u32;
            segs.push(([ax, ay], [bx, by]));
            let cx0 = (ax.min(bx) as f64 / cell).floor() as i32;
            let cx1 = (ax.max(bx) as f64 / cell).floor() as i32;
            let cy0 = (ay.min(by) as f64 / cell).floor() as i32;
            let cy1 = (ay.max(by) as f64 / cell).floor() as i32;
            for cy in cy0..=cy1 {
                for cx in cx0..=cx1 {
                    grid.entry((cx, cy)).or_default().push(sid);
                }
            }
        }
    }

    let max_rings = (max_search_m / cell).ceil() as i32;
    let mut dists = Vec::with_capacity(ds.props.len());
    let mut valid = 0usize;
    let mid_lat_cos = mercator_to_lonlat(ds.origin_mx, ds.origin_my).1.to_radians().cos().max(0.2);

    for (pi, _) in ds.props.iter().enumerate() {
        let b = ds.bboxes[pi];
        let px = 0.5 * (b[0] + b[2]) as f64;
        let py = 0.5 * (b[1] + b[3]) as f64;
        let gcx = (px / cell).floor() as i32;
        let gcy = (py / cell).floor() as i32;
        let mut best_d2 = f64::INFINITY;

        for ring in 0..=max_rings {
            if ring >= 2 {
                let min_d = ((ring - 1) as f64) * cell;
                if min_d * min_d >= best_d2 {
                    break;
                }
            }
            for dy in -ring..=ring {
                for dx in -ring..=ring {
                    if dx.abs() != ring && dy.abs() != ring {
                        continue;
                    }
                    if let Some(list) = grid.get(&(gcx + dx, gcy + dy)) {
                        for &sid in list {
                            let (a, bseg) = segs[sid as usize];
                            let d2 = perp_dist_sq(
                                [px, py],
                                [a[0] as f64, a[1] as f64],
                                [bseg[0] as f64, bseg[1] as f64],
                            );
                            if d2 < best_d2 {
                                best_d2 = d2;
                            }
                        }
                    }
                }
            }
        }

        if best_d2.is_finite() {
            // Convertir distancia Web Mercator a metros reales aproximados usando cos(lat)
            let dm = (best_d2.sqrt() * mid_lat_cos).round().clamp(0.0, 65_000.0) as u16;
            dists.push(dm);
            valid += 1;
        } else {
            dists.push(NO_DIST_RIO);
        }
    }

    (dists, valid)
}

fn build_one_comuna_hidro(
    agent: &ureq::Agent,
    ds: &Dataset,
    w_lon: f64,
    s_lat: f64,
    e_lon: f64,
    n_lat: f64,
    out_path: &Path,
    cancel: &AtomicBool,
) -> Result<(usize, usize), String> {
    let mut all_lines_abs: Vec<Vec<[f64; 2]>> = Vec::new();
    let mut offset = 0usize;
    let page = 1000usize;
    let geom_param = format!("{w_lon:.5},{s_lat:.5},{e_lon:.5},{n_lat:.5}");

    for _ in 0..20 {
        if cancel.load(Ordering::Relaxed) {
            return Err("Operación cancelada por el usuario.".into());
        }
        let url = format!(
            "{MOP_HIDRO_L16}?where=1%3D1&geometry={geom_param}&geometryType=esriGeometryEnvelope&inSR=4326&spatialRel=esriSpatialRelIntersects&outFields=OBJECTID&returnGeometry=true&outSR=4326&resultOffset={offset}&resultRecordCount={page}&f=json"
        );
        let resp = agent
            .get(&url)
            .call()
            .map_err(|e| format!("Error consultando red hidrográfica DGA/MOP: {e}"))?;
        let text = resp.into_string().map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("JSON MOP inválido: {e}"))?;
        let feats = match v.get("features").and_then(|f| f.as_array()) {
            Some(a) if !a.is_empty() => a,
            _ => break,
        };
        let n_feats = feats.len();
        for feat in feats {
            let Some(paths) = feat.pointer("/geometry/paths").and_then(|p| p.as_array()) else {
                continue;
            };
            for path in paths {
                let Some(coords) = path.as_array() else {
                    continue;
                };
                let mut abs_pts = Vec::with_capacity(coords.len());
                for c in coords {
                    if let (Some(lon), Some(lat)) = (
                        c.get(0).and_then(|x| x.as_f64()),
                        c.get(1).and_then(|x| x.as_f64()),
                    ) {
                        let (mx, my) = lonlat_to_mercator(lon, lat);
                        abs_pts.push([mx, my]);
                    }
                }
                if abs_pts.len() >= 2 {
                    let simp = simplify_polyline(&abs_pts, 18.0);
                    if simp.len() >= 2 {
                        all_lines_abs.push(simp);
                    }
                }
            }
        }
        let exceeded = v
            .get("exceededTransferLimit")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        if !exceeded && n_feats < page {
            break;
        }
        offset += n_feats;
    }

    let (dists, valid) = compute_distances_to_segments(ds, &all_lines_abs, 12_000.0);
    write_hidro_bin(out_path, &dists, &all_lines_abs)?;
    Ok((all_lines_abs.len(), valid))
}

fn write_hidro_bin(path: &Path, dists: &[u16], lines_abs: &[Vec<[f64; 2]>]) -> Result<(), String> {
    let tmp = path.with_extension("hbin.tmp");
    let f = File::create(&tmp).map_err(|e| e.to_string())?;
    let mut w = std::io::BufWriter::with_capacity(256 * 1024, f);
    w.write_all(HIDRO_MAGIC).map_err(|e| e.to_string())?;
    w.write_all(&(dists.len() as u32).to_le_bytes()).map_err(|e| e.to_string())?;
    w.write_all(&(lines_abs.len() as u32).to_le_bytes()).map_err(|e| e.to_string())?;
    let mut dbuf = Vec::with_capacity(dists.len() * 2);
    for &d in dists {
        dbuf.extend_from_slice(&d.to_le_bytes());
    }
    w.write_all(&dbuf).map_err(|e| e.to_string())?;
    let mut lbuf = Vec::new();
    for line in lines_abs {
        w.write_all(&(line.len() as u32).to_le_bytes()).map_err(|e| e.to_string())?;
        lbuf.clear();
        lbuf.reserve(line.len() * 16);
        for &[x, y] in line {
            lbuf.extend_from_slice(&x.to_le_bytes());
            lbuf.extend_from_slice(&y.to_le_bytes());
        }
        w.write_all(&lbuf).map_err(|e| e.to_string())?;
    }
    w.flush().map_err(|e| e.to_string())?;
    drop(w);
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

fn read_hidro_bin(path: &Path, expected_n: usize) -> Result<(Vec<u16>, Vec<Vec<[f64; 2]>>), String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut r = BufReader::new(f);
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic).map_err(|e| e.to_string())?;
    if &magic != HIDRO_MAGIC {
        return Err("Magic HIDR01 inválido".into());
    }
    let mut hdr = [0u8; 8];
    r.read_exact(&mut hdr).map_err(|e| e.to_string())?;
    let n = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
    let n_lines = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    if n != expected_n {
        return Err(format!("Shard hidro desalineado ({n} vs {expected_n})"));
    }
    let mut dbuf = vec![0u8; n * 2];
    r.read_exact(&mut dbuf).map_err(|e| e.to_string())?;
    let dists: Vec<u16> = dbuf
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let mut lines = Vec::with_capacity(n_lines);
    let mut lb = [0u8; 4];
    for _ in 0..n_lines {
        r.read_exact(&mut lb).map_err(|e| e.to_string())?;
        let plen = u32::from_le_bytes(lb) as usize;
        let mut pbuf = vec![0u8; plen * 16];
        r.read_exact(&mut pbuf).map_err(|e| e.to_string())?;
        let pts = pbuf
            .chunks_exact(16)
            .map(|c| {
                [
                    f64::from_le_bytes(c[0..8].try_into().unwrap()),
                    f64::from_le_bytes(c[8..16].try_into().unwrap()),
                ]
            })
            .collect();
        lines.push(pts);
    }
    Ok((dists, lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horn_slope_matches_analytical_plane() {
        // Plano inclinado exacto hacia el Este: pendiente = 15.0°
        let w = 10usize;
        let h = 10usize;
        let lat_top: f64 = -35.5;
        let dlon: f64 = 1.0 / 3600.0;
        let dlat: f64 = 1.0 / 3600.0;
        let lat_mid: f64 = lat_top - 5.0 * dlat;
        let dx_m = (dlon.to_radians() * MERCATOR_R * lat_mid.to_radians().cos()).abs();
        let target_deg = 15.0_f64;
        let rise_per_px = target_deg.to_radians().tan() * dx_m;
        let mut z = vec![0.0_f32; w * h];
        for y in 0..h {
            for x in 0..w {
                z[y * w + x] = 100.0 + (x as f64 * rise_per_px) as f32;
            }
        }
        let (slope, orient, hill) = compute_horn_slope_aspect(&z, w, h, lat_top, dlon, dlat);
        let s = slope[5 * w + 5];
        assert!((s - 15.0).abs() < 0.2, "slope={s} expected ~15.0");
        assert_eq!(orient[5 * w + 5], 7, "downslope should face West (O)");
        assert!(hill[5 * w + 5] > 0);
    }

    #[test]
    fn undo_float32_predictor_recovers_exact_floats() {
        let vals = [123.5_f32, 124.25, 130.0, 99.75, 250.5, 250.5, 10.0, 0.0];
        let w = 4usize;
        let h = 2usize;
        // Codificar como Adobe TN3 (planes MSB..LSB + delta horizontal)
        let mut encoded = vec![0u8; w * h * 4];
        for r in 0..h {
            let mut planar = vec![0u8; w * 4];
            for c in 0..w {
                let b = vals[r * w + c].to_le_bytes();
                planar[c] = b[3];
                planar[w + c] = b[2];
                planar[2 * w + c] = b[1];
                planar[3 * w + c] = b[0];
            }
            let st = r * w * 4;
            encoded[st] = planar[0];
            for i in 1..(w * 4) {
                encoded[st + i] = planar[i].wrapping_sub(planar[i - 1]);
            }
        }
        undo_float32_predictor(&mut encoded, w, h);
        for (i, &expected) in vals.iter().enumerate() {
            let got = f32::from_le_bytes(encoded[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn terreno_and_hidro_binary_roundtrip() {
        let tmp = std::env::temp_dir();
        let tp = tmp.join("test_terreno_roundtrip.tbin");
        let hp = tmp.join("test_hidro_roundtrip.hbin");

        let stats = vec![
            TerrenoPropStats {
                alt_min_m: 120,
                alt_med_m: 140,
                alt_max_m: 165,
                pend_media_x10: 85,
                pct_menor_15: 92,
                orient: 1,
                muestras: 18,
            },
            TerrenoPropStats::EMPTY,
        ];
        let pend = vec![0, 40, 120, 200];
        let hill = vec![0, 150, 180, 210];
        write_terreno_bin(&tp, &stats, 2, 2, [0.0, 0.0, 1000.0, 1000.0], &pend, &hill).unwrap();
        let (st2, r2) = read_terreno_bin(&tp, 2).unwrap();
        assert_eq!(st2, stats);
        let r2 = r2.unwrap();
        assert_eq!(r2.pend_u8, pend);
        assert_eq!(r2.hill_u8, hill);

        let lines = vec![vec![[0.0, 0.0], [100.0, 0.0], [200.0, 0.0]]];
        write_hidro_bin(&hp, &[42, NO_DIST_RIO], &lines).unwrap();
        let (d2, l2) = read_hidro_bin(&hp, 2).unwrap();
        assert_eq!(d2, vec![42, NO_DIST_RIO]);
        assert_eq!(l2, lines);

        let _ = fs::remove_file(&tp);
        let _ = fs::remove_file(&hp);
    }

    #[test]
    fn douglas_peucker_simplifies_collinear_points() {
        let pts = vec![[0.0, 0.0], [50.0, 0.5], [100.0, -0.4], [150.0, 0.0], [200.0, 80.0]];
        let simp = simplify_polyline(&pts, 5.0);
        assert_eq!(simp.len(), 3);
        assert_eq!(simp[0], [0.0, 0.0]);
        assert_eq!(simp[1], [150.0, 0.0]);
        assert_eq!(simp[2], [200.0, 80.0]);
    }

    #[test]
    fn terreno_filter_matches_expected() {
        let st = TerrenoPropStats {
            alt_min_m: 100,
            alt_med_m: 130,
            alt_max_m: 180,
            pend_media_x10: 120,
            pct_menor_15: 75,
            orient: 1, // N
            muestras: 10,
        };
        let mut flt = TerrenoFilterState::default();
        assert!(flt.matches_terreno(st));
        flt.pend_max_str = "10".into();
        flt.sync_parsed();
        assert!(!flt.matches_terreno(st));
        flt.pend_max_str = "15".into();
        flt.pct_plano_min = 70;
        flt.orient_mask = 1 << 1; // solo N
        flt.sync_parsed();
        assert!(flt.matches_terreno(st));
    }

    #[test]
    fn median_quickselect_exact() {
        let mut v = vec![30.0_f32, 10.0, 50.0, 20.0, 40.0];
        assert_eq!(median_f32(&mut v), 30.0);
    }
}
