//! Interactive ownership graph canvas (`egui::Painter`) in Dark Slate Técnico style.
//!
//! - Static by default: dragging a node moves ONLY that node (zero ripple on neighbors).
//! - Full company/partner names wrapped inside dynamically sized node cards.
//! - Outward-only radial expansion on double-click (never collapses back toward the center).
//! - Crisp single-click opens the floating detail HUD reliably (4 px drag threshold).
//! - Optional force relaxation toggle (OFF by default).

use crate::portal_empresas::graph_index::GraphIndex;
use crate::portal_empresas::models::{tier_color, tramo_ventas_short};
use crate::portal_empresas::theme;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind,
    Vec2,
};
use std::collections::{HashMap, HashSet};

const NODE_WORLD_W: f32 = 240.0;
const NODE_INNER_PAD_X: f32 = 10.0;
const NODE_DEFAULT_HALF_H: f32 = 34.0;
const DRAG_THRESHOLD_PX: f32 = 4.0;
const MAX_EXPAND_PER_SIDE: usize = 18;

/// Bit alto que distingue nodos virtuales (personas naturales / entidades locales)
/// de los índices reales `0..index.len()` de `portal_chile_graph.bin`.
pub const CUSTOM_NODE_BIT: u32 = 0x8000_0000;

#[inline]
pub fn is_custom_node(id: u32) -> bool {
    (id & CUSTOM_NODE_BIT) != 0
}

#[inline]
pub fn custom_node_id(rut_num: u32) -> u32 {
    CUSTOM_NODE_BIT | (rut_num & 0x7FFF_FFFF)
}

#[inline]
pub fn custom_node_rut(id: u32) -> u32 {
    id & 0x7FFF_FFFF
}

#[derive(Debug, Clone)]
pub struct CustomNodeMeta {
    pub display_name: String,
    pub rut_fmt: String,
    pub prop_count: usize,
}

#[derive(Debug, Clone)]
pub struct CanvasNode {
    pub pos: Vec2,
    pub vel: Vec2,
    pub half_size: Vec2,
    pub pinned: bool,
    pub is_root: bool,
    pub expanded_in: bool,
    pub expanded_out: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct CanvasEdge {
    pub from: u32,
    pub to: u32,
    pub pct: Option<f32>,
    pub is_manual: bool,
}

#[derive(Default)]
pub struct CanvasAction {
    pub selected: Option<u32>,
    pub expand_both: Option<u32>,
    pub request_fit: bool,
    pub request_clear: bool,
    pub quick_hub: Option<u32>,
}

pub struct NodeGraphCanvas {
    pub nodes: HashMap<u32, CanvasNode>,
    pub edges: Vec<CanvasEdge>,
    edge_set: HashSet<(u32, u32)>,
    pub custom_meta: HashMap<u32, CustomNodeMeta>,
    /// Adyacencia de vínculos manuales: node_id -> Vec<(otro_node_id, pct, otro_es_socio)>
    custom_adj: HashMap<u32, Vec<(u32, Option<f32>, bool)>>,
    pub camera_center: Vec2,
    pub zoom: f32,
    pub selected_node: Option<u32>,
    dragging_node: Option<u32>,
    drag_accum: f32,
    drag_active: bool,
    pub physics_enabled: bool,
    physics_energy: f32,
    pending_fit: bool,
    node_order_buf: Vec<u32>,
}

impl Default for NodeGraphCanvas {
    fn default() -> Self {
        Self {
            nodes: HashMap::new(),
            edges: Vec::new(),
            edge_set: HashSet::new(),
            custom_meta: HashMap::new(),
            custom_adj: HashMap::new(),
            camera_center: Vec2::ZERO,
            zoom: 1.0,
            selected_node: None,
            dragging_node: None,
            drag_accum: 0.0,
            drag_active: false,
            physics_enabled: false, // Static nodes by default!
            physics_energy: 0.0,
            pending_fit: false,
            node_order_buf: Vec::new(),
        }
    }
}

/// Deterministic estimate of a node's world-space half-size based on its full name length.
fn estimate_half_size(name: &str) -> Vec2 {
    let chars_per_line = 26usize;
    let mut lines = 1usize;
    let mut col = 0usize;
    for word in name.split_whitespace() {
        let wl = word.chars().count();
        if col == 0 {
            if wl > chars_per_line {
                lines += (wl - 1) / chars_per_line;
                col = ((wl - 1) % chars_per_line) + 1;
            } else {
                col = wl;
            }
        } else if col + 1 + wl > chars_per_line {
            lines += 1;
            if wl > chars_per_line {
                lines += (wl - 1) / chars_per_line;
                col = ((wl - 1) % chars_per_line) + 1;
            } else {
                col = wl;
            }
        } else {
            col += 1 + wl;
        }
    }
    let lines = lines.clamp(1, 5) as f32;
    let text_h = lines * 14.5;
    let total_h = (text_h + 30.0).max(NODE_DEFAULT_HALF_H * 2.0);
    Vec2::new(NODE_WORLD_W * 0.5, total_h * 0.5)
}

impl NodeGraphCanvas {
    pub fn clear(&mut self) {
        self.nodes.clear();
        self.edges.clear();
        self.edge_set.clear();
        self.selected_node = None;
        self.dragging_node = None;
        self.drag_accum = 0.0;
        self.drag_active = false;
        self.camera_center = Vec2::ZERO;
        self.zoom = 1.0;
        self.physics_energy = 0.0;
    }

    pub fn request_fit(&mut self) {
        self.pending_fit = true;
    }

    pub fn sync_custom_graph(
        &mut self,
        meta: HashMap<u32, CustomNodeMeta>,
        resolved_edges: &[(u32, u32, Option<f32>)], // (sociedad_node_id, socio_node_id, pct)
    ) {
        self.custom_meta = meta;
        self.custom_adj.clear();
        for &(soc, socio, pct) in resolved_edges {
            if soc == socio {
                continue;
            }
            self.custom_adj.entry(soc).or_default().push((socio, pct, true));
            self.custom_adj.entry(socio).or_default().push((soc, pct, false));
        }

        // Quitar aristas manuales obsoletas (p. ej. si el usuario eliminó un vínculo)
        let mut live_manual: HashSet<(u32, u32)> = HashSet::with_capacity(resolved_edges.len());
        for &(soc, socio, _) in resolved_edges {
            live_manual.insert((socio, soc));
        }
        self.edges.retain(|e| {
            if e.is_manual && !live_manual.contains(&(e.from, e.to)) {
                self.edge_set.remove(&(e.from, e.to));
                false
            } else {
                true
            }
        });

        // Sincronizar aristas manuales entre nodos ya visibles en el canvas
        for &(soc, socio, pct) in resolved_edges {
            if self.nodes.contains_key(&soc) && self.nodes.contains_key(&socio) {
                self.add_edge_inner(socio, soc, pct, true);
            }
        }
    }

    fn node_display_name(&self, index: &GraphIndex, node_id: u32) -> String {
        if is_custom_node(node_id) {
            if let Some(m) = self.custom_meta.get(&node_id) {
                if !m.display_name.trim().is_empty() {
                    return m.display_name.clone();
                }
                return format!("RUT {}", m.rut_fmt);
            }
            return format!("RUT {}", custom_node_rut(node_id));
        }
        index.display_name(node_id).to_string()
    }

    fn node_total_degree(&self, index: &GraphIndex, node_id: u32) -> usize {
        let manual = self.custom_adj.get(&node_id).map_or(0, |v| v.len());
        if is_custom_node(node_id) {
            manual
        } else {
            index.degree(node_id) + manual
        }
    }

    /// Add or focus a company/partner OR virtual persona node. If `reset`, clears the previous graph first.
    pub fn focus_or_add(&mut self, index: &GraphIndex, node_id: u32, reset: bool) {
        if reset {
            self.clear();
        }
        if let Some(existing) = self.nodes.get(&node_id) {
            self.camera_center = existing.pos;
            self.selected_node = Some(node_id);
            self.sync_edges_for_node(index, node_id);
            return;
        }

        let name = self.node_display_name(index, node_id);
        let hs = estimate_half_size(&name);
        let pos = if self.nodes.is_empty() {
            Vec2::ZERO
        } else {
            // Place near current camera center avoiding overlap with existing cards
            let base = self.camera_center;
            self.push_outward_from_overlaps(base, hs, Vec2::new(1.0, 0.0), None)
        };

        self.nodes.insert(
            node_id,
            CanvasNode {
                pos,
                vel: Vec2::ZERO,
                half_size: hs,
                pinned: true,
                is_root: reset || self.nodes.is_empty(),
                expanded_in: false,
                expanded_out: false,
            },
        );
        self.selected_node = Some(node_id);

        self.sync_edges_for_node(index, node_id);
        if reset {
            self.expand_node(index, node_id, true, true, 12);
            self.pending_fit = true;
        }
    }

    /// Expand incoming (socios) and/or outgoing (participaciones) connections OUTWARD
    /// from the visible graph center so new nodes never overlap or move toward the middle.
    pub fn expand_node(
        &mut self,
        index: &GraphIndex,
        node_id: u32,
        include_socios: bool,
        include_participaciones: bool,
        max_per_side: usize,
    ) -> usize {
        let Some(parent_pos) = self.nodes.get(&node_id).map(|n| n.pos) else {
            return 0;
        };
        let max_side = max_per_side.max(1).min(MAX_EXPAND_PER_SIDE);

        // Compute outward anchor from visible neighbors (fallback: other nodes in graph)
        let mut anchor_sum = Vec2::ZERO;
        let mut anchor_cnt = 0usize;
        for edge in &self.edges {
            if edge.from == node_id {
                if let Some(n) = self.nodes.get(&edge.to) {
                    anchor_sum += n.pos;
                    anchor_cnt += 1;
                }
            } else if edge.to == node_id {
                if let Some(n) = self.nodes.get(&edge.from) {
                    anchor_sum += n.pos;
                    anchor_cnt += 1;
                }
            }
        }
        if anchor_cnt == 0 && self.nodes.len() > 1 {
            for (&id, n) in &self.nodes {
                if id != node_id {
                    anchor_sum += n.pos;
                    anchor_cnt += 1;
                }
            }
        }

        let has_outward_anchor = anchor_cnt > 0;
        let outward_dir = if has_outward_anchor {
            let delta = parent_pos - (anchor_sum / anchor_cnt as f32);
            if delta.length_sq() > 1.0 {
                delta.normalized()
            } else {
                Vec2::new(1.0, 0.0)
            }
        } else {
            Vec2::new(0.0, -1.0)
        };
        let outward_angle = outward_dir.y.atan2(outward_dir.x);

        let mut socios: Vec<(u32, Option<f32>, bool)> = if include_socios {
            let mut v: Vec<(u32, Option<f32>, bool)> = if is_custom_node(node_id) {
                Vec::new()
            } else {
                index.socios(node_id).map(|(id, p)| (id, p, false)).collect()
            };
            if let Some(manual) = self.custom_adj.get(&node_id) {
                for &(other, pct, is_socio) in manual {
                    if is_socio && !v.iter().any(|x| x.0 == other) {
                        v.push((other, pct, true));
                    }
                }
            }
            v.sort_unstable_by(|a, b| {
                b.1.unwrap_or(-1.0)
                    .partial_cmp(&a.1.unwrap_or(-1.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            v.truncate(max_side);
            v
        } else {
            Vec::new()
        };

        let mut parts: Vec<(u32, Option<f32>, bool)> = if include_participaciones {
            let mut v: Vec<(u32, Option<f32>, bool)> = if is_custom_node(node_id) {
                Vec::new()
            } else {
                index
                    .participaciones(node_id)
                    .map(|(id, p)| (id, p, false))
                    .collect()
            };
            if let Some(manual) = self.custom_adj.get(&node_id) {
                for &(other, pct, is_socio) in manual {
                    if !is_socio && !v.iter().any(|x| x.0 == other) {
                        v.push((other, pct, true));
                    }
                }
            }
            v.sort_unstable_by(|a, b| {
                b.1.unwrap_or(-1.0)
                    .partial_cmp(&a.1.unwrap_or(-1.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            v.truncate(max_side);
            v
        } else {
            Vec::new()
        };

        let mut added = 0usize;

        if !has_outward_anchor {
            // Root node with no visible neighbors yet: socios ABOVE, participaciones BELOW
            added += self.place_fan(
                index,
                node_id,
                parent_pos,
                -std::f32::consts::FRAC_PI_2,
                std::f32::consts::PI * 0.85,
                &socios,
                true,
            );
            added += self.place_fan(
                index,
                node_id,
                parent_pos,
                std::f32::consts::FRAC_PI_2,
                std::f32::consts::PI * 0.85,
                &parts,
                false,
            );
        } else {
            // Already connected node: fan ALL new neighbors cleanly OUTWARD along `outward_angle`
            let mut combined: Vec<(u32, Option<f32>, bool, bool)> = Vec::with_capacity(socios.len() + parts.len());
            for (sid, pct, is_man) in socios.drain(..) {
                combined.push((sid, pct, true, is_man));
            }
            for (pid, pct, is_man) in parts.drain(..) {
                combined.push((pid, pct, false, is_man));
            }

            let mut new_indices = Vec::new();
            for (i, &(nid, pct, is_socio, is_man)) in combined.iter().enumerate() {
                if is_socio {
                    self.add_edge_inner(nid, node_id, pct, is_man);
                } else {
                    self.add_edge_inner(node_id, nid, pct, is_man);
                }
                if !self.nodes.contains_key(&nid) {
                    new_indices.push(i);
                } else {
                    self.sync_edges_for_node(index, nid);
                }
            }

            let per_ring = 6usize;
            let total_new = new_indices.len();
            for (k, &ci) in new_indices.iter().enumerate() {
                let (nid, _pct, _is_socio, _is_man) = combined[ci];
                let ring = k / per_ring;
                let idx_in_ring = k % per_ring;
                let count_in_ring = (total_new - ring * per_ring).min(per_ring);
                let spread = (0.42 * count_in_ring as f32).min(std::f32::consts::PI * 0.92);
                let t = if count_in_ring <= 1 {
                    0.0
                } else {
                    (idx_in_ring as f32 / (count_in_ring - 1) as f32) - 0.5
                };
                let angle = outward_angle + t * spread;
                let dir = Vec2::new(angle.cos(), angle.sin());
                let radius = 320.0 + ring as f32 * 170.0;
                let hs = estimate_half_size(&self.node_display_name(index, nid));
                let candidate = parent_pos + dir * radius;
                let final_pos = self.push_outward_from_overlaps(candidate, hs, dir, Some(node_id));

                self.nodes.insert(
                    nid,
                    CanvasNode {
                        pos: final_pos,
                        vel: Vec2::ZERO,
                        half_size: hs,
                        pinned: true,
                        is_root: false,
                        expanded_in: false,
                        expanded_out: false,
                    },
                );
                self.sync_edges_for_node(index, nid);
                added += 1;
            }
        }

        if let Some(n) = self.nodes.get_mut(&node_id) {
            if include_socios {
                n.expanded_in = true;
            }
            if include_participaciones {
                n.expanded_out = true;
            }
        }

        if added > 0 && self.physics_enabled {
            self.physics_energy = 1.0;
        }
        added
    }

    fn place_fan(
        &mut self,
        index: &GraphIndex,
        parent_id: u32,
        parent_pos: Vec2,
        center_angle: f32,
        max_spread: f32,
        items: &[(u32, Option<f32>, bool)],
        is_socio: bool,
    ) -> usize {
        let mut added = 0usize;
        let mut new_items = Vec::new();
        for &(nid, pct, is_man) in items {
            if is_socio {
                self.add_edge_inner(nid, parent_id, pct, is_man);
            } else {
                self.add_edge_inner(parent_id, nid, pct, is_man);
            }
            if !self.nodes.contains_key(&nid) {
                new_items.push(nid);
            } else {
                self.sync_edges_for_node(index, nid);
            }
        }

        let per_ring = 5usize;
        let total = new_items.len();
        for (k, &nid) in new_items.iter().enumerate() {
            let ring = k / per_ring;
            let idx_in_ring = k % per_ring;
            let count_in_ring = (total - ring * per_ring).min(per_ring);
            let spread = max_spread.min(0.48 * count_in_ring as f32);
            let t = if count_in_ring <= 1 {
                0.0
            } else {
                (idx_in_ring as f32 / (count_in_ring - 1) as f32) - 0.5
            };
            let angle = center_angle + t * spread;
            let dir = Vec2::new(angle.cos(), angle.sin());
            let radius = 300.0 + ring as f32 * 165.0;
            let hs = estimate_half_size(&self.node_display_name(index, nid));
            let candidate = parent_pos + dir * radius;
            let final_pos = self.push_outward_from_overlaps(candidate, hs, dir, Some(parent_id));

            self.nodes.insert(
                nid,
                CanvasNode {
                    pos: final_pos,
                    vel: Vec2::ZERO,
                    half_size: hs,
                    pinned: true,
                    is_root: false,
                    expanded_in: false,
                    expanded_out: false,
                },
            );
            self.sync_edges_for_node(index, nid);
            added += 1;
        }
        added
    }

    /// Deterministically push a candidate node further OUTWARD along `out_dir` until it doesn't overlap.
    fn push_outward_from_overlaps(
        &self,
        mut pos: Vec2,
        hs: Vec2,
        out_dir: Vec2,
        ignore_id: Option<u32>,
    ) -> Vec2 {
        let dir = if out_dir.length_sq() > 1e-4 {
            out_dir.normalized()
        } else {
            Vec2::new(1.0, 0.0)
        };
        let pad = Vec2::new(26.0, 22.0);
        for _ in 0..16 {
            let mut overlapped = false;
            for (&id, other) in &self.nodes {
                if ignore_id == Some(id) {
                    continue;
                }
                let dx = (pos.x - other.pos.x).abs();
                let dy = (pos.y - other.pos.y).abs();
                if dx < hs.x + other.half_size.x + pad.x && dy < hs.y + other.half_size.y + pad.y {
                    overlapped = true;
                    break;
                }
            }
            if !overlapped {
                break;
            }
            pos += dir * 68.0;
        }
        pos
    }

    pub fn remove_node(&mut self, node_id: u32) {
        self.nodes.remove(&node_id);
        self.edges.retain(|e| e.from != node_id && e.to != node_id);
        self.edge_set.retain(|&(a, b)| a != node_id && b != node_id);
        if self.selected_node == Some(node_id) {
            self.selected_node = None;
        }
        if self.dragging_node == Some(node_id) {
            self.dragging_node = None;
        }
    }

    fn add_edge_inner(&mut self, from: u32, to: u32, pct: Option<f32>, is_manual: bool) {
        if from == to {
            return;
        }
        if self.edge_set.insert((from, to)) {
            self.edges.push(CanvasEdge {
                from,
                to,
                pct,
                is_manual,
            });
        }
    }

    fn sync_edges_for_node(&mut self, index: &GraphIndex, node_id: u32) {
        if !is_custom_node(node_id) {
            for (s, p) in index.socios(node_id) {
                if self.nodes.contains_key(&s) {
                    self.add_edge_inner(s, node_id, p, false);
                }
            }
            for (t, p) in index.participaciones(node_id) {
                if self.nodes.contains_key(&t) {
                    self.add_edge_inner(node_id, t, p, false);
                }
            }
        }
        let manual_copy = self.custom_adj.get(&node_id).cloned().unwrap_or_default();
        for (other, pct, other_is_socio) in manual_copy {
            if self.nodes.contains_key(&other) {
                if other_is_socio {
                    self.add_edge_inner(other, node_id, pct, true);
                } else {
                    self.add_edge_inner(node_id, other, pct, true);
                }
            }
        }
    }

    pub fn fit_view(&mut self, rect: Rect) {
        if self.nodes.is_empty() {
            self.camera_center = Vec2::ZERO;
            self.zoom = 1.0;
            return;
        }
        let mut min_p = Vec2::splat(f32::INFINITY);
        let mut max_p = Vec2::splat(f32::NEG_INFINITY);
        for n in self.nodes.values() {
            min_p.x = min_p.x.min(n.pos.x - n.half_size.x);
            min_p.y = min_p.y.min(n.pos.y - n.half_size.y);
            max_p.x = max_p.x.max(n.pos.x + n.half_size.x);
            max_p.y = max_p.y.max(n.pos.y + n.half_size.y);
        }
        self.camera_center = (min_p + max_p) * 0.5;
        let span = (max_p - min_p) + Vec2::splat(160.0);
        let zx = rect.width() / span.x.max(200.0);
        let zy = rect.height() / span.y.max(200.0);
        self.zoom = zx.min(zy).clamp(0.26, 1.25);
    }

    fn step_physics(&mut self, ctx: &egui::Context) {
        if !self.physics_enabled || self.physics_energy <= 0.015 || self.nodes.len() < 2 {
            return;
        }
        if self.nodes.len() > 180 {
            self.physics_energy = 0.0;
            return;
        }

        self.node_order_buf.clear();
        self.node_order_buf.extend(self.nodes.keys().copied());
        let ids = &self.node_order_buf;
        let mut forces: HashMap<u32, Vec2> = HashMap::with_capacity(ids.len());

        for i in 0..ids.len() {
            let id_a = ids[i];
            let a = &self.nodes[&id_a];
            for &id_b in &ids[(i + 1)..] {
                let b = &self.nodes[&id_b];
                let delta = b.pos - a.pos;
                let dist_sq = delta.length_sq().max(25.0);
                if dist_sq > 560.0 * 560.0 {
                    continue;
                }
                let dist = dist_sq.sqrt();
                let dir = delta / dist;
                let min_sep = (a.half_size.x + b.half_size.x + 40.0).max(260.0);
                let rep = if dist < min_sep {
                    (min_sep - dist) * 0.14
                } else {
                    12_000.0 / dist_sq
                };
                *forces.entry(id_a).or_insert(Vec2::ZERO) -= dir * rep;
                *forces.entry(id_b).or_insert(Vec2::ZERO) += dir * rep;
            }
        }

        let ideal_len = 280.0;
        for edge in &self.edges {
            let (Some(a), Some(b)) = (self.nodes.get(&edge.from), self.nodes.get(&edge.to)) else {
                continue;
            };
            let delta = b.pos - a.pos;
            let dist = delta.length().max(1.0);
            let dir = delta / dist;
            let pull = (dist - ideal_len) * 0.015;
            *forces.entry(edge.from).or_insert(Vec2::ZERO) += dir * pull;
            *forces.entry(edge.to).or_insert(Vec2::ZERO) -= dir * pull;
        }

        let mut max_disp = 0.0_f32;
        for (&id, f) in &forces {
            if self.dragging_node == Some(id) {
                continue;
            }
            if let Some(node) = self.nodes.get_mut(&id) {
                if node.pinned {
                    continue;
                }
                node.vel = (node.vel + *f) * 0.78;
                let speed = node.vel.length();
                if speed > 16.0 {
                    node.vel *= 16.0 / speed;
                }
                node.pos += node.vel;
                max_disp = max_disp.max(node.vel.length());
            }
        }

        self.physics_energy = (self.physics_energy * 0.95).max(max_disp * 0.08);
        if max_disp < 0.25 {
            self.physics_energy = 0.0;
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
    }

    #[inline]
    fn world_to_screen(&self, rect: Rect, world: Vec2) -> Pos2 {
        rect.center() + (world - self.camera_center) * self.zoom
    }

    #[inline]
    fn screen_to_world(&self, rect: Rect, screen: Pos2) -> Vec2 {
        self.camera_center + (screen - rect.center()) / self.zoom
    }

    pub fn show(&mut self, ui: &mut egui::Ui, index: Option<&GraphIndex>) -> CanvasAction {
        let mut action = CanvasAction::default();
        let rect = ui.available_rect_before_wrap();
        let response = ui.allocate_rect(rect, Sense::click_and_drag());
        let painter = ui.painter_at(rect);

        // Background
        painter.rect_filled(rect, CornerRadius::ZERO, theme::BG_DEEP);

        // Subtle technical dot grid
        let grid_step = (40.0 * self.zoom).clamp(18.0, 72.0);
        let origin_screen = self.world_to_screen(rect, Vec2::ZERO);
        let start_x = rect.min.x + ((origin_screen.x - rect.min.x).rem_euclid(grid_step));
        let start_y = rect.min.y + ((origin_screen.y - rect.min.y).rem_euclid(grid_step));
        let mut gx = start_x;
        while gx < rect.max.x {
            let mut gy = start_y;
            while gy < rect.max.y {
                painter.circle_filled(Pos2::new(gx, gy), 1.0_f32, theme::BG_GRID_DOT);
                gy += grid_step;
            }
            gx += grid_step;
        }

        let Some(index) = index else {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "Cargando directorio de empresas y red de socios…",
                FontId::proportional(14.0),
                theme::TEXT_MUTED,
            );
            return action;
        };

        // Empty state with one-click real hub suggestions
        if self.nodes.is_empty() {
            let card_w = 430.0_f32.min(rect.width() - 40.0);
            let card_rect = Rect::from_center_size(rect.center(), Vec2::new(card_w, 230.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(card_rect), |ui| {
                theme::card_frame().show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("GRAFO SOCIETARIO SII")
                                .size(15.0)
                                .strong()
                                .color(theme::ACCENT_FOCUS),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Busca una empresa o RUT en la barra superior para abrir su red de socios y participaciones.",
                            )
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                        );
                        if !index.sample_hubs.is_empty() {
                            ui.add_space(10.0);
                            ui.label(
                                RichText::new("Explorar sociedades conectadas:")
                                    .size(11.0)
                                    .color(theme::TEXT_MUTED),
                            );
                            ui.add_space(4.0);
                            for &hub_id in index.sample_hubs.iter().take(4) {
                                let name = index.display_name(hub_id);
                                let deg = index.degree(hub_id);
                                let label = format!("{}  ({} conex.)", name, deg);
                                if ui.button(RichText::new(label).size(11.0)).clicked() {
                                    action.quick_hub = Some(hub_id);
                                }
                            }
                        }
                    });
                });
            });
            return action;
        }

        // Measure actual wrapped text height for every visible node so full names always fit
        let title_font_px = (11.2 * self.zoom.clamp(0.75, 1.2)).clamp(8.5, 13.5);
        let title_font = FontId::proportional(title_font_px);
        let inner_w_screen = (NODE_WORLD_W - NODE_INNER_PAD_X * 2.0) * self.zoom;
        let mut laid_out: HashMap<u32, std::sync::Arc<egui::Galley>> = HashMap::with_capacity(self.nodes.len());

        for (&id, node) in self.nodes.iter_mut() {
            let label_txt = if is_custom_node(id) {
                if let Some(m) = self.custom_meta.get(&id) {
                    if !m.display_name.trim().is_empty() {
                        m.display_name.clone()
                    } else {
                        format!("RUT {}", m.rut_fmt)
                    }
                } else {
                    format!("RUT {}", custom_node_rut(id))
                }
            } else {
                index.display_name(id).to_string()
            };
            let galley = painter.layout(
                label_txt,
                title_font.clone(),
                theme::TEXT_PRIMARY,
                inner_w_screen.max(40.0),
            );
            let title_h_world = galley.size().y / self.zoom.max(0.2);
            let total_h_world = (title_h_world + 32.0).max(NODE_DEFAULT_HALF_H * 2.0);
            node.half_size = Vec2::new(NODE_WORLD_W * 0.5, total_h_world * 0.5);
            laid_out.insert(id, galley);
        }

        if self.pending_fit {
            self.fit_view(rect);
            self.pending_fit = false;
        }

        // Optional physics tick (OFF by default so nodes stay strictly static!)
        self.step_physics(ui.ctx());

        // Pointer zoom toward cursor
        let pointer_pos = response.interact_pointer_pos().or_else(|| ui.input(|i| i.pointer.hover_pos()));
        if response.hovered() {
            let scroll_y = ui.input(|i| i.raw_scroll_delta.y);
            if scroll_y.abs() > 0.1 {
                let factor = (1.0 + scroll_y * 0.0014).clamp(0.82, 1.22);
                let old_zoom = self.zoom;
                let new_zoom = (old_zoom * factor).clamp(0.22, 2.4);
                if let Some(cursor) = pointer_pos {
                    let world_before = self.screen_to_world(rect, cursor);
                    self.zoom = new_zoom;
                    let world_after = self.screen_to_world(rect, cursor);
                    self.camera_center += world_before - world_after;
                } else {
                    self.zoom = new_zoom;
                }
            }
        }

        // Hit-test using each node's actual dynamic `half_size`
        let interact_hit = response.interact_pointer_pos().and_then(|pos| {
            let mut found = None;
            for (&id, node) in &self.nodes {
                let sp = self.world_to_screen(rect, node.pos);
                let nrect = Rect::from_center_size(sp, node.half_size * 2.0 * self.zoom);
                if nrect.contains(pos) {
                    found = Some(id);
                    if self.selected_node == Some(id) {
                        return Some(id);
                    }
                }
            }
            found
        });

        // Drag / Click / Double-click handling with 4 px threshold
        if response.drag_started() {
            self.drag_accum = 0.0;
            self.drag_active = false;
            self.dragging_node = interact_hit;
        }

        if response.dragged() {
            let delta = response.drag_delta();
            self.drag_accum += delta.length();
            if self.drag_accum >= DRAG_THRESHOLD_PX {
                self.drag_active = true;
            }
            if self.drag_active {
                if let Some(id) = self.dragging_node {
                    // Move ONLY this node — never perturb neighbors or trigger physics!
                    if let Some(node) = self.nodes.get_mut(&id) {
                        node.pos += delta / self.zoom;
                        node.vel = Vec2::ZERO;
                        node.pinned = true;
                    }
                } else {
                    self.camera_center -= delta / self.zoom;
                }
            }
        }

        if response.drag_stopped() {
            // A short press/release below drag threshold counts as a clean single-click!
            if !self.drag_active {
                if let Some(id) = self.dragging_node {
                    self.selected_node = Some(id);
                    action.selected = Some(id);
                }
            }
            self.dragging_node = None;
            self.drag_active = false;
            self.drag_accum = 0.0;
        }

        if response.clicked() && !self.drag_active {
            if let Some(id) = interact_hit {
                self.selected_node = Some(id);
                action.selected = Some(id);
            }
        }

        if response.double_clicked() {
            if let Some(id) = interact_hit {
                self.selected_node = Some(id);
                action.selected = Some(id);
                action.expand_both = Some(id);
            }
        }

        // Draw directed edges (`from` socio -> `to` sociedad) clipped to actual box half_size
        let arrow_size = (8.5 * self.zoom).clamp(4.5, 11.5);
        for edge in &self.edges {
            let (Some(a), Some(b)) = (self.nodes.get(&edge.from), self.nodes.get(&edge.to)) else {
                continue;
            };
            let sa = self.world_to_screen(rect, a.pos);
            let sb = self.world_to_screen(rect, b.pos);
            let d = sb - sa;
            let len = d.length();
            if len < 4.0 {
                continue;
            }
            let dir = d / len;
            let start = clip_to_box(sa, dir, a.half_size.x * self.zoom, a.half_size.y * self.zoom);
            let end = clip_to_box(sb, -dir, b.half_size.x * self.zoom, b.half_size.y * self.zoom);

            let highlighted = self.selected_node == Some(edge.from) || self.selected_node == Some(edge.to);
            let pct_val = edge.pct.unwrap_or(0.0);
            let width = (if highlighted { 2.0 } else { 1.1 } + (pct_val / 50.0).min(1.6)) * self.zoom.clamp(0.75, 1.3);
            let color = if edge.is_manual {
                if highlighted {
                    theme::ACCENT_CYAN
                } else {
                    theme::ACCENT_TEAL
                }
            } else if highlighted {
                if edge.pct.is_some() { theme::ACCENT_AMBER } else { theme::ACCENT_FOCUS }
            } else {
                Color32::from_rgb(71, 85, 105)
            };

            painter.line_segment([start, end], Stroke::new(width, color));

            let perp = Vec2::new(-dir.y, dir.x);
            let p1 = end - dir * arrow_size + perp * (arrow_size * 0.48);
            let p2 = end - dir * arrow_size - perp * (arrow_size * 0.48);
            painter.add(egui::Shape::convex_polygon(vec![end, p1, p2], color, Stroke::NONE));

            if self.zoom >= 0.42 {
                let mid = Pos2::new((start.x + end.x) * 0.5, (start.y + end.y) * 0.5);
                let label = match (edge.is_manual, edge.pct) {
                    (true, Some(p)) if (p - p.round()).abs() < 0.05 => format!("{:.0}% · manual", p),
                    (true, Some(p)) => format!("{:.1}% · manual", p),
                    (true, None) => "Manual".to_string(),
                    (false, Some(p)) if (p - p.round()).abs() < 0.05 => format!("{:.0}%", p),
                    (false, Some(p)) => format!("{:.1}%", p),
                    (false, None) => "Socio".to_string(),
                };
                let font_size = (10.0 * self.zoom.clamp(0.85, 1.15)).clamp(8.5, 12.0);
                let galley = painter.layout_no_wrap(
                    label,
                    FontId::proportional(font_size),
                    if edge.is_manual {
                        theme::ACCENT_CYAN
                    } else if edge.pct.is_some() {
                        theme::ACCENT_AMBER
                    } else {
                        theme::TEXT_MUTED
                    },
                );
                let pad = Vec2::new(5.0, 2.0);
                let pill = Rect::from_center_size(mid, galley.size() + pad * 2.0);
                painter.rect_filled(pill, CornerRadius::same(4), theme::BG_DEEP);
                painter.rect_stroke(
                    pill,
                    CornerRadius::same(4),
                    Stroke::new(1.0_f32, if highlighted { color } else { theme::BORDER_TOPBAR }),
                    StrokeKind::Inside,
                );
                painter.galley(pill.min + pad, galley, theme::TEXT_PRIMARY);
            }
        }

        // Draw node cards with FULL wrapped names (selected node on top)
        let mut draw_ids: Vec<u32> = self.nodes.keys().copied().collect();
        if let Some(sel) = self.selected_node {
            if let Some(pos) = draw_ids.iter().position(|&id| id == sel) {
                draw_ids.swap_remove(pos);
                draw_ids.push(sel);
            }
        }

        let sub_font = FontId::proportional((9.5 * self.zoom.clamp(0.8, 1.12)).clamp(8.0, 11.5));
        for id in draw_ids {
            let node = &self.nodes[&id];
            let sp = self.world_to_screen(rect, node.pos);
            let nrect = Rect::from_center_size(sp, node.half_size * 2.0 * self.zoom);
            if !rect.intersects(nrect.expand(24.0)) {
                continue;
            }

            let is_sel = self.selected_node == Some(id);
            let is_virt = is_custom_node(id);
            let is_comp = !is_virt && index.is_company(id);
            let bg = if is_virt {
                Color32::from_rgb(17, 42, 46)
            } else if is_comp {
                theme::BG_CARD
            } else {
                theme::BG_SUCCESS
            };
            let border_color = if is_sel {
                theme::ACCENT_FOCUS
            } else if node.is_root {
                theme::ACCENT_AMBER
            } else if is_virt {
                theme::ACCENT_TEAL
            } else if is_comp {
                theme::BORDER_CARD
            } else {
                theme::ACCENT_TEAL_DARK
            };
            let border_w = if is_sel { 2.0_f32 } else { 1.0_f32 };

            let radius = CornerRadius::same((theme::RADIUS_SUB as f32 * self.zoom.clamp(0.7, 1.2)) as u8);
            painter.rect_filled(nrect, radius, bg);
            painter.rect_stroke(nrect, radius, Stroke::new(border_w, border_color), StrokeKind::Inside);

            let tramo = if is_virt { 0 } else { index.tramo_ventas[id as usize] };
            let strip_col = if is_virt {
                theme::ACCENT_CYAN
            } else if is_comp {
                tier_color(tramo)
            } else {
                theme::ACCENT_TEAL
            };
            let strip_rect = Rect::from_min_max(
                nrect.min,
                Pos2::new(nrect.max.x, nrect.min.y + (3.0 * self.zoom).clamp(2.0, 4.0)),
            );
            painter.rect_filled(
                strip_rect,
                CornerRadius { nw: radius.nw, ne: radius.ne, sw: 0, se: 0 },
                strip_col,
            );

            if self.zoom >= 0.34 {
                let pad_x = NODE_INNER_PAD_X * self.zoom;
                let top_y = nrect.min.y + 8.0 * self.zoom;

                if let Some(galley) = laid_out.remove(&id) {
                    painter.galley(Pos2::new(nrect.min.x + pad_x, top_y), galley, theme::TEXT_PRIMARY);
                }

                let sub = if is_virt {
                    if let Some(m) = self.custom_meta.get(&id) {
                        if m.prop_count > 0 {
                            format!("{} · Persona · {} prop.", m.rut_fmt, m.prop_count)
                        } else {
                            format!("{} · Persona / Entidad", m.rut_fmt)
                        }
                    } else {
                        format!("{} · Persona", custom_node_rut(id))
                    }
                } else {
                    let rut_txt = index.rut_formatted(id);
                    if is_comp {
                        format!("{} · {}", rut_txt, tramo_ventas_short(tramo as i32))
                    } else {
                        format!("{} · Socio", rut_txt)
                    }
                };
                painter.text(
                    Pos2::new(nrect.min.x + pad_x, nrect.max.y - 11.0 * self.zoom),
                    Align2::LEFT_CENTER,
                    sub,
                    sub_font.clone(),
                    theme::TEXT_MUTED,
                );

                // Unexpanded connections badge `+N`
                let total_deg = self.node_total_degree(index, id);
                let visible_deg = self.edges.iter().filter(|e| e.from == id || e.to == id).count();
                if total_deg > visible_deg {
                    let badge_txt = format!("+{}", total_deg - visible_deg);
                    let galley = painter.layout_no_wrap(
                        badge_txt,
                        FontId::proportional((9.5 * self.zoom.clamp(0.8, 1.1)).clamp(8.0, 11.0)),
                        theme::ACCENT_CYAN,
                    );
                    let bsize = galley.size() + Vec2::new(8.0, 3.0);
                    let brect = Rect::from_center_size(
                        Pos2::new(nrect.max.x - 18.0 * self.zoom, nrect.max.y - 1.0),
                        bsize,
                    );
                    painter.rect_filled(brect, CornerRadius::same(4), theme::BG_TOPBAR);
                    painter.rect_stroke(
                        brect,
                        CornerRadius::same(4),
                        Stroke::new(1.0_f32, theme::ACCENT_CYAN),
                        StrokeKind::Inside,
                    );
                    painter.galley(brect.min + Vec2::new(4.0, 1.5), galley, theme::ACCENT_CYAN);
                }
            }
        }

        // Bottom-left translucent HUD overlay
        let hud_rect = Rect::from_min_size(
            Pos2::new(rect.min.x + 12.0, rect.max.y - 68.0),
            Vec2::new(480.0_f32.min(rect.width() - 24.0), 56.0),
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(hud_rect), |ui| {
            theme::hud_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} fichas · {} vínculos · {:.0}%",
                            self.nodes.len(),
                            self.edges.len(),
                            self.zoom * 100.0
                        ))
                        .size(11.0)
                        .color(theme::TEXT_SECONDARY),
                    );
                    ui.separator();
                    if ui.small_button("Encuadrar (F)").clicked() {
                        action.request_fit = true;
                    }
                    if let Some(sel) = self.selected_node {
                        if ui.small_button("Expandir (E)").clicked() {
                            action.expand_both = Some(sel);
                        }
                    }
                    if ui.small_button("Limpiar").clicked() {
                        action.request_clear = true;
                    }
                });
                ui.label(
                    RichText::new(
                        "Click: abrir ficha · Arrastrar: mover solo ese nodo · Doble-click: expandir hacia afuera · Supr: quitar",
                    )
                    .size(9.5)
                    .color(theme::TEXT_MUTED),
                );
            });
        });

        action
    }
}

fn clip_to_box(center: Pos2, dir: Vec2, hw: f32, hh: f32) -> Pos2 {
    let tx = if dir.x.abs() > 1e-4 { hw / dir.x.abs() } else { f32::INFINITY };
    let ty = if dir.y.abs() > 1e-4 { hh / dir.y.abs() } else { f32::INFINITY };
    let t = tx.min(ty) + 2.0;
    center + dir * t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_node_id_roundtrip_and_flag() {
        let rut = 4_630_172_u32;
        let id = custom_node_id(rut);
        assert!(is_custom_node(id));
        assert_eq!(custom_node_rut(id), rut);
        assert!(!is_custom_node(0));
        assert!(!is_custom_node(1_700_000));
    }

    #[test]
    fn sync_custom_graph_adds_and_removes_manual_edges() {
        let mut canvas = NodeGraphCanvas::default();
        let pid = custom_node_id(4_630_172);
        let cid = 42_u32;
        let mut meta = HashMap::new();
        meta.insert(
            pid,
            CustomNodeMeta {
                display_name: "Juan Pérez".into(),
                rut_fmt: "4.630.172-2".into(),
                prop_count: 3,
            },
        );
        canvas.nodes.insert(
            pid,
            CanvasNode {
                pos: Vec2::ZERO,
                vel: Vec2::ZERO,
                half_size: Vec2::new(120.0, 34.0),
                pinned: true,
                is_root: true,
                expanded_in: false,
                expanded_out: false,
            },
        );
        canvas.nodes.insert(
            cid,
            CanvasNode {
                pos: Vec2::new(300.0, 0.0),
                vel: Vec2::ZERO,
                half_size: Vec2::new(120.0, 34.0),
                pinned: true,
                is_root: false,
                expanded_in: false,
                expanded_out: false,
            },
        );

        canvas.sync_custom_graph(meta.clone(), &[(cid, pid, Some(50.0))]);
        assert_eq!(canvas.edges.len(), 1);
        assert!(canvas.edges[0].is_manual);
        assert_eq!(canvas.edges[0].from, pid);
        assert_eq!(canvas.edges[0].to, cid);

        // Removing the edge clears it immediately
        canvas.sync_custom_graph(meta, &[]);
        assert!(canvas.edges.is_empty());
    }
}
