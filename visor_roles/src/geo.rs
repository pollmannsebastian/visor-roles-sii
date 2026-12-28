use eframe::egui::{Pos2, Rect};
use std::f64::consts::PI;

pub const MERCATOR_R: f64 = 6_378_137.0;
pub const HALF_WORLD: f64 = PI * MERCATOR_R;
pub const WORLD_SIZE: f64 = 2.0 * HALF_WORLD;
pub const TILE_SIZE_PX: f64 = 256.0;

// Límites geográficos de Chile (continental + Chiloé + Tierra del Fuego) con margen costero.
// Evita descargar, decodificar o almacenar tiles fuera del país.
pub const CHILE_LON_MIN: f64 = -76.5;
pub const CHILE_LON_MAX: f64 = -66.0;
pub const CHILE_LAT_MIN: f64 = -56.5;
pub const CHILE_LAT_MAX: f64 = -17.0;

#[inline]
pub fn lonlat_to_mercator(lon: f64, lat: f64) -> (f64, f64) {
    let clamped_lat = lat.clamp(-85.05112878, 85.05112878);
    let mx = lon.to_radians() * MERCATOR_R;
    let my = ((PI * 0.25 + clamped_lat.to_radians() * 0.5).tan().ln()) * MERCATOR_R;
    (mx, my)
}

#[inline]
pub fn chile_mercator_bounds() -> (f64, f64, f64, f64) {
    let (min_x, min_y) = lonlat_to_mercator(CHILE_LON_MIN, CHILE_LAT_MIN);
    let (max_x, max_y) = lonlat_to_mercator(CHILE_LON_MAX, CHILE_LAT_MAX);
    (min_x, min_y, max_x, max_y)
}

#[inline]
pub fn mercator_to_lonlat(mx: f64, my: f64) -> (f64, f64) {
    let lon = (mx / MERCATOR_R).to_degrees();
    let lat = (2.0 * (my / MERCATOR_R).exp().atan() - PI * 0.5).to_degrees();
    (lon, lat)
}

#[derive(Clone, Copy, Debug)]
pub struct Camera {
    /// Centro en metros Web Mercator relativos a (origin_mx, origin_my)
    pub mx: f64,
    pub my: f64,
    /// Nivel de zoom tipo slippy map (4.0 ..= 20.5)
    pub zoom: f64,
}

impl Camera {
    pub fn new(mx: f64, my: f64, zoom: f64) -> Self {
        Self { mx, my, zoom }
    }

    #[inline]
    pub fn px_per_meter(&self) -> f64 {
        (TILE_SIZE_PX * 2.0_f64.powf(self.zoom)) / WORLD_SIZE
    }

    #[inline]
    pub fn meters_per_px(&self) -> f64 {
        WORLD_SIZE / (TILE_SIZE_PX * 2.0_f64.powf(self.zoom))
    }

    #[inline]
    pub fn world_to_screen(&self, rel_mx: f64, rel_my: f64, rect: Rect) -> Pos2 {
        let ppm = self.px_per_meter();
        let c = rect.center();
        Pos2::new(
            c.x + ((rel_mx - self.mx) * ppm) as f32,
            c.y - ((rel_my - self.my) * ppm) as f32,
        )
    }

    #[inline]
    pub fn screen_to_world(&self, pos: Pos2, rect: Rect) -> (f64, f64) {
        let mpp = self.meters_per_px();
        let c = rect.center();
        let mx = self.mx + (pos.x - c.x) as f64 * mpp;
        let my = self.my - (pos.y - c.y) as f64 * mpp;
        (mx, my)
    }

    /// Rectángulo visible en coordenadas relativas (min_x, min_y, max_x, max_y).
    pub fn visible_bounds(&self, rect: Rect) -> (f64, f64, f64, f64) {
        let (x0, y1) = self.screen_to_world(rect.left_top(), rect);
        let (x1, y0) = self.screen_to_world(rect.right_bottom(), rect);
        (x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
    }

    /// Ajusta la cámara para encuadrar una caja en metros relativos con un margen.
    pub fn fit_bounds(&mut self, min_x: f32, min_y: f32, max_x: f32, max_y: f32, rect: Rect, padding: f32) {
        self.mx = 0.5 * (min_x as f64 + max_x as f64);
        self.my = 0.5 * (min_y as f64 + max_y as f64);
        let w = (max_x - min_x).max(20.0) as f64;
        let h = (max_y - min_y).max(20.0) as f64;
        let avail_w = (rect.width() * (1.0 - padding)).max(64.0) as f64;
        let avail_h = (rect.height() * (1.0 - padding)).max(64.0) as f64;
        let ppm = (avail_w / w).min(avail_h / h);
        let zoom = (ppm * WORLD_SIZE / TILE_SIZE_PX).log2();
        self.zoom = zoom.clamp(5.0, 19.5);
    }

    /// Mantiene el centro de la cámara acotado al territorio de Chile.
    #[inline]
    pub fn clamp_to_chile(&mut self, origin_mx: f64, origin_my: f64) {
        let (min_x, min_y, max_x, max_y) = chile_mercator_bounds();
        self.mx = self.mx.clamp(min_x - origin_mx, max_x - origin_mx);
        self.my = self.my.clamp(min_y - origin_my, max_y - origin_my);
        self.zoom = self.zoom.clamp(5.0, 20.5);
    }
}

/// Rango de tiles Web Mercator (x, y) visibles para un nivel de zoom entero `z`.
#[inline]
pub fn tile_bounds_rel(z: u8, x: u32, y: u32, origin_mx: f64, origin_my: f64) -> (f64, f64, f64, f64) {
    let n = (1u64 << z) as f64;
    let tile_m = WORLD_SIZE / n;
    let min_x = (-HALF_WORLD + x as f64 * tile_m) - origin_mx;
    let max_x = min_x + tile_m;
    let max_y = (HALF_WORLD - y as f64 * tile_m) - origin_my;
    let min_y = max_y - tile_m;
    (min_x, min_y, max_x, max_y)
}

#[inline]
pub fn world_abs_to_tile_xy(z: u8, abs_mx: f64, abs_my: f64) -> (i64, i64) {
    let n = (1u64 << z) as f64;
    let fx = ((abs_mx + HALF_WORLD) / WORLD_SIZE) * n;
    let fy = ((HALF_WORLD - abs_my) / WORLD_SIZE) * n;
    (fx.floor() as i64, fy.floor() as i64)
}
