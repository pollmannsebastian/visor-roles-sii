//! Modular `portal_empresas` window for standalone use or direct integration into `visor_roles`.
//!
//! Architecture:
//! - Background load/build of versioned binary SoA + CSR graph cache (`data/portal_chile_graph.bin`).
//! - Non-blocking debounced search with `std::thread::spawn` + `std::thread::scope` + `Arc<AtomicBool>`.
//! - Virtualized `ScrollArea::show_rows` results list — smooth even with 1.7M+ companies.
//! - Full-screen interactive ownership graph canvas (`node_canvas`) + top-right HUD (`detail_hud`).
//! - On-demand SQLite detail lookup cached in `ProfileLruCache`.

pub mod db;
pub mod detail_hud;
pub mod graph_index;
pub mod models;
pub mod node_canvas;
pub mod sii_downloader;
pub mod theme;

use crate::portal_empresas::db::{DetailDatabase, ProfileLruCache};
use crate::portal_empresas::detail_hud::{
    ChartTab, EntityEditorDraft, ManualEdgeItem, OwnerPortfolio,
};
use crate::portal_empresas::graph_index::{db_signature, GraphIndex};
use crate::portal_empresas::models::{
    clean_owner_query, format_int, normalize_ascii_upper, tier_color, tramo_ventas_short,
    CompanyDetail, SearchFilter,
};
use crate::portal_empresas::node_canvas::NodeGraphCanvas;
use crate::portal_empresas::sii_downloader::IngestMessage;
use crate::sii_vicana::{self, CustomEdge, CustomEntity};
use eframe::egui::{self, CornerRadius, Margin, RichText, ScrollArea, Stroke, Vec2, ViewportBuilder, ViewportId};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

enum IndexLoadMsg {
    Progress { step: String, fraction: f32 },
    Ready { index: Arc<GraphIndex>, from_cache: bool },
    Error(String),
}

struct SearchDoneMsg {
    gen: u64,
    hits: Vec<u32>,
    total: usize,
    elapsed_ms: f64,
}

struct DetailDoneMsg {
    node_id: u32,
    detail: Result<Option<CompanyDetail>, String>,
}

#[derive(Default)]
pub struct PortalAction {
    pub focus_property_idx: Option<u32>,
    pub filter_map_by_rut: Option<u32>,
    pub filter_map_by_ruts: Option<(String, Vec<u32>)>,
    pub custom_data_changed: bool,
}

/// Self-contained state struct designed to live directly inside `visor_roles`.
pub struct PortalEmpresasState {
    pub open: bool,
    db_path: PathBuf,
    cache_path: PathBuf,
    sii_raw_dir: PathBuf,
    vicana_db_path: PathBuf,

    // UI layout toggles
    sidebar_open: bool,
    filters_expanded: bool,
    hud_open: bool,
    show_props_list: bool,
    person_rut_selected: Option<u32>,
    person_hud_open: bool,
    data_modal_open: bool,
    chart_tab: ChartTab,

    // Entidades y vínculos manuales (personas naturales y grupos)
    custom_entities: HashMap<u32, CustomEntity>,
    custom_edges: Vec<CustomEdge>,
    entity_draft: EntityEditorDraft,
    custom_loaded: bool,
    custom_graph_dirty: bool,

    // Auto-search / focus handoff from Visor de Roles
    auto_focus_first_hit: bool,
    pending_fallback_query: Option<String>,
    pending_exact_rut: Option<u32>,
    not_found_notice: Option<String>,

    // SoA + CSR GraphIndex state (background loaded)
    index: Option<Arc<GraphIndex>>,
    index_rx: Option<Receiver<IndexLoadMsg>>,
    index_progress: f32,
    index_status: String,
    index_error: Option<String>,
    index_from_cache: bool,

    // Search state (debounced + cancellable background thread)
    filter: SearchFilter,
    filter_search: String,
    regions_norm: Vec<String>,
    rubros_norm: Vec<String>,
    comunas_norm: Vec<String>,
    search_dirty: bool,
    search_dirty_at: Option<Instant>,
    search_gen: u64,
    search_cancel: Arc<AtomicBool>,
    search_rx: Option<Receiver<SearchDoneMsg>>,
    search_running: bool,
    search_results: Vec<u32>,
    total_matches: usize,
    last_search_ms: Option<f64>,

    // Índice pre-normalizado en memoria para búsqueda instantánea (0 alocaciones por frame)
    custom_search_norm: Vec<(u32, String, String)>,
    custom_search_last_q: Option<String>,
    custom_search_hits: Vec<u32>,
    custom_prop_counts: HashMap<u32, usize>,

    // Node graph canvas
    canvas: NodeGraphCanvas,

    // On-demand SQLite detail cache
    detail_lru: ProfileLruCache,
    detail_rx: Option<Receiver<DetailDoneMsg>>,
    detail_loading_node: Option<u32>,
    detail_active: Option<(u32, CompanyDetail)>,

    // Background SII download / ingest
    ingest_rx: Option<Receiver<IngestMessage>>,
    ingest_cancel: Arc<AtomicBool>,
    ingest_running: bool,
    ingest_progress: f32,
    ingest_status: String,
    ingest_error: Option<String>,
}

impl PortalEmpresasState {
    /// Creates a lazy state (0 ms startup, 0 MB RAM until the window is opened).
    pub fn new(
        db_path: PathBuf,
        cache_path: PathBuf,
        sii_raw_dir: PathBuf,
        vicana_db_path: PathBuf,
    ) -> Self {
        Self {
            open: false,
            db_path,
            cache_path,
            sii_raw_dir,
            vicana_db_path,
            sidebar_open: true,
            filters_expanded: false,
            hud_open: false,
            show_props_list: true,
            person_rut_selected: None,
            person_hud_open: false,
            data_modal_open: false,
            chart_tab: ChartTab::Ventas,
            custom_entities: HashMap::new(),
            custom_edges: Vec::new(),
            entity_draft: EntityEditorDraft::default(),
            custom_loaded: false,
            custom_graph_dirty: true,
            auto_focus_first_hit: false,
            pending_fallback_query: None,
            pending_exact_rut: None,
            not_found_notice: None,
            index: None,
            index_rx: None,
            index_progress: 0.0,
            index_status: "Listo para cargar al abrir…".into(),
            index_error: None,
            index_from_cache: false,
            filter: SearchFilter {
                only_with_edges: false,
                limit: 150,
                ..Default::default()
            },
            filter_search: String::new(),
            regions_norm: Vec::new(),
            rubros_norm: Vec::new(),
            comunas_norm: Vec::new(),
            search_dirty: false,
            search_dirty_at: None,
            search_gen: 0,
            search_cancel: Arc::new(AtomicBool::new(false)),
            search_rx: None,
            search_running: false,
            search_results: Vec::new(),
            total_matches: 0,
            last_search_ms: None,
            custom_search_norm: Vec::new(),
            custom_search_last_q: None,
            custom_search_hits: Vec::new(),
            custom_prop_counts: HashMap::new(),
            canvas: NodeGraphCanvas::default(),
            detail_lru: ProfileLruCache::new(128),
            detail_rx: None,
            detail_loading_node: None,
            detail_active: None,
            ingest_rx: None,
            ingest_cancel: Arc::new(AtomicBool::new(false)),
            ingest_running: false,
            ingest_progress: 0.0,
            ingest_status: String::new(),
            ingest_error: None,
        }
    }

    pub fn sync_custom_data(&mut self) {
        if !self.custom_loaded {
            let _ = sii_vicana::backfill_custom_entities_from_roles(&self.vicana_db_path);
        }
        self.custom_entities.clear();
        for e in sii_vicana::load_custom_entities(&self.vicana_db_path) {
            self.custom_entities.insert(e.rut_num, e);
        }
        self.custom_edges = sii_vicana::load_custom_edges(&self.vicana_db_path);
        // Pre-normalizar una sola vez al sincronizar (evita ~20.000 alocaciones por frame a 60 FPS)
        self.custom_search_norm.clear();
        self.custom_search_norm.reserve(self.custom_entities.len());
        for ce in self.custom_entities.values() {
            self.custom_search_norm.push((
                ce.rut_num,
                normalize_ascii_upper(&ce.display_name),
                ce.rut_num.to_string(),
            ));
        }
        self.custom_search_norm.sort_unstable_by_key(|x| x.0);
        self.custom_search_last_q = None;
        self.custom_prop_counts.clear();
        self.custom_loaded = true;
        self.custom_graph_dirty = true;
    }

    fn sync_canvas_custom_graph(
        &mut self,
        portfolio_fn: &dyn Fn(u32) -> Option<OwnerPortfolio>,
        owner_name_fn: &dyn Fn(u32) -> Option<String>,
    ) {
        let Some(idx) = self.index.as_ref() else {
            return;
        };
        let mut ruts: HashSet<u32> = self.custom_entities.keys().copied().collect();
        for e in &self.custom_edges {
            ruts.insert(e.sociedad_rut);
            ruts.insert(e.socio_rut);
        }
        if let Some(pr) = self.person_rut_selected {
            ruts.insert(pr);
        }
        let mut meta = HashMap::with_capacity(ruts.len());
        for rn in ruts {
            let rut_fmt = models::format_rut_u32(rn, 0);
            let display_name = self
                .custom_entities
                .get(&rn)
                .map(|c| c.display_name.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| owner_name_fn(rn))
                .or_else(|| idx.find_by_rut(rn).map(|id| idx.display_name(id).to_owned()))
                .unwrap_or_default();
            let prop_count = *self
                .custom_prop_counts
                .entry(rn)
                .or_insert_with(|| portfolio_fn(rn).map_or(0, |pf| pf.total_roles));
            meta.insert(
                node_canvas::custom_node_id(rn),
                node_canvas::CustomNodeMeta {
                    display_name,
                    rut_fmt,
                    prop_count,
                },
            );
        }
        let resolved: Vec<(u32, u32, Option<f32>)> = self
            .custom_edges
            .iter()
            .map(|e| {
                let soc_id = idx
                    .find_by_rut(e.sociedad_rut)
                    .unwrap_or_else(|| node_canvas::custom_node_id(e.sociedad_rut));
                let socio_id = idx
                    .find_by_rut(e.socio_rut)
                    .unwrap_or_else(|| node_canvas::custom_node_id(e.socio_rut));
                (soc_id, socio_id, e.porcentaje)
            })
            .collect();
        self.canvas.sync_custom_graph(meta, &resolved);
        self.custom_graph_dirty = false;
    }

    fn resolve_node_id(&self, idx: &GraphIndex, rut_num: u32) -> u32 {
        idx.find_by_rut(rut_num)
            .unwrap_or_else(|| node_canvas::custom_node_id(rut_num))
    }

    fn ensure_draft_for_rut(&mut self, rut_num: u32, fallback_name: &str) {
        if self.entity_draft.rut_num == rut_num {
            return;
        }
        let (name, notes) = if let Some(ce) = self.custom_entities.get(&rut_num) {
            (
                if ce.display_name.is_empty() {
                    fallback_name.to_owned()
                } else {
                    ce.display_name.clone()
                },
                ce.notes.clone(),
            )
        } else {
            (fallback_name.to_owned(), String::new())
        };
        self.entity_draft = EntityEditorDraft {
            rut_num,
            name,
            notes,
            add_partner_rut: String::new(),
            add_partner_pct: String::new(),
            add_as_socio: true,
        };
    }

    fn entity_label(&self, rut_num: u32) -> String {
        let rut_fmt = models::format_rut_u32(rut_num, 0);
        if let Some(ce) = self.custom_entities.get(&rut_num) {
            if !ce.display_name.trim().is_empty() {
                return format!("{} ({rut_fmt})", ce.display_name.trim());
            }
        }
        if let Some(idx) = self.index.as_ref() {
            if let Some(nid) = idx.find_by_rut(rut_num) {
                return format!("{} ({rut_fmt})", idx.display_name(nid));
            }
        }
        format!("RUT {rut_fmt}")
    }

    fn manual_edges_for(&self, rut_num: u32) -> Vec<ManualEdgeItem> {
        let mut out = Vec::new();
        for e in &self.custom_edges {
            if e.sociedad_rut == rut_num {
                out.push(ManualEdgeItem {
                    sociedad_rut: e.sociedad_rut,
                    socio_rut: e.socio_rut,
                    other_rut: e.socio_rut,
                    other_label: self.entity_label(e.socio_rut),
                    pct: e.porcentaje,
                    is_socio_of_current: true,
                });
            } else if e.socio_rut == rut_num {
                out.push(ManualEdgeItem {
                    sociedad_rut: e.sociedad_rut,
                    socio_rut: e.socio_rut,
                    other_rut: e.sociedad_rut,
                    other_label: self.entity_label(e.sociedad_rut),
                    pct: e.porcentaje,
                    is_socio_of_current: false,
                });
            }
        }
        out
    }

    /// BFS sobre vínculos manuales (`custom_edges`) para obtener todos los RUTs del grupo.
    fn group_ruts_for(&self, root_rut: u32) -> Vec<u32> {
        let mut seen = HashSet::new();
        let mut q = VecDeque::new();
        seen.insert(root_rut);
        q.push_back(root_rut);
        while let Some(cur) = q.pop_front() {
            for e in &self.custom_edges {
                let next = if e.sociedad_rut == cur {
                    Some(e.socio_rut)
                } else if e.socio_rut == cur {
                    Some(e.sociedad_rut)
                } else {
                    None
                };
                if let Some(nr) = next {
                    if seen.insert(nr) {
                        q.push_back(nr);
                    }
                }
            }
        }
        seen.into_iter().collect()
    }

    pub fn open_window(&mut self) {
        self.open = true;
        self.sync_custom_data();
        if self.index.is_none() && self.index_rx.is_none() && self.index_error.is_none() {
            self.start_index_load();
        }
    }

    /// Opens the floating window, clears restrictive filters, searches the given owner/company,
    /// and automatically focuses + expands the top hit in the ownership graph.
    pub fn open_and_search_owner(&mut self, raw_owner: &str) {
        self.open = true;
        self.sidebar_open = true;
        self.sync_custom_data();
        self.filter.region_mask = 0;
        self.filter.rubro_mask = 0;
        self.filter.clear_comunas();
        self.filter.min_tramo = 0;
        self.filter.only_with_edges = false;
        self.filter.only_vigente = false;
        self.filter_search.clear();

        let (primary, fallback) = clean_owner_query(raw_owner);
        self.filter.query = primary;
        self.auto_focus_first_hit = !self.filter.query.is_empty();
        self.pending_fallback_query = fallback;
        self.pending_exact_rut = None;
        self.not_found_notice = None;

        if self.index.is_some() {
            self.spawn_search_now();
        } else if self.index_rx.is_none() {
            self.start_index_load();
        }
    }

    /// Opens the floating window and resolves an exact numeric RUT in `O(log N)` using `rut_sorted`.
    /// If not found, clears any previously selected company and displays a clear notice instead.
    pub fn open_and_search_rut(&mut self, rut_num: u32) {
        self.open = true;
        self.sidebar_open = true;
        self.sync_custom_data();
        self.filter.region_mask = 0;
        self.filter.rubro_mask = 0;
        self.filter.clear_comunas();
        self.filter.min_tramo = 0;
        self.filter.only_with_edges = false;
        self.filter.only_vigente = false;
        self.filter_search.clear();
        self.filter.query = rut_num.to_string();
        self.pending_fallback_query = None;
        self.not_found_notice = None;
        self.search_dirty = false;
        self.search_dirty_at = None;
        self.search_cancel.store(true, Ordering::Relaxed);
        self.search_running = false;
        self.search_rx = None;

        if let Some(idx) = self.index.clone() {
            self.pending_exact_rut = None;
            self.auto_focus_first_hit = false;
            if let Some(node_id) = idx.find_by_rut(rut_num) {
                self.person_rut_selected = None;
                self.person_hud_open = false;
                self.search_results = vec![node_id];
                self.total_matches = 1;
                self.last_search_ms = Some(0.01);
                self.canvas.focus_or_add(&idx, node_id, true);
                self.select_node_for_hud(node_id);
            } else {
                // Persona natural / entidad local: agregar su nodo virtual al grafo y abrir su portafolio
                let v_id = node_canvas::custom_node_id(rut_num);
                let rut_fmt = models::format_rut_u32(rut_num, 0);
                self.canvas.custom_meta.entry(v_id).or_insert_with(|| {
                    let display_name = self
                        .custom_entities
                        .get(&rut_num)
                        .map(|c| c.display_name.trim().to_owned())
                        .unwrap_or_default();
                    node_canvas::CustomNodeMeta {
                        display_name,
                        rut_fmt: rut_fmt.clone(),
                        prop_count: 0,
                    }
                });
                self.custom_graph_dirty = true;
                self.detail_active = None;
                self.detail_loading_node = None;
                self.detail_rx = None;
                self.hud_open = false;
                self.person_rut_selected = Some(rut_num);
                self.person_hud_open = true;
                self.canvas.focus_or_add(&idx, v_id, true);
                self.search_results.clear();
                self.total_matches = 0;
                self.last_search_ms = Some(0.01);
                self.not_found_notice = None;
            }
        } else {
            self.pending_exact_rut = Some(rut_num);
            self.auto_focus_first_hit = false;
            if self.index_rx.is_none() {
                self.start_index_load();
            }
        }
    }

    /// Reloads the index only if it was already loaded (or had a missing-DB error) when updated from Settings.
    pub fn reload_if_loaded(&mut self) {
        if self.index.is_some() || self.index_error.is_some() || self.open {
            self.detail_lru = ProfileLruCache::new(128);
            self.detail_active = None;
            self.detail_loading_node = None;
            self.index = None;
            self.index_error = None;
            self.start_index_load();
        }
    }

    /// Render as a floating native OS viewport (freely movable across screens/monitors).
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        portfolio_fn: &dyn Fn(u32) -> Option<OwnerPortfolio>,
        group_portfolio_fn: &dyn Fn(&[u32], &str) -> Option<OwnerPortfolio>,
        owner_name_fn: &dyn Fn(u32) -> Option<String>,
    ) -> PortalAction {
        if !self.open {
            return PortalAction::default();
        }
        if !self.custom_loaded {
            self.sync_custom_data();
        }
        if self.index.is_none() && self.index_rx.is_none() && self.index_error.is_none() {
            self.start_index_load();
        }
        let vp_id = ViewportId::from_hash_of("portal_empresas_native_viewport");
        let builder = ViewportBuilder::default()
            .with_title("Portal Empresas SII · Dueños y Sociedades")
            .with_inner_size([1360.0, 840.0])
            .with_min_inner_size([900.0, 560.0])
            .with_resizable(true);

        let mut action = PortalAction::default();
        ctx.show_viewport_immediate(vp_id, builder, |vp_ctx, _class| {
            if vp_ctx.input(|i| i.viewport().close_requested()) {
                self.open = false;
                return;
            }
            action = self.show_contents(vp_ctx, portfolio_fn, group_portfolio_fn, owner_name_fn);
        });
        action
    }

    /// Render directly inside the given `egui::Context`.
    pub fn show_contents(
        &mut self,
        ctx: &egui::Context,
        portfolio_fn: &dyn Fn(u32) -> Option<OwnerPortfolio>,
        group_portfolio_fn: &dyn Fn(&[u32], &str) -> Option<OwnerPortfolio>,
        owner_name_fn: &dyn Fn(u32) -> Option<String>,
    ) -> PortalAction {
        let mut portal_action = PortalAction::default();
        self.poll_index(ctx);
        self.poll_search(ctx);
        self.poll_detail(ctx);
        self.poll_ingest(ctx);
        if self.custom_graph_dirty && self.index.is_some() {
            self.sync_canvas_custom_graph(portfolio_fn, owner_name_fn);
        }
        self.handle_shortcuts(ctx);
        self.maybe_spawn_search(ctx);

        // ── Top Bar (#0F1724, 1px #273346) ───────────────────────────────────
        egui::TopBottomPanel::top("portal_topbar")
            .exact_height(46.0)
            .frame(theme::topbar_frame())
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                ui.horizontal_centered(|ui| {
                    // Sidebar toggle (B)
                    if theme::toggle_btn(ui, self.sidebar_open, "Panel (B)", theme::TOGGLE_ACTIVE).clicked() {
                        self.sidebar_open = !self.sidebar_open;
                    }

                    ui.label(
                        RichText::new("PORTAL EMPRESAS")
                            .size(13.0)
                            .strong()
                            .color(theme::ACCENT_FOCUS),
                    );

                    // Quick search bar
                    let search_w = (ui.available_width() - 480.0).clamp(180.0, 440.0);
                    let resp = ui.add_sized(
                        Vec2::new(search_w, 28.0),
                        egui::TextEdit::singleline(&mut self.filter.query)
                            .hint_text("Buscar por RUT o nombre de empresa…"),
                    );
                    if resp.changed() {
                        self.mark_search_dirty();
                    }
                    if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        self.spawn_search_now();
                    }

                    if theme::toggle_btn(
                        ui,
                        self.filter.only_with_edges,
                        "Con socios",
                        theme::TOGGLE_ACTIVE,
                    )
                    .on_hover_text("Mostrar solo empresas con socios o participaciones registradas en el SII")
                    .clicked()
                    {
                        self.filter.only_with_edges = !self.filter.only_with_edges;
                        self.spawn_search_now();
                    }

                    if theme::toggle_btn(
                        ui,
                        self.filter.only_vigente,
                        "Vigentes",
                        theme::TOGGLE_ACTIVE_ALT,
                    )
                    .on_hover_text("Ocultar empresas con término de giro")
                    .clicked()
                    {
                        self.filter.only_vigente = !self.filter.only_vigente;
                        self.spawn_search_now();
                    }

                    if theme::toggle_btn(
                        ui,
                        self.canvas.physics_enabled,
                        "Auto-acomodar",
                        theme::TOGGLE_AMBER,
                    )
                    .on_hover_text("Desactivado por defecto: las tarjetas quedan fijas donde las ubiques")
                    .clicked()
                    {
                        self.canvas.physics_enabled = !self.canvas.physics_enabled;
                    }

                    if theme::toggle_btn(ui, self.hud_open, "Ficha (D)", theme::TOGGLE_ACTIVE).clicked() {
                        self.hud_open = !self.hud_open;
                    }

                    if ui.button(RichText::new("Datos SII").size(11.5)).clicked() {
                        self.data_modal_open = !self.data_modal_open;
                    }

                    // Live discrete status aligned right
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.search_running || self.index_rx.is_some() || self.ingest_running {
                            ui.label(
                                RichText::new("● actualizando…")
                                    .size(11.0)
                                    .color(theme::ACCENT_AMBER),
                            );
                        } else if let Some(idx) = &self.index {
                            ui.label(
                                RichText::new(format!(
                                    "✓ Listo · {} emp.",
                                    format_int(idx.node_count() as i64)
                                ))
                                .size(11.0)
                                .color(theme::ACCENT_SUCCESS),
                            );
                        } else if self.index_error.is_some() {
                            ui.label(
                                RichText::new("Falta descargar datos SII")
                                    .size(11.0)
                                    .color(theme::TEXT_ERROR),
                            );
                        }
                    });
                });
                theme::draw_bottom_border(ui, rect, theme::BORDER_TOPBAR);
            });

        // ── Collapsible Left Sidebar (#121822) ───────────────────────────────
        let mut clicked_node: Option<u32> = None;
        let mut expand_clicked: Option<u32> = None;

        if self.sidebar_open {
            egui::SidePanel::left("portal_left_sidebar")
                .resizable(true)
                .default_width(310.0)
                .min_width(240.0)
                .max_width(480.0)
                .frame(theme::sidebar_frame())
                .show(ctx, |ui| {
                    // Accordion 1: Filters
                    theme::card_frame()
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let label = if self.filters_expanded {
                                    "▾ Filtros"
                                } else {
                                    "▸ Filtros"
                                };
                                if ui
                                    .button(
                                        RichText::new(label)
                                            .size(12.0)
                                            .strong()
                                            .color(theme::ACCENT_FOCUS),
                                    )
                                    .clicked()
                                {
                                    self.filters_expanded = !self.filters_expanded;
                                }
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let active_n = (self.filter.region_mask != 0) as usize
                                        + (self.filter.rubro_mask != 0) as usize
                                        + self.filter.selected_comuna_count()
                                        + (self.filter.min_tramo > 0) as usize;
                                    if active_n > 0 {
                                        if ui.small_button("Limpiar").clicked() {
                                            self.filter.region_mask = 0;
                                            self.filter.rubro_mask = 0;
                                            self.filter.clear_comunas();
                                            self.filter.min_tramo = 0;
                                            self.spawn_search_now();
                                        }
                                        theme::badge(ui, &format!("{}", active_n), theme::ACCENT_CYAN);
                                    }
                                });
                            });

                            if self.filters_expanded {
                                ui.add_space(6.0);
                                let mut changed = false;

                                // Buscador interno dentro de los filtros bitmask
                                ui.horizontal(|ui| {
                                    let fw = (ui.available_width() - 28.0).max(110.0);
                                    ui.add_sized(
                                        Vec2::new(fw, 24.0),
                                        egui::TextEdit::singleline(&mut self.filter_search)
                                            .hint_text("Buscar región, rubro o comuna…"),
                                    );
                                    if !self.filter_search.is_empty() && ui.small_button("✕").clicked() {
                                        self.filter_search.clear();
                                    }
                                });
                                let fnorm = normalize_ascii_upper(&self.filter_search);
                                let has_fq = !fnorm.is_empty();

                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Tramo ventas mín.:")
                                            .size(11.0)
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                    let mut t = self.filter.min_tramo as i32;
                                    if ui.add(egui::Slider::new(&mut t, 0..=13)).changed() {
                                        self.filter.min_tramo = t as u8;
                                        changed = true;
                                    }
                                });

                                if let Some(idx) = &self.index {
                                    let reg_matches: Vec<usize> = idx
                                        .regions
                                        .iter()
                                        .enumerate()
                                        .take(32)
                                        .filter(|(i, _)| {
                                            !has_fq
                                                || self
                                                    .regions_norm
                                                    .get(*i)
                                                    .map(|n| n.contains(&fnorm))
                                                    .unwrap_or(false)
                                        })
                                        .map(|(i, _)| i)
                                        .collect();
                                    let reg_sel_cnt = self.filter.region_mask.count_ones() as usize;
                                    let reg_title = if reg_sel_cnt > 0 {
                                        format!("Regiones ({})", reg_sel_cnt)
                                    } else {
                                        "Regiones".to_string()
                                    };
                                    egui::CollapsingHeader::new(
                                        RichText::new(reg_title).size(11.2).color(theme::TEXT_SECONDARY),
                                    )
                                    .id_salt("filter_regions_hdr")
                                    .open(if has_fq { Some(!reg_matches.is_empty()) } else { None })
                                    .show(ui, |ui| {
                                        ScrollArea::vertical().max_height(115.0).show(ui, |ui| {
                                            for i in reg_matches {
                                                let bit = 1u32 << i;
                                                let mut checked = (self.filter.region_mask & bit) != 0;
                                                if ui.checkbox(&mut checked, RichText::new(&idx.regions[i]).size(10.5)).changed() {
                                                    if checked {
                                                        self.filter.region_mask |= bit;
                                                    } else {
                                                        self.filter.region_mask &= !bit;
                                                    }
                                                    changed = true;
                                                }
                                            }
                                        });
                                    });

                                    let rub_matches: Vec<usize> = idx
                                        .rubros
                                        .iter()
                                        .enumerate()
                                        .take(32)
                                        .filter(|(i, _)| {
                                            !has_fq
                                                || self
                                                    .rubros_norm
                                                    .get(*i)
                                                    .map(|n| n.contains(&fnorm))
                                                    .unwrap_or(false)
                                        })
                                        .map(|(i, _)| i)
                                        .collect();
                                    let rub_sel_cnt = self.filter.rubro_mask.count_ones() as usize;
                                    let rub_title = if rub_sel_cnt > 0 {
                                        format!("Rubros ({})", rub_sel_cnt)
                                    } else {
                                        "Rubros".to_string()
                                    };
                                    egui::CollapsingHeader::new(
                                        RichText::new(rub_title).size(11.2).color(theme::TEXT_SECONDARY),
                                    )
                                    .id_salt("filter_rubros_hdr")
                                    .open(if has_fq { Some(!rub_matches.is_empty()) } else { None })
                                    .show(ui, |ui| {
                                        ScrollArea::vertical().max_height(115.0).show(ui, |ui| {
                                            for i in rub_matches {
                                                let bit = 1u32 << i;
                                                let mut checked = (self.filter.rubro_mask & bit) != 0;
                                                if ui.checkbox(&mut checked, RichText::new(&idx.rubros[i]).size(10.5)).changed() {
                                                    if checked {
                                                        self.filter.rubro_mask |= bit;
                                                    } else {
                                                        self.filter.rubro_mask &= !bit;
                                                    }
                                                    changed = true;
                                                }
                                            }
                                        });
                                    });

                                    let com_matches: Vec<usize> = idx
                                        .comunas
                                        .iter()
                                        .enumerate()
                                        .take(1024)
                                        .filter(|(i, _)| {
                                            !has_fq
                                                || self
                                                    .comunas_norm
                                                    .get(*i)
                                                    .map(|n| n.contains(&fnorm))
                                                    .unwrap_or(false)
                                        })
                                        .map(|(i, _)| i)
                                        .collect();
                                    let com_sel_cnt = self.filter.selected_comuna_count();
                                    let com_title = if com_sel_cnt > 0 {
                                        format!("Comunas ({})", com_sel_cnt)
                                    } else {
                                        format!("Comunas ({})", idx.comunas.len())
                                    };
                                    egui::CollapsingHeader::new(
                                        RichText::new(com_title).size(11.2).color(theme::TEXT_SECONDARY),
                                    )
                                    .id_salt("filter_comunas_hdr")
                                    .open(if has_fq { Some(!com_matches.is_empty()) } else { None })
                                    .show(ui, |ui| {
                                        ScrollArea::vertical().max_height(145.0).show(ui, |ui| {
                                            if com_matches.is_empty() {
                                                ui.label(
                                                    RichText::new("Sin comunas coincidentes")
                                                        .size(10.5)
                                                        .color(theme::TEXT_MUTED),
                                                );
                                            } else {
                                                for i in com_matches {
                                                    let mut checked = self.filter.has_comuna(i);
                                                    if ui.checkbox(&mut checked, RichText::new(&idx.comunas[i]).size(10.5)).changed() {
                                                        self.filter.set_comuna(i, checked);
                                                        changed = true;
                                                    }
                                                }
                                            }
                                        });
                                    });
                                }

                                if changed {
                                    self.spawn_search_now();
                                }
                            }
                        });

                    ui.add_space(8.0);

                    // Card 1.5: Entidades / Personas Naturales guardadas localmente (0 trabajo por frame si la búsqueda no cambió)
                    if !self.custom_entities.is_empty() {
                        if self.custom_search_last_q.as_deref() != Some(self.filter.query.as_str()) {
                            let qnorm = normalize_ascii_upper(&self.filter.query);
                            let qdigits: String =
                                self.filter.query.chars().filter(|c| c.is_ascii_digit()).collect();
                            self.custom_search_hits.clear();
                            for (rn, n_up, r_str) in &self.custom_search_norm {
                                if qnorm.is_empty()
                                    || n_up.contains(&qnorm)
                                    || (!qdigits.is_empty() && r_str.contains(&qdigits))
                                {
                                    self.custom_search_hits.push(*rn);
                                }
                            }
                            self.custom_search_last_q = Some(self.filter.query.clone());
                        }
                        let total_saved = self.custom_search_hits.len();
                        let visible_ruts: Vec<u32> =
                            self.custom_search_hits.iter().copied().take(120).collect();
                        let mut add_saved_rut: Option<u32> = None;
                        let mut pick_saved_rut: Option<u32> = None;
                        theme::card_frame()
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                egui::CollapsingHeader::new(
                                    RichText::new(format!("Personas / Entidades guardadas ({total_saved})"))
                                        .size(11.5)
                                        .strong()
                                        .color(theme::ACCENT_TEAL),
                                )
                                .id_salt("portal_custom_entities_hdr")
                                .default_open(total_saved <= 8 && total_saved > 0)
                                .show(ui, |ui| {
                                    ScrollArea::vertical()
                                        .id_salt("portal_custom_entities_scroll")
                                        .max_height(155.0)
                                        .show(ui, |ui| {
                                            for rn in &visible_ruts {
                                                let lbl = self.entity_label(*rn);
                                                let pc = *self
                                                    .custom_prop_counts
                                                    .entry(*rn)
                                                    .or_insert_with(|| {
                                                        portfolio_fn(*rn).map_or(0, |pf| pf.total_roles)
                                                    });
                                                let display = if pc > 0 {
                                                    format!("{lbl} · {pc} prop.")
                                                } else {
                                                    lbl
                                                };
                                                ui.horizontal(|ui| {
                                                    if ui
                                                        .selectable_label(
                                                            self.person_rut_selected == Some(*rn),
                                                            RichText::new(truncate_chars(&display, 34)).size(10.6),
                                                        )
                                                        .on_hover_text("Mostrar esta persona o empresa en el diagrama")
                                                        .clicked()
                                                    {
                                                        add_saved_rut = Some(*rn);
                                                    }
                                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                        if ui
                                                            .small_button("Ver red")
                                                            .on_hover_text("Centrar la red societaria en esta persona y mostrar sus vínculos")
                                                            .clicked()
                                                        {
                                                            pick_saved_rut = Some(*rn);
                                                        }
                                                    });
                                                });
                                            }
                                        });
                                });
                            });
                        if let Some(rn) = pick_saved_rut {
                            self.open_and_search_rut(rn);
                        } else if let Some(rn) = add_saved_rut {
                            if let Some(idx) = self.index.clone() {
                                let nid = self.resolve_node_id(&idx, rn);
                                self.canvas.focus_or_add(&idx, nid, false);
                                self.select_node_for_hud(nid);
                            } else {
                                self.open_and_search_rut(rn);
                            }
                        }
                        ui.add_space(6.0);
                    }

                    // Card 2: Virtualized results list (`ScrollArea::show_rows`)
                    theme::card_frame()
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                theme::section_title(ui, "Resultados");
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if self.last_search_ms.is_some() {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} encontrada(s)",
                                                format_int(self.total_matches as i64)
                                            ))
                                            .size(10.5)
                                            .color(theme::ACCENT_SUCCESS),
                                        );
                                    }
                                });
                            });
                            ui.add_space(4.0);

                            if let Some(idx) = self.index.clone() {
                                let row_h = 46.0_f32;
                                let total_rows = self.search_results.len();
                                if total_rows == 0 {
                                    if let Some(ref notice) = self.not_found_notice {
                                        egui::Frame::NONE
                                            .fill(egui::Color32::from_rgb(44, 24, 26))
                                            .stroke(Stroke::new(1.0_f32, theme::TEXT_ERROR))
                                            .corner_radius(CornerRadius::same(theme::RADIUS_CONTROL))
                                            .inner_margin(Margin::same(8))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(format!("⚠ {notice}"))
                                                        .size(11.0)
                                                        .color(theme::TEXT_ERROR),
                                                );
                                            });
                                    } else {
                                        ui.label(
                                            RichText::new("Sin coincidencias para este filtro.")
                                                .size(11.5)
                                                .color(theme::TEXT_MUTED),
                                        );
                                    }
                                } else {
                                    ScrollArea::vertical()
                                        .auto_shrink([false, false])
                                        .show_rows(ui, row_h, total_rows, |ui, range| {
                                            for row_i in range {
                                                let id = self.search_results[row_i];
                                                let is_sel = self.canvas.selected_node == Some(id);
                                                let bg = if is_sel {
                                                    egui::Color32::from_rgb(20, 44, 68)
                                                } else if row_i % 2 == 1 {
                                                    theme::BG_CARD_ALT
                                                } else {
                                                    theme::BG_DEEP
                                                };
                                                let border = if is_sel {
                                                    theme::ACCENT_FOCUS
                                                } else {
                                                    theme::BORDER_TOPBAR
                                                };

                                                egui::Frame::NONE
                                                    .fill(bg)
                                                    .stroke(Stroke::new(1.0_f32, border))
                                                    .corner_radius(CornerRadius::same(theme::RADIUS_CONTROL))
                                                    .inner_margin(Margin::symmetric(8, 4))
                                                    .show(ui, |ui| {
                                                        ui.set_height(row_h - 12.0);
                                                        ui.horizontal(|ui| {
                                                            let resp = ui.vertical(|ui| {
                                                                let name = truncate_chars(idx.display_name(id), 28);
                                                                ui.label(
                                                                    RichText::new(name)
                                                                        .size(11.5)
                                                                        .strong()
                                                                        .color(theme::TEXT_PRIMARY),
                                                                );
                                                                let deg = idx.degree(id);
                                                                let sub = if idx.is_company(id) {
                                                                    format!(
                                                                        "{} · {} · {} conex.",
                                                                        idx.rut_formatted(id),
                                                                        tramo_ventas_short(idx.tramo_ventas[id as usize] as i32),
                                                                        deg
                                                                    )
                                                                } else {
                                                                    format!("{} · Socio · {} conex.", idx.rut_formatted(id), deg)
                                                                };
                                                                ui.label(
                                                                    RichText::new(sub)
                                                                        .size(10.0)
                                                                        .color(tier_color(idx.tramo_ventas[id as usize])),
                                                                );
                                                            }).response.interact(egui::Sense::click());

                                                            if resp.clicked() {
                                                                clicked_node = Some(id);
                                                            }

                                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                                if ui.small_button("Grafo").on_hover_text("Abrir en el centro y expandir socios").clicked() {
                                                                    expand_clicked = Some(id);
                                                                }
                                                            });
                                                        });
                                                    });
                                                ui.add_space(3.0);
                                            }
                                        });
                                }
                            } else if let Some(err) = &self.index_error {
                                ui.colored_label(theme::TEXT_ERROR, err);
                                ui.add_space(4.0);
                                if theme::cta_btn(ui, "Descargar bases SII").clicked() {
                                    self.data_modal_open = true;
                                }
                            } else {
                                ui.add(
                                    egui::ProgressBar::new(self.index_progress)
                                        .show_percentage()
                                        .text(&self.index_status),
                                );
                            }
                        });
                });
        }

        // ── Central Full-Screen Node Graph Canvas ────────────────────────────
        let index_clone = self.index.clone();
        let mut dismiss_notice = false;
        let notice_clone = self.not_found_notice.clone();
        let canvas_action = egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(theme::BG_DEEP))
            .show(ctx, |ui| {
                if let Some(ref notice) = notice_clone {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(48, 22, 26))
                        .stroke(Stroke::new(1.0_f32, theme::TEXT_ERROR))
                        .corner_radius(CornerRadius::same(theme::RADIUS_CONTROL))
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!("⚠ {notice}"))
                                        .size(12.0)
                                        .strong()
                                        .color(theme::TEXT_ERROR),
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("✕").clicked() {
                                        dismiss_notice = true;
                                    }
                                });
                            });
                        });
                    ui.add_space(4.0);
                }
                self.canvas.show(ui, index_clone.as_deref())
            })
            .inner;
        if dismiss_notice {
            self.not_found_notice = None;
        }

        if let Some(id) = clicked_node {
            if let Some(idx) = self.index.as_ref() {
                self.canvas.focus_or_add(idx, id, false);
                self.select_node_for_hud(id);
            }
        }
        if let Some(id) = expand_clicked.or(canvas_action.quick_hub) {
            if let Some(idx) = self.index.as_ref() {
                self.canvas.focus_or_add(idx, id, true);
                self.select_node_for_hud(id);
            }
        }
        if let Some(id) = canvas_action.selected {
            self.select_node_for_hud(id);
        }
        if let Some(id) = canvas_action.expand_both {
            if let Some(idx) = self.index.as_ref() {
                self.canvas.expand_node(idx, id, true, true, 12);
            }
        }
        if canvas_action.request_fit {
            self.canvas.request_fit();
        }
        if canvas_action.request_clear {
            self.canvas.clear();
            self.hud_open = false;
        }

        // ── Floating Top-Right Detail HUD ────────────────────────────────────
        let mut pending_hud_actions: Vec<detail_hud::HudAction> = Vec::new();
        if let Some(idx) = self.index.clone() {
            let sel_id = self
                .canvas
                .selected_node
                .filter(|&id| !node_canvas::is_custom_node(id));
            let sel_rut = sel_id
                .and_then(|id| idx.rut_num.get(id as usize).copied())
                .filter(|&r| r > 0);
            if let Some(rn) = sel_rut {
                let fallback = sel_id.map(|id| idx.display_name(id)).unwrap_or("");
                self.ensure_draft_for_rut(rn, fallback);
            }
            let portfolio = sel_rut.and_then(portfolio_fn);
            let (group_pf, manual_edges) = if let Some(rn) = sel_rut {
                let g_ruts = self.group_ruts_for(rn);
                let glabel = format!("Grupo {}", self.entity_label(rn));
                let gpf = if g_ruts.len() > 1 {
                    group_portfolio_fn(&g_ruts, &glabel)
                } else {
                    None
                };
                (gpf, self.manual_edges_for(rn))
            } else {
                (None, Vec::new())
            };
            let detail_ref = self
                .detail_active
                .as_ref()
                .filter(|(id, _)| Some(*id) == sel_id)
                .map(|(_, d)| d);
            let loading = sel_id.is_some() && self.detail_loading_node == sel_id;

            let hud_action = detail_hud::show_detail_hud(
                ctx,
                &mut self.hud_open,
                &idx,
                sel_id,
                detail_ref,
                loading,
                &mut self.chart_tab,
                portfolio.as_ref(),
                group_pf.as_ref(),
                &manual_edges,
                &mut self.entity_draft,
                &mut self.show_props_list,
            );
            if hud_action.focus_property_idx.is_some() {
                portal_action.focus_property_idx = hud_action.focus_property_idx;
            }
            if hud_action.filter_map_by_rut.is_some() {
                portal_action.filter_map_by_rut = hud_action.filter_map_by_rut;
            }
            if hud_action.filter_map_by_ruts.is_some() {
                portal_action.filter_map_by_ruts = hud_action.filter_map_by_ruts.clone();
            }

            if let Some(id) = hud_action.jump_to_node {
                self.person_rut_selected = None;
                self.person_hud_open = false;
                self.canvas.focus_or_add(&idx, id, false);
                self.select_node_for_hud(id);
            }
            if let Some(id) = hud_action.expand_socios {
                self.canvas.expand_node(&idx, id, true, false, 16);
            }
            if let Some(id) = hud_action.expand_participaciones {
                self.canvas.expand_node(&idx, id, false, true, 16);
            }
            if let Some(id) = hud_action.center_node {
                self.canvas.focus_or_add(&idx, id, false);
            }
            pending_hud_actions.push(hud_action);
        }

        // Ficha independiente para persona natural / RUT con propiedades o ficha guardada pero sin empresa en SII
        if let Some(prut) = self.person_rut_selected {
            let rut_fmt = models::format_rut_u32(prut, 0);
            let oname = self
                .custom_entities
                .get(&prut)
                .map(|c| c.display_name.clone())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| owner_name_fn(prut));
            self.ensure_draft_for_rut(prut, oname.as_deref().unwrap_or(""));
            let pf = portfolio_fn(prut);
            let g_ruts = self.group_ruts_for(prut);
            let glabel = format!("Grupo {}", self.entity_label(prut));
            let gpf = if g_ruts.len() > 1 {
                group_portfolio_fn(&g_ruts, &glabel)
            } else {
                None
            };
            let manual_edges = self.manual_edges_for(prut);
            let p_act = detail_hud::show_person_portfolio_hud(
                ctx,
                &mut self.person_hud_open,
                &rut_fmt,
                oname.as_deref(),
                pf.as_ref(),
                gpf.as_ref(),
                &manual_edges,
                &mut self.entity_draft,
                &mut self.show_props_list,
            );
            if p_act.focus_property_idx.is_some() {
                portal_action.focus_property_idx = p_act.focus_property_idx;
            }
            if p_act.filter_map_by_rut.is_some() {
                portal_action.filter_map_by_rut = p_act.filter_map_by_rut;
            }
            if p_act.filter_map_by_ruts.is_some() {
                portal_action.filter_map_by_ruts = p_act.filter_map_by_ruts.clone();
            }
            pending_hud_actions.push(p_act);
        }

        // Aplicar acciones de edición / vínculos manuales / salto por RUT
        for ha in pending_hud_actions {
            if let Some((rn, name, notes)) = ha.save_entity {
                let is_comp = self
                    .index
                    .as_ref()
                    .and_then(|i| i.find_by_rut(rn))
                    .is_some();
                let dv_ch = models::compute_dv(rn);
                let dv_nodots = format!("{rn}-{dv_ch}");
                if sii_vicana::upsert_custom_entity(&self.vicana_db_path, rn, &dv_nodots, &name, &notes, is_comp, true).is_ok() {
                    self.sync_custom_data();
                    portal_action.custom_data_changed = true;
                }
            }
            if let Some((soc, socio, pct)) = ha.add_edge {
                if sii_vicana::upsert_custom_edge(&self.vicana_db_path, soc, socio, pct, "").is_ok() {
                    self.sync_custom_data();
                    self.sync_canvas_custom_graph(portfolio_fn, owner_name_fn);
                    // Mostrar inmediatamente ambos nodos conectados en el lienzo
                    if let Some(idx) = self.index.clone() {
                        let prev_sel = self.canvas.selected_node;
                        let prev_cam = self.canvas.camera_center;
                        let soc_id = self.resolve_node_id(&idx, soc);
                        let socio_id = self.resolve_node_id(&idx, socio);
                        self.canvas.focus_or_add(&idx, soc_id, false);
                        self.canvas.focus_or_add(&idx, socio_id, false);
                        if prev_sel.is_some() {
                            self.canvas.selected_node = prev_sel;
                            self.canvas.camera_center = prev_cam;
                        }
                    }
                    portal_action.custom_data_changed = true;
                }
            }
            if let Some((soc, socio)) = ha.remove_edge {
                if sii_vicana::delete_custom_edge(&self.vicana_db_path, soc, socio).is_ok() {
                    self.sync_custom_data();
                    self.sync_canvas_custom_graph(portfolio_fn, owner_name_fn);
                    portal_action.custom_data_changed = true;
                }
            }
            if let Some(target_rut) = ha.jump_to_rut {
                if let Some(idx) = self.index.clone() {
                    let nid = self.resolve_node_id(&idx, target_rut);
                    self.canvas.focus_or_add(&idx, nid, false);
                    self.select_node_for_hud(nid);
                } else {
                    self.open_and_search_rut(target_rut);
                }
            }
        }

        // ── Floating SII Data Manager Window ─────────────────────────────────
        if self.data_modal_open {
            self.show_data_modal(ctx);
        }
        portal_action
    }

    fn show_data_modal(&mut self, ctx: &egui::Context) {
        let mut open = self.data_modal_open;
        egui::Window::new(RichText::new("Directorio de Empresas SII (2005–2024)").strong().color(theme::ACCENT_FOCUS))
            .open(&mut open)
            .resizable(false)
            .default_width(440.0)
            .frame(
                egui::Frame::NONE
                    .fill(theme::BG_CARD)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_CARD))
                    .corner_radius(CornerRadius::same(theme::RADIUS_WINDOW))
                    .inner_margin(Margin::same(theme::CARD_MARGIN)),
            )
            .show(ctx, |ui| {
                let db_ok = self.db_path.exists();
                let cache_ok = self.cache_path.exists();
                ui.label(
                    RichText::new(if db_ok && cache_ok {
                        "✓ Directorio y red de socios listos en tu computador."
                    } else if db_ok {
                        "⚠ Base de empresas guardada; falta actualizar el buscador rápido."
                    } else {
                        "Aún no se ha descargado el directorio oficial de empresas del SII."
                    })
                    .size(11.5)
                    .color(theme::TEXT_SECONDARY),
                );
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    if !self.ingest_running {
                        if theme::cta_btn(ui, "Descargar y preparar (2005–2024)").clicked() {
                            self.start_ingest(true);
                        }
                        if ui
                            .button("Reordenar archivos guardados")
                            .on_hover_text("Vuelve a procesar los archivos ya descargados sin usar internet")
                            .clicked()
                        {
                            self.start_ingest(false);
                        }
                        if db_ok
                            && ui
                                .button("Actualizar buscador")
                                .on_hover_text("Actualiza solo el índice de búsqueda rápida")
                                .clicked()
                        {
                            self.start_rebuild_index_only();
                        }
                    } else if theme::danger_btn(ui, "Cancelar").clicked() {
                        self.ingest_cancel.store(true, Ordering::Relaxed);
                    }
                });

                if self.ingest_running || self.ingest_progress > 0.0 {
                    ui.add_space(8.0);
                    ui.add(
                        egui::ProgressBar::new(self.ingest_progress)
                            .show_percentage()
                            .text(&self.ingest_status),
                    );
                }

                if let Some(err) = &self.ingest_error {
                    ui.add_space(6.0);
                    ui.colored_label(theme::TEXT_ERROR, err);
                }
            });
        self.data_modal_open = open;
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::B)) {
            self.sidebar_open = !self.sidebar_open;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::D)) {
            self.hud_open = !self.hud_open;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::F)) {
            self.canvas.request_fit();
        }
        if ctx.input(|i| i.key_pressed(egui::Key::E)) {
            if let (Some(idx), Some(sel)) = (self.index.as_ref(), self.canvas.selected_node) {
                self.canvas.expand_node(idx, sel, true, true, 12);
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Delete)) {
            if let Some(sel) = self.canvas.selected_node {
                if node_canvas::is_custom_node(sel)
                    && self.person_rut_selected == Some(node_canvas::custom_node_rut(sel))
                {
                    self.person_hud_open = false;
                }
                self.canvas.remove_node(sel);
            }
        }
    }

    fn start_index_load(&mut self) {
        let (tx, rx) = mpsc::channel();
        let db_path = self.db_path.clone();
        let cache_path = self.cache_path.clone();
        self.index_rx = Some(rx);
        self.index_progress = 0.02;
        self.index_status = "Abriendo directorio de empresas y socios…".into();
        self.index_error = None;

        thread::spawn(move || {
            if !db_path.exists() {
                let _ = tx.send(IndexLoadMsg::Error(
                    "Aún no has descargado el directorio de empresas del SII. Haz clic en «Datos SII» arriba para descargarlo."
                        .into(),
                ));
                return;
            }

            // Fast path: load precompiled binary SoA + CSR cache if signature matches
            if let Ok(Some(cached)) = GraphIndex::load_binary_if_fresh(&cache_path, &db_path) {
                let _ = tx.send(IndexLoadMsg::Ready {
                    index: Arc::new(cached),
                    from_cache: true,
                });
                return;
            }

            // Slow path (once): build from SQLite and save versioned binary cache
            let built = GraphIndex::build_from_sqlite(&db_path, |step, f| {
                let _ = tx.send(IndexLoadMsg::Progress {
                    step: step.to_string(),
                    fraction: f,
                });
            });

            match built {
                Ok(idx) => {
                    if let Ok((sz, mt)) = db_signature(&db_path) {
                        let _ = idx.save_binary(&cache_path, sz, mt);
                    }
                    let _ = tx.send(IndexLoadMsg::Ready {
                        index: Arc::new(idx),
                        from_cache: false,
                    });
                }
                Err(e) => {
                    let _ = tx.send(IndexLoadMsg::Error(e));
                }
            }
        });
    }

    fn start_rebuild_index_only(&mut self) {
        let _ = std::fs::remove_file(&self.cache_path);
        self.index = None;
        self.start_index_load();
    }

    fn poll_index(&mut self, ctx: &egui::Context) {
        let mut ready = false;
        if let Some(rx) = &self.index_rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    IndexLoadMsg::Progress { step, fraction } => {
                        self.index_status = step;
                        self.index_progress = fraction;
                    }
                    IndexLoadMsg::Ready {
                        index,
                        from_cache,
                    } => {
                        self.regions_norm = index.regions.iter().map(|s| normalize_ascii_upper(s)).collect();
                        self.rubros_norm = index.rubros.iter().map(|s| normalize_ascii_upper(s)).collect();
                        self.comunas_norm = index.comunas.iter().map(|s| normalize_ascii_upper(s)).collect();
                        self.index = Some(index);
                        self.index_from_cache = from_cache;
                        self.index_progress = 1.0;
                        self.index_status = "Índice listo".into();
                        self.index_error = None;
                        self.custom_graph_dirty = true;
                        ready = true;
                    }
                    IndexLoadMsg::Error(e) => {
                        self.index_error = Some(e);
                        ready = true;
                    }
                }
            }
            if !ready {
                ctx.request_repaint_after(Duration::from_millis(60));
            }
        }
        if ready {
            self.index_rx = None;
            if self.index.is_some() {
                if let Some(rn) = self.pending_exact_rut.take() {
                    self.open_and_search_rut(rn);
                } else {
                    self.spawn_search_now();
                }
            }
        }
    }

    fn mark_search_dirty(&mut self) {
        self.search_dirty = true;
        self.search_dirty_at = Some(Instant::now());
    }

    fn maybe_spawn_search(&mut self, ctx: &egui::Context) {
        if !self.search_dirty {
            return;
        }
        let elapsed = self
            .search_dirty_at
            .map(|t| t.elapsed())
            .unwrap_or(Duration::from_millis(100));
        if elapsed >= Duration::from_millis(60) {
            self.spawn_search_now();
        } else {
            ctx.request_repaint_after(Duration::from_millis(25));
        }
    }

    fn spawn_search_now(&mut self) {
        self.search_dirty = false;
        self.search_dirty_at = None;
        self.not_found_notice = None;
        self.pending_exact_rut = None;
        let Some(index) = self.index.clone() else {
            return;
        };

        // Cancel any previous in-flight search immediately
        self.search_cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = cancel.clone();
        self.search_gen = self.search_gen.wrapping_add(1);
        let gen = self.search_gen;
        let filter = self.filter.clone();

        let (tx, rx) = mpsc::channel();
        self.search_rx = Some(rx);
        self.search_running = true;

        thread::spawn(move || {
            let t0 = Instant::now();
            let (hits, total) = index.search(&filter, &cancel);
            let _ = tx.send(SearchDoneMsg {
                gen,
                hits,
                total,
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            });
        });
    }

    fn poll_search(&mut self, ctx: &egui::Context) {
        let mut got = false;
        let mut fallback_to_run: Option<String> = None;
        let mut auto_focus_id: Option<u32> = None;

        if let Some(rx) = &self.search_rx {
            if let Ok(msg) = rx.try_recv() {
                got = true;
                if msg.gen == self.search_gen {
                    self.search_running = false;
                    if msg.hits.is_empty() {
                        if let Some(fb) = self.pending_fallback_query.take() {
                            fallback_to_run = Some(fb);
                        } else {
                            if self.auto_focus_first_hit {
                                self.auto_focus_first_hit = false;
                                self.canvas.selected_node = None;
                                self.detail_active = None;
                                self.detail_loading_node = None;
                                self.detail_rx = None;
                                self.hud_open = false;
                                let q = self.filter.query.trim();
                                if !q.is_empty() {
                                    self.not_found_notice = Some(format!(
                                        "No se encontraron resultados para \"{q}\" en la base de empresas/sociedades SII."
                                    ));
                                }
                            }
                            self.search_results = msg.hits;
                            self.total_matches = msg.total;
                            self.last_search_ms = Some(msg.elapsed_ms);
                        }
                    } else {
                        if self.auto_focus_first_hit {
                            self.auto_focus_first_hit = false;
                            self.pending_fallback_query = None;
                            auto_focus_id = Some(msg.hits[0]);
                        }
                        self.search_results = msg.hits;
                        self.total_matches = msg.total;
                        self.last_search_ms = Some(msg.elapsed_ms);
                    }
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(16));
            }
        }
        if got {
            self.search_rx = None;
        }
        if let Some(fb) = fallback_to_run {
            self.filter.query = fb;
            self.spawn_search_now();
        } else if let Some(id) = auto_focus_id {
            if let Some(idx) = self.index.as_ref() {
                self.canvas.focus_or_add(idx, id, true);
                self.select_node_for_hud(id);
            }
        }
    }

    fn select_node_for_hud(&mut self, node_id: u32) {
        if node_canvas::is_custom_node(node_id) {
            let rn = node_canvas::custom_node_rut(node_id);
            self.hud_open = false;
            self.detail_active = None;
            self.detail_loading_node = None;
            self.person_rut_selected = Some(rn);
            self.person_hud_open = true;
            return;
        }
        self.person_rut_selected = None;
        self.person_hud_open = false;
        self.hud_open = true;
        if let Some(cached) = self.detail_lru.get(node_id).cloned() {
            self.detail_active = Some((node_id, cached));
            self.detail_loading_node = None;
            return;
        }
        let Some(idx) = self.index.as_ref() else {
            return;
        };
        if !idx.is_company(node_id) {
            self.detail_active = None;
            self.detail_loading_node = None;
            return;
        }
        let rut_digits = idx.rut_num[node_id as usize].to_string();
        let db_path = self.db_path.clone();
        let (tx, rx) = mpsc::channel();
        self.detail_rx = Some(rx);
        self.detail_loading_node = Some(node_id);

        thread::spawn(move || {
            let detail = DetailDatabase::open_readonly(&db_path)
                .and_then(|db| db.get_company_detail(&rut_digits));
            let _ = tx.send(DetailDoneMsg { node_id, detail });
        });
    }

    fn poll_detail(&mut self, ctx: &egui::Context) {
        let mut done = false;
        if let Some(rx) = &self.detail_rx {
            if let Ok(msg) = rx.try_recv() {
                done = true;
                if let Ok(Some(detail)) = msg.detail {
                    self.detail_lru.insert(msg.node_id, detail.clone());
                    if self.canvas.selected_node == Some(msg.node_id) {
                        self.detail_active = Some((msg.node_id, detail));
                    }
                }
                if self.detail_loading_node == Some(msg.node_id) {
                    self.detail_loading_node = None;
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(25));
            }
        }
        if done {
            self.detail_rx = None;
        }
    }

    fn start_ingest(&mut self, download: bool) {
        if self.ingest_running {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.ingest_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.ingest_rx = Some(rx);
        self.ingest_running = true;
        self.ingest_progress = 0.01;
        self.ingest_status = "Iniciando…".into();
        self.ingest_error = None;

        let db_path = self.db_path.clone();
        let cache_path = self.cache_path.clone();
        let sii_dir = self.sii_raw_dir.clone();
        thread::spawn(move || {
            let res = if download {
                sii_downloader::download_and_ingest(
                    &db_path,
                    &cache_path,
                    &sii_dir,
                    false,
                    Some(tx.clone()),
                    cancel,
                )
            } else {
                sii_downloader::ingest_local_dir(
                    &db_path,
                    &cache_path,
                    &sii_dir,
                    Some(tx.clone()),
                    cancel,
                )
            };
            if let Err(e) = res {
                let _ = tx.send(IngestMessage::Error { error: e });
            }
        });
    }

    fn poll_ingest(&mut self, ctx: &egui::Context) {
        let mut finished = false;
        if let Some(rx) = &self.ingest_rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    IngestMessage::Progress { step, fraction } => {
                        self.ingest_status = step;
                        self.ingest_progress = fraction;
                    }
                    IngestMessage::Finished { message } => {
                        self.ingest_status = message;
                        self.ingest_progress = 1.0;
                        self.ingest_running = false;
                        finished = true;
                    }
                    IngestMessage::Error { error } => {
                        self.ingest_error = Some(error);
                        self.ingest_running = false;
                    }
                }
            }
            if self.ingest_running {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
        }
        if finished {
            self.ingest_rx = None;
            self.start_index_load();
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
