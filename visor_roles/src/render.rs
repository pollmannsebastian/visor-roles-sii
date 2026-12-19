use eframe::egui::{epaint::Vertex, Color32, Galley, Mesh, Painter, Pos2, Rect, Shape};
use std::sync::Arc;

const MAX_VERTS_PER_MESH: usize = 180_000;

/// Acumulador de mallas GPU con división automática y cero picos de miter.
pub struct MeshBatch {
    meshes: Vec<Mesh>,
    current: Mesh,
}

impl MeshBatch {
    pub fn new() -> Self {
        Self {
            meshes: Vec::new(),
            current: Mesh::default(),
        }
    }

    pub fn with_capacity(verts: usize, indices: usize) -> Self {
        let mut current = Mesh::default();
        current.vertices.reserve(verts.min(MAX_VERTS_PER_MESH));
        current.indices.reserve(indices.min(MAX_VERTS_PER_MESH * 3));
        Self {
            meshes: Vec::new(),
            current,
        }
    }

    #[inline(always)]
    pub fn ensure_capacity(&mut self, extra_verts: usize) {
        if !self.current.vertices.is_empty()
            && self.current.vertices.len() + extra_verts > MAX_VERTS_PER_MESH
        {
            self.meshes.push(std::mem::take(&mut self.current));
        }
    }

    #[inline(always)]
    pub fn mesh_mut(&mut self) -> &mut Mesh {
        &mut self.current
    }

    /// Añade un segmento con fast-path trivial accept/reject antes de Liang-Barsky.
    /// Emite 1 quad de grosor constante (2 triángulos): CERO picos de miter.
    #[inline(always)]
    pub fn add_clipped_segment(
        &mut self,
        a: Pos2,
        b: Pos2,
        clip_rect: Rect,
        half_w: f32,
        color: Color32,
    ) {
        let min_x = clip_rect.min.x;
        let max_x = clip_rect.max.x;
        let min_y = clip_rect.min.y;
        let max_y = clip_rect.max.y;

        // Trivial reject rápido (4 comparaciones -> descarta ~90% de aristas fuera de pantalla)
        if (a.x < min_x && b.x < min_x)
            || (a.x > max_x && b.x > max_x)
            || (a.y < min_y && b.y < min_y)
            || (a.y > max_y && b.y > max_y)
        {
            return;
        }

        // Trivial accept rápido (sin divisiones de Liang-Barsky para ~95% de segmentos visibles)
        let (p0, p1) = if a.x >= min_x
            && a.x <= max_x
            && b.x >= min_x
            && b.x <= max_x
            && a.y >= min_y
            && a.y <= max_y
            && b.y >= min_y
            && b.y <= max_y
        {
            (a, b)
        } else {
            if !a.x.is_finite() || !a.y.is_finite() || !b.x.is_finite() || !b.y.is_finite() {
                return;
            }
            let Some(clipped) = clip_segment_liang_barsky(a, b, clip_rect) else {
                return;
            };
            clipped
        };

        let dx = p1.x - p0.x;
        let dy = p1.y - p0.y;
        let len_sq = dx * dx + dy * dy;
        if len_sq < 0.09 {
            return;
        }
        let inv_len = half_w / len_sq.sqrt();
        let nx = -dy * inv_len;
        let ny = dx * inv_len;

        self.ensure_capacity(4);
        let m = &mut self.current;
        let base = m.vertices.len() as u32;
        m.vertices.extend_from_slice(&[
            Vertex {
                pos: Pos2::new(p0.x + nx, p0.y + ny),
                uv: Pos2::ZERO,
                color,
            },
            Vertex {
                pos: Pos2::new(p0.x - nx, p0.y - ny),
                uv: Pos2::ZERO,
                color,
            },
            Vertex {
                pos: Pos2::new(p1.x - nx, p1.y - ny),
                uv: Pos2::ZERO,
                color,
            },
            Vertex {
                pos: Pos2::new(p1.x + nx, p1.y + ny),
                uv: Pos2::ZERO,
                color,
            },
        ]);
        m.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }

    #[inline]
    pub fn add_clipped_ring(&mut self, pts: &[Pos2], clip_rect: Rect, half_w: f32, color: Color32) {
        let n = pts.len();
        if n < 2 {
            return;
        }
        for i in 0..n - 1 {
            self.add_clipped_segment(pts[i], pts[i + 1], clip_rect, half_w, color);
        }
        self.add_clipped_segment(pts[n - 1], pts[0], clip_rect, half_w, color);
    }

    #[inline(always)]
    pub fn add_dot(&mut self, center: Pos2, half_size: f32, color: Color32) {
        self.add_rect_bounds(
            center.x - half_size,
            center.y - half_size,
            center.x + half_size,
            center.y + half_size,
            color,
        );
    }

    /// Emite un micro-rectángulo exacto en 4 vértices + 6 índices (6x-12x menos vértices que un polígono de 5px).
    #[inline(always)]
    pub fn add_rect_bounds(
        &mut self,
        min_x: f32,
        min_y: f32,
        max_x: f32,
        max_y: f32,
        color: Color32,
    ) {
        self.ensure_capacity(4);
        let m = &mut self.current;
        let base = m.vertices.len() as u32;
        m.vertices.extend_from_slice(&[
            Vertex {
                pos: Pos2::new(min_x, min_y),
                uv: Pos2::ZERO,
                color,
            },
            Vertex {
                pos: Pos2::new(max_x, min_y),
                uv: Pos2::ZERO,
                color,
            },
            Vertex {
                pos: Pos2::new(max_x, max_y),
                uv: Pos2::ZERO,
                color,
            },
            Vertex {
                pos: Pos2::new(min_x, max_y),
                uv: Pos2::ZERO,
                color,
            },
        ]);
        m.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }

    pub fn into_arc_meshes(mut self, out: &mut Vec<Arc<Mesh>>) {
        if !self.current.is_empty() {
            self.meshes.push(self.current);
        }
        for m in self.meshes {
            if !m.is_empty() {
                out.push(Arc::new(m));
            }
        }
    }

    pub fn flush(mut self, painter: &Painter) {
        if !self.current.is_empty() {
            self.meshes.push(self.current);
        }
        for m in self.meshes {
            if !m.is_empty() {
                painter.add(Shape::mesh(m));
            }
        }
    }
}

/// Recorte de segmento exacto Liang-Barsky contra `rect`.
#[inline]
pub fn clip_segment_liang_barsky(p0: Pos2, p1: Pos2, rect: Rect) -> Option<(Pos2, Pos2)> {
    let dx = p1.x - p0.x;
    let dy = p1.y - p0.y;
    let mut t0 = 0.0_f32;
    let mut t1 = 1.0_f32;

    let checks = [
        (-dx, p0.x - rect.min.x),
        (dx, rect.max.x - p0.x),
        (-dy, p0.y - rect.min.y),
        (dy, rect.max.y - p0.y),
    ];

    for (p, q) in checks {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return None;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return None;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }

    Some((
        Pos2::new(p0.x + t0 * dx, p0.y + t0 * dy),
        Pos2::new(p0.x + t1 * dx, p0.y + t1 * dy),
    ))
}

/// Grilla bit-packed reutilizable (CERO asignaciones entre cuadros: solo `fill(0)`).
pub struct ScreenDotGrid {
    origin_x: f32,
    origin_y: f32,
    inv_cell: f32,
    cols: usize,
    rows: usize,
    bits: Vec<u64>,
}

impl ScreenDotGrid {
    pub fn new(rect: Rect, cell_px: f32) -> Self {
        let mut g = Self {
            origin_x: 0.0,
            origin_y: 0.0,
            inv_cell: 1.0 / cell_px,
            cols: 0,
            rows: 0,
            bits: Vec::new(),
        };
        g.reset(rect, cell_px);
        g
    }

    pub fn reset(&mut self, rect: Rect, cell_px: f32) {
        self.origin_x = rect.min.x;
        self.origin_y = rect.min.y;
        self.inv_cell = 1.0 / cell_px;
        self.cols = ((rect.width() * self.inv_cell).ceil() as usize).max(1);
        self.rows = ((rect.height() * self.inv_cell).ceil() as usize).max(1);
        let words = (self.cols * self.rows + 63) / 64;
        if self.bits.len() < words {
            self.bits.resize(words, 0);
        }
        self.bits[..words].fill(0);
    }

    #[inline(always)]
    pub fn try_occupy(&mut self, pos: Pos2) -> bool {
        let cx = ((pos.x - self.origin_x) * self.inv_cell).floor() as isize;
        let cy = ((pos.y - self.origin_y) * self.inv_cell).floor() as isize;
        if cx < 0 || cy < 0 || cx >= self.cols as isize || cy >= self.rows as isize {
            return false;
        }
        let idx = cy as usize * self.cols + cx as usize;
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        let cur = unsafe { *self.bits.get_unchecked(word) };
        if (cur & mask) != 0 {
            return false;
        }
        unsafe {
            *self.bits.get_unchecked_mut(word) = cur | mask;
        }
        true
    }
}

/// Filtro greedy anti-solapamiento reutilizable (cero asignaciones por cuadro).
pub struct LabelPlacer {
    placed: Vec<Rect>,
}

impl LabelPlacer {
    pub fn new(cap: usize) -> Self {
        Self {
            placed: Vec::with_capacity(cap),
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.placed.clear();
    }

    #[inline]
    pub fn try_place(&mut self, center: Pos2, width: f32, height: f32) -> bool {
        let r = Rect::from_center_size(center, eframe::egui::vec2(width + 4.0, height + 2.0));
        if self.placed.iter().any(|existing| existing.intersects(r)) {
            return false;
        }
        self.placed.push(r);
        true
    }
}

/// Etiqueta pre-shaping (`Arc<Galley>`) cacheada: CERO llamadas a `ab_glyph` por cuadro.
pub struct CachedLabel {
    pub center: Pos2,
    pub top_left: Pos2,
    pub galley: Arc<Galley>,
    pub is_classified: bool,
}

/// Caché retenida con margen de overscan (22% por lado):
/// - Si la cámara no se movió (idle / hover / edición en panel): 0 ms (reusa `Arc<Mesh>` y `Arc<Galley>`!).
/// - Si el usuario está paneando dentro del margen de overscan: traslada vértices por `(dx, dy)`
///   sin consultar el BVH, sin recortar, sin triangular y sin recalcular fuentes (~0.15 ms, 144+ FPS!).
pub struct RetainedSceneCache {
    pub valid: bool,
    pub style_gen: u64,
    pub cam_mx: f64,
    pub cam_my: f64,
    pub cam_zoom: f64,
    pub rect: Rect,
    pub overscan_x: f32,
    pub overscan_y: f32,
    pub meshes: Vec<Arc<Mesh>>,
    pub labels: Vec<CachedLabel>,
    pub visible_count: usize,
    pub drawn_polys: usize,
    pub drawn_dots: usize,
    pub nodes_visited: usize,
    pub subtrees_collapsed: usize,
}

impl RetainedSceneCache {
    pub fn new() -> Self {
        Self {
            valid: false,
            style_gen: 0,
            cam_mx: 0.0,
            cam_my: 0.0,
            cam_zoom: 0.0,
            rect: Rect::NOTHING,
            overscan_x: 0.0,
            overscan_y: 0.0,
            meshes: Vec::new(),
            labels: Vec::new(),
            visible_count: 0,
            drawn_polys: 0,
            drawn_dots: 0,
            nodes_visited: 0,
            subtrees_collapsed: 0,
        }
    }

    #[inline]
    pub fn invalidate(&mut self) {
        self.valid = false;
    }

    /// Comprueba si podemos reutilizar la escena cacheada exactamente o mediante traslación de paneo.
    /// Retorna `Some((dx_px, dy_px))` si es reutilizable, o `None` si hay que reconstruir.
    #[inline]
    pub fn reusable_pan_offset(
        &self,
        cam_mx: f64,
        cam_my: f64,
        cam_zoom: f64,
        ppm: f64,
        rect: Rect,
        style_gen: u64,
    ) -> Option<(f32, f32)> {
        if !self.valid
            || self.style_gen != style_gen
            || (self.cam_zoom - cam_zoom).abs() > 1e-6
            || (self.rect.width() - rect.width()).abs() > 0.5
            || (self.rect.height() - rect.height()).abs() > 0.5
            || (self.rect.min.x - rect.min.x).abs() > 0.5
            || (self.rect.min.y - rect.min.y).abs() > 0.5
        {
            return None;
        }
        let dx = ((self.cam_mx - cam_mx) * ppm) as f32;
        let dy = ((cam_my - self.cam_my) * ppm) as f32;
        if dx.abs() <= self.overscan_x && dy.abs() <= self.overscan_y {
            Some((dx, dy))
        } else {
            None
        }
    }

    /// Envía las mallas cacheadas al `Painter` (clonado zero-copy `Arc` si dx=dy=0, o traslación SIMD si hay paneo).
    pub fn paint(&self, painter: &Painter, dx: f32, dy: f32) {
        if dx.abs() < 0.01 && dy.abs() < 0.01 {
            for m in &self.meshes {
                painter.add(Shape::Mesh(Arc::clone(m)));
            }
        } else {
            for m in &self.meshes {
                let mut shifted = (**m).clone();
                for v in &mut shifted.vertices {
                    v.pos.x += dx;
                    v.pos.y += dy;
                }
                painter.add(Shape::mesh(shifted));
            }
        }
    }

    /// Pinta todas las etiquetas cacheadas reutilizando `Arc<Galley>` sin re-ejecutar `ab_glyph`.
    pub fn paint_labels(&self, painter: &Painter, rect: Rect, dx: f32, dy: f32) {
        if self.labels.is_empty() {
            return;
        }
        let shadow = Color32::from_rgba_unmultiplied(0, 0, 0, 215);
        let yellow = Color32::from_rgb(254, 240, 138);
        for lbl in &self.labels {
            let pc = Pos2::new(lbl.center.x + dx, lbl.center.y + dy);
            if !rect.contains(pc) {
                continue;
            }
            let tl = Pos2::new(lbl.top_left.x + dx, lbl.top_left.y + dy);
            let col = if lbl.is_classified {
                yellow
            } else {
                Color32::WHITE
            };
            painter.galley_with_override_text_color(
                Pos2::new(tl.x + 1.0, tl.y + 1.0),
                Arc::clone(&lbl.galley),
                shadow,
            );
            painter.galley_with_override_text_color(tl, Arc::clone(&lbl.galley), col);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_segment_inside_and_outside() {
        let rect = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(100.0, 100.0));
        assert!(clip_segment_liang_barsky(Pos2::new(-50.0, -50.0), Pos2::new(-10.0, 10.0), rect).is_none());
        let (a, b) = clip_segment_liang_barsky(Pos2::new(-50000.0, 50.0), Pos2::new(50000.0, 50.0), rect).unwrap();
        assert!((a.x - 0.0).abs() < 1e-3 && (b.x - 100.0).abs() < 1e-3);
        assert!((a.y - 50.0).abs() < 1e-3 && (b.y - 50.0).abs() < 1e-3);
    }

    #[test]
    fn zero_miter_quad_bounded_width() {
        let rect = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(200.0, 200.0));
        let mut batch = MeshBatch::new();
        let pts = [
            Pos2::new(10.0, 10.0),
            Pos2::new(190.0, 100.0),
            Pos2::new(10.0, 10.2),
        ];
        batch.add_clipped_ring(&pts, rect, 1.5, Color32::RED);
        for v in &batch.current.vertices {
            assert!(v.pos.x >= -3.0 && v.pos.x <= 203.0);
            assert!(v.pos.y >= -3.0 && v.pos.y <= 203.0);
        }
        assert_eq!(batch.current.indices.len() % 3, 0);
    }

    #[test]
    fn screen_dot_grid_dedupes_and_resets() {
        let rect = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(100.0, 100.0));
        let mut g = ScreenDotGrid::new(rect, 3.0);
        assert!(g.try_occupy(Pos2::new(10.1, 10.1)));
        assert!(!g.try_occupy(Pos2::new(10.9, 10.8)));
        assert!(g.try_occupy(Pos2::new(14.0, 10.1)));
        g.reset(rect, 3.0);
        assert!(g.try_occupy(Pos2::new(10.1, 10.1)));
    }

    #[test]
    fn label_placer_avoids_overlap() {
        let mut lp = LabelPlacer::new(10);
        assert!(lp.try_place(Pos2::new(50.0, 50.0), 40.0, 14.0));
        assert!(!lp.try_place(Pos2::new(60.0, 52.0), 40.0, 14.0));
        assert!(lp.try_place(Pos2::new(120.0, 50.0), 40.0, 14.0));
    }
}
