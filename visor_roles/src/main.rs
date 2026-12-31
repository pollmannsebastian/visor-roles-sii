#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

mod calc;
mod catastro;
mod chile;
mod clima;
mod clipboard;
mod data;
mod edits;
mod entorno;
mod etl_catastro;
mod etl_entorno;
mod etl_sii;
mod export;
mod geo;
mod notes;
mod paths;
mod portal_empresas;
mod render;
mod setup_ui;
mod sii_vicana;
mod spatial;
mod suelos;
mod terreno;
mod tiles;

use calc::CalculatorState;
use chile::{region_for_comuna, REGIONS};
use clima::{draw_climate_filters_ui, ClimaStore, ClimateFilterState};
use clipboard::ClipboardHistory;
use export::{export_kml_or_kmz, export_xlsx, ExportFormat, ExtraExportStores};
use paths::AppPaths;
use setup_ui::SetupState;
use suelos::{draw_soil_filters_ui, format_soil_label, soil_color, SoilFilterState, SoilStore};
use catastro::{
    draw_catastro_filters_ui, CatastroFilterIndex, CatastroFilterState, CatastroPopupState,
    CatastroRemateRef, CatastroStore, SelectedRoleContext, SiblingIndex, SiblingReason,
    NO_VAR_X10,
};
use data::{destino_nombre, formatear_area, formatear_clp, point_in_ring, Dataset, PolyPart};
use edits::{build_geom_edit_from_merc, compute_area_m2_from_merc, MetaEdit, UserEdits};
use entorno::{
    draw_entorno_filters_ui, format_remate_short, EntornoFilterState, EntornoStore,
};
use eframe::egui::{
    self, Align2, Color32, FontId, Key, Painter, Pos2, Rect, RichText, Sense, Stroke,
};
use geo::{
    chile_mercator_bounds, mercator_to_lonlat, tile_bounds_rel, world_abs_to_tile_xy, Camera,
    MERCATOR_R,
};
use notes::{default_folder_colors, NotesStore};
use portal_empresas::PortalEmpresasState;
use render::{CachedLabel, LabelPlacer, MeshBatch, RetainedSceneCache, ScreenDotGrid};
use sii_vicana::VicanaRolInfo;
use spatial::{comuna_bit, destino_bit_char, destino_bit_u16, QueryFilter, QueryOutput};
use terreno::{draw_terreno_filters_ui, TerrenoFilterState, TerrenoStore};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::Instant;
use tiles::{BaseMap, TileKey, TileManager};

const MAX_TRI_CACHE: usize = 24_000;
const MAX_LABELS_PER_FRAME: usize = 220;
const MAX_UNDO_STEPS: usize = 100;
const AUTOSAVE_DEBOUNCE_MS: u64 = 350;
const UNCLASSIFIED_COLOR_KEY: &str = "__UNCLASSIFIED_ROLES__";
const UNCLASSIFIED_FOLDER_ID: u16 = u16::MAX;
const NO_NAME: u32 = u32::MAX;
const FLAG_CUSTOM_GEOM: u8 = 1;

const STANDARD_FOLDERS: &[&str] = &[
    "Roles",
    "Favoritos",
    "En estudio",
    "Conocidos",
    "En venta/Terrenos",
    "En venta/Campos",
    "En venta/Locales",
    "En venta/Casas",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolMode {
    Browse,
    MergeSelect,
    EditShape,
    Ruler,
}

/// Metadatos compactos de renderizado por propiedad (8 bytes -> 8 propiedades por línea de caché).
/// Elimina el 100% de las asignaciones `String` y búsquedas `HashMap` en el bucle de render.
#[derive(Clone, Copy)]
struct PropRenderMeta {
    folder_id: u16,
    flags: u8,
    _pad: u8,
    name_idx: u32,
}

#[derive(Clone, Copy)]
struct FolderStyleSlot {
    stroke: Color32,
    fill: Color32,
    enabled: bool,
}

#[derive(Clone, Copy)]
struct VisibilityView<'a> {
    filters_bypassed: bool,
    props: &'a [data::Property],
    comuna_enabled: &'a [bool],
    active_destino_mask: u32,
    avaluo_min: u64,
    avaluo_max: u64,
    render_meta: &'a [PropRenderMeta],
    show_unclassified_roles: bool,
    folder_palette: &'a [FolderStyleSlot],
    area_min_m2: f32,
    area_max_m2: f32,
    custom_geom_by_idx: &'a HashMap<u32, String>,
    edits_geoms: &'a HashMap<String, edits::GeomEdit>,
    cat_active: bool,
    cat_idx: &'a CatastroFilterIndex,
    cat_filter: &'a CatastroFilterState,
    env_active: bool,
    entorno: &'a EntornoStore,
    env_filter: &'a EntornoFilterState,
    terr_active: bool,
    hidro_active: bool,
    terreno: &'a TerrenoStore,
    terr_filter: &'a TerrenoFilterState,
    rut_filter_active: bool,
    rut_filter_set: &'a HashSet<u32>,
    soil_active: bool,
    suelos: &'a SoilStore,
    soil_filter: &'a SoilFilterState,
    clima_active: bool,
    clima_prop_cache: &'a [[f32; 2]],
    clima_filter: &'a ClimateFilterState,
}

impl<'a> VisibilityView<'a> {
    #[inline(always)]
    fn is_visible(&self, idx: u32) -> bool {
        if self.filters_bypassed {
            return true;
        }
        let p = &self.props[idx as usize];
        if !self.comuna_enabled.get(p.comuna_idx as usize).copied().unwrap_or(true) {
            return false;
        }
        if self.active_destino_mask != u32::MAX
            && (destino_bit_u16(p.destino) & self.active_destino_mask) == 0
        {
            return false;
        }
        if p.avaluo < self.avaluo_min || p.avaluo > self.avaluo_max {
            return false;
        }
        let rm = self.render_meta[idx as usize];
        if rm.folder_id == UNCLASSIFIED_FOLDER_ID {
            if !self.show_unclassified_roles {
                return false;
            }
        } else if !self.folder_palette.get(rm.folder_id as usize).map_or(true, |s| s.enabled) {
            return false;
        }
        if self.area_min_m2 > 0.0 || self.area_max_m2.is_finite() {
            let area = if (rm.flags & FLAG_CUSTOM_GEOM) != 0 {
                self.custom_geom_by_idx
                    .get(&idx)
                    .and_then(|r| self.edits_geoms.get(r))
                    .map_or(p.area_m2, |ge| ge.area_m2)
            } else {
                p.area_m2
            };
            if area < self.area_min_m2 || area > self.area_max_m2 {
                return false;
            }
        }
        if self.cat_active {
            if let Some(cm) = self.cat_idx.get(idx) {
                if !self.cat_filter.matches(cm) {
                    return false;
                }
            } else {
                return false;
            }
        }
        if self.env_active {
            if let Some(em) = self.entorno.prop(idx) {
                if !self.env_filter.matches(em) {
                    return false;
                }
            } else {
                return false;
            }
        }
        if self.terr_active {
            if let Some(st) = self.terreno.prop(idx) {
                if !self.terr_filter.matches_terreno(st) {
                    return false;
                }
            } else {
                return false;
            }
        }
        if self.hidro_active {
            if let Some(dm) = self.terreno.dist_rio(idx) {
                if !self.terr_filter.matches_hidro(dm) {
                    return false;
                }
            } else {
                return false;
            }
        }
        if self.rut_filter_active && !self.rut_filter_set.contains(&idx) {
            return false;
        }
        if self.soil_active && !self.soil_filter.matches(self.suelos.get(idx)) {
            return false;
        }
        if self.clima_active {
            if let Some(&pair) = self.clima_prop_cache.get(idx as usize) {
                if !self.clima_filter.matches_pair(pair) {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    }
}

/// Caché compacta de triangulación: guarda índices `u16` (la mitad de RAM) cuando verts <= 65535.
enum TriIndices {
    U16(Vec<u16>),
    U32(Vec<u32>),
}

impl TriIndices {
    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            TriIndices::U16(v) => v.is_empty(),
            TriIndices::U32(v) => v.is_empty(),
        }
    }
}

/// Buffers scratch reutilizables para que el renderizado haga ~0 asignaciones de heap por cuadro.
struct RenderScratch {
    bvh_stack: Vec<usize>,
    pick_stack: Vec<usize>,
    query_out: QueryOutput,
    unclassified_ids: Vec<u32>,
    classified_ids: Vec<u32>,
    screen_pts: Vec<Pos2>,
    dot_grid: ScreenDotGrid,
    label_placer: LabelPlacer,
    tri_coords: Vec<f64>,
    tri_holes: Vec<usize>,
}

impl RenderScratch {
    fn new() -> Self {
        Self {
            bvh_stack: Vec::with_capacity(256),
            pick_stack: Vec::with_capacity(128),
            query_out: QueryOutput::with_capacity(8192),
            unclassified_ids: Vec::with_capacity(8192),
            classified_ids: Vec::with_capacity(2048),
            screen_pts: Vec::with_capacity(128),
            dot_grid: ScreenDotGrid::new(Rect::from_min_size(Pos2::ZERO, egui::vec2(64.0, 64.0)), 3.0),
            label_placer: LabelPlacer::new(MAX_LABELS_PER_FRAME),
            tri_coords: Vec::with_capacity(256),
            tri_holes: Vec::with_capacity(8),
        }
    }
}

#[derive(Clone, Default)]
struct MergeDraft {
    open: bool,
    name: String,
    folder: String,
    new_folder: String,
    desc: String,
    links_text: String,
}

#[derive(Clone)]
struct BulkEditDraft {
    open: bool,
    apply_name: bool,
    name: String,
    apply_folder: bool,
    folder: String,
    new_folder: String,
    apply_desc: bool,
    desc: String,
    apply_links: bool,
    links_text: String,
}

impl Default for BulkEditDraft {
    fn default() -> Self {
        Self {
            open: false,
            apply_name: true,
            name: String::new(),
            apply_folder: true,
            folder: "Conocidos".into(),
            new_folder: String::new(),
            apply_desc: false,
            desc: String::new(),
            apply_links: false,
            links_text: String::new(),
        }
    }
}

fn run_headless_etl(args: &[String]) -> i32 {
    let mut region_roman: Option<String> = None;
    let mut extra_comunas: Vec<String> = Vec::new();
    let mut force = false;
    let mut do_catastro = true;
    let mut do_entorno = true;
    let mut do_terreno = false;
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--etl-region" => {
                if let Some(val) = args.get(i + 1) {
                    region_roman = Some(val.trim().to_ascii_uppercase());
                    i += 1;
                }
            }
            "--add-comuna" => {
                if let Some(val) = args.get(i + 1) {
                    for part in val.split(',') {
                        let t = part.trim();
                        if !t.is_empty() {
                            extra_comunas.push(t.to_owned());
                        }
                    }
                    i += 1;
                }
            }
            "--force" => force = true,
            "--no-catastro" => do_catastro = false,
            "--no-entorno" => do_entorno = false,
            "--terreno" => do_terreno = true,
            _ => {}
        }
        i += 1;
    }
    let Some(reg_r) = region_roman else {
        eprintln!("Uso: visor_roles.exe --etl-region <ROMAN> [--add-comuna <NOMBRE,...>] [--force] [--no-catastro] [--no-entorno]");
        return 2;
    };
    let Some(reg_idx) = REGIONS.iter().position(|r| r.roman.eq_ignore_ascii_case(&reg_r)) else {
        eprintln!("Región inválida: {reg_r}");
        return 2;
    };
    let mut chosen: Vec<&'static chile::ComunaMeta> = chile::COMUNAS
        .iter()
        .filter(|c| c.region_idx as usize == reg_idx)
        .collect();
    for ec in &extra_comunas {
        let norm = chile::normalize_name(ec);
        if let Some(cm) = chile::COMUNAS.iter().find(|c| c.norm == norm) {
            if !chosen.iter().any(|x| x.slug == cm.slug && x.region_idx == cm.region_idx) {
                chosen.push(cm);
            }
        } else {
            eprintln!("AVISO: comuna no encontrada en catálogo: {ec}");
        }
    }
    if chosen.is_empty() {
        eprintln!("No hay comunas para la región {reg_r}");
        return 1;
    }
    let paths = AppPaths::resolve();
    paths.ensure_dirs();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let (tx, rx) = std::sync::mpsc::channel();
    let log_thread = std::thread::spawn(move || {
        while let Ok(ev) = rx.recv() {
            match ev {
                etl_sii::EtlProgress::Stage { label, frac } => {
                    println!("[{:>3}%] {label}", (frac * 100.0).round() as u32);
                }
                etl_sii::EtlProgress::Log(msg) => println!("{msg}"),
                etl_sii::EtlProgress::Done { message, .. } => println!("DONE: {message}"),
            }
        }
    });

    let t_all = Instant::now();
    println!(
        "=== ETL Sharded Rust: Region {} ({}) + {:?} — {} comunas ===",
        REGIONS[reg_idx].roman,
        REGIONS[reg_idx].name,
        extra_comunas,
        chosen.len()
    );
    let t0 = Instant::now();
    let active = match etl_sii::build_comuna_roles_shards(
        &chosen,
        &paths.sii_zips_dir,
        &paths.comunas_dir(),
        &paths.active_comunas_json(),
        force,
        &cancel,
        &tx,
    ) {
        Ok((list, _ch)) => list,
        Err(e) => {
            eprintln!("ERROR shards SII: {e}");
            drop(tx);
            let _ = log_thread.join();
            return 1;
        }
    };
    println!("--> Etapa SII shards: {:.2}s", t0.elapsed().as_secs_f64());

    if do_catastro && etl_catastro::count_raw_catastro_files(&paths.catastros_dir) > 0 {
        let tc = Instant::now();
        if let Err(e) = etl_catastro::build_catastro_comuna_shards(
            &paths.catastros_dir,
            &paths.comunas_dir(),
            &active,
            &paths.catastro_slices_v2_dir(),
            force,
            &cancel,
            &tx,
        ) {
            eprintln!("ERROR catastro shards: {e}");
            drop(tx);
            let _ = log_thread.join();
            return 1;
        }
        println!("--> Etapa Catastro shards: {:.2}s", tc.elapsed().as_secs_f64());
    }

    if do_entorno {
        let te = Instant::now();
        if let Err(e) = etl_entorno::build_entorno_comuna_shards(
            &paths.comunas_dir(),
            &active,
            &paths.entorno_dir,
            &paths.entorno_http_cache_dir(),
            true,
            true,
            true,
            force,
            &cancel,
            &tx,
        ) {
            eprintln!("AVISO entorno shards: {e}");
        }
        println!("--> Etapa Entorno shards: {:.2}s", te.elapsed().as_secs_f64());
    }

    if do_terreno {
        let tt = Instant::now();
        if let Err(e) = terreno::build_terreno_hidro_comuna_shards(
            &paths.comunas_dir(),
            &active,
            &paths.dem_cache_dir(),
            true,
            true,
            force,
            &cancel,
            &tx,
        ) {
            eprintln!("AVISO terreno/hidro shards: {e}");
        }
        println!("--> Etapa Terreno/Hidrografía DGA shards: {:.2}s", tt.elapsed().as_secs_f64());
    }

    drop(tx);
    let _ = log_thread.join();
    println!("=== ETL Total: {:.2}s ===", t_all.elapsed().as_secs_f64());
    0
}

fn load_all_stores(
    paths: &AppPaths,
) -> (
    Dataset,
    NotesStore,
    CatastroStore,
    EntornoStore,
    TerrenoStore,
    bool,
) {
    let notes_path = paths.notas_bin();
    let active_opt = data::load_active_comunas(&paths.active_comunas_json());
    if let Some(active) = active_opt {
        let comunas_dir = paths.comunas_dir();
        let bvh_cache = paths.bvh_cache_path();
        let (dataset, notes, catastro) = std::thread::scope(|s| {
            let h_notes = s.spawn(|| {
                if notes_path.exists() {
                    NotesStore::load(&notes_path).unwrap_or_else(|_| NotesStore::empty())
                } else {
                    NotesStore::empty()
                }
            });
            let h_cat = s.spawn(|| CatastroStore::open_sharded(&comunas_dir, &active));
            let ds = Dataset::load_comuna_shards(&comunas_dir, &active, &bvh_cache)
                .unwrap_or_else(|err| {
                    eprintln!("Aviso: no se cargaron shards SII ({err})");
                    Dataset::empty()
                });
            (
                ds,
                h_notes.join().unwrap_or_else(|_| NotesStore::empty()),
                h_cat.join().unwrap_or_else(|_| CatastroStore::empty()),
            )
        });
        let entorno = EntornoStore::load_comuna_shards(
            &comunas_dir,
            &active,
            dataset.origin_mx,
            dataset.origin_my,
        );
        let terreno = TerrenoStore::load_sharded(&comunas_dir, &active, &dataset);
        return (dataset, notes, catastro, entorno, terreno, false);
    }

    // Fallback legado: roles.bin / catastro.bin / entorno_v2.bin
    let data_path = paths.roles_bin();
    let is_first_run = !data_path.exists();
    let entorno_path = paths.entorno_bin();
    let catastro_path = paths.catastro_bin();
    let (dataset, notes, catastro, mut entorno) = std::thread::scope(|s| {
        let h_notes = s.spawn(|| {
            if notes_path.exists() {
                NotesStore::load(&notes_path).unwrap_or_else(|_| NotesStore::empty())
            } else {
                NotesStore::empty()
            }
        });
        let h_cat = s.spawn(|| {
            if catastro_path.exists() {
                CatastroStore::open(&catastro_path).unwrap_or_else(|_| CatastroStore::empty())
            } else {
                CatastroStore::empty()
            }
        });
        let h_env = s.spawn(|| {
            if entorno_path.exists() {
                EntornoStore::load(&entorno_path).unwrap_or_else(|_| EntornoStore::empty())
            } else {
                EntornoStore::empty()
            }
        });
        let ds = if !is_first_run {
            match Dataset::load(&data_path) {
                Ok(d) => d,
                Err(err) => {
                    eprintln!("Aviso: no se cargó roles.bin ({err})");
                    Dataset::empty()
                }
            }
        } else {
            Dataset::empty()
        };
        (
            ds,
            h_notes.join().unwrap_or_else(|_| NotesStore::empty()),
            h_cat.join().unwrap_or_else(|_| CatastroStore::empty()),
            h_env.join().unwrap_or_else(|_| EntornoStore::empty()),
        )
    });
    entorno.align_with_dataset(dataset.origin_mx, dataset.origin_my, dataset.props.len());
    (dataset, notes, catastro, entorno, TerrenoStore::empty(), is_first_run)
}

fn run_headless_empresas_local() -> i32 {
    let paths = AppPaths::resolve();
    paths.ensure_dirs();
    let t0 = Instant::now();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let log_thread = std::thread::spawn(move || {
        while let Ok(msg) = rx.recv() {
            match msg {
                portal_empresas::sii_downloader::IngestMessage::Progress { step, fraction } => {
                    println!("[{:5.1}%] {step}", fraction * 100.0);
                }
                portal_empresas::sii_downloader::IngestMessage::Finished { message } => {
                    println!("OK: {message}");
                }
                portal_empresas::sii_downloader::IngestMessage::Error { error } => {
                    eprintln!("ERR: {error}");
                }
            }
        }
    });
    let res = portal_empresas::sii_downloader::ingest_local_dir(
        &paths.empresas_db_path(),
        &paths.empresas_graph_cache_path(),
        &paths.empresas_sii_raw_dir(),
        Some(tx),
        cancel,
    );
    let _ = log_thread.join();
    match res {
        Ok(()) => {
            println!(
                "=== Portal Empresas listo en {:.2}s ===",
                t0.elapsed().as_secs_f64()
            );
            0
        }
        Err(e) => {
            eprintln!("ERROR Portal Empresas: {e}");
            1
        }
    }
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--etl-region") {
        let code = run_headless_etl(&args);
        std::process::exit(code);
    }
    if args.iter().any(|a| a == "--ingest-empresas-local") {
        let code = run_headless_empresas_local();
        std::process::exit(code);
    }

    let paths = AppPaths::resolve();
    paths.ensure_dirs();
    let edits_path = paths.edits_file();

    let (dataset, mut notes, catastro, entorno, terreno, is_first_run) = load_all_stores(&paths);

    let edits = UserEdits::load(&edits_path, dataset.origin_mx, dataset.origin_my);
    notes.ensure_folder("Roles");
    for &fname in STANDARD_FOLDERS {
        if fname != "Roles" && !edits.hidden_folders.iter().any(|h| h == fname) {
            notes.ensure_folder(fname);
        }
    }
    for fname in &edits.folder_order {
        if !edits.hidden_folders.iter().any(|h| h == fname) {
            notes.ensure_folder(fname);
        }
    }
    for m in edits.meta.values() {
        if !m.folder.is_empty() && !edits.hidden_folders.iter().any(|h| h == &m.folder) {
            notes.ensure_folder(&m.folder);
        }
    }
    for g in &edits.groups {
        if !g.folder.is_empty() && !edits.hidden_folders.iter().any(|h| h == &g.folder) {
            notes.ensure_folder(&g.folder);
        }
    }
    for (fname, &((lr, lg, lb), fill)) in &edits.folder_colors {
        if fname != UNCLASSIFIED_COLOR_KEY && !edits.hidden_folders.iter().any(|h| h == fname) {
            notes.set_folder_colors(fname, Color32::from_rgb(lr, lg, lb), fill);
        }
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Visor de Roles Prediales — SII Chile (Versión 4)")
        .with_inner_size([1460.0, 880.0])
        .with_min_inner_size([900.0, 560.0]);
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Visor de Roles Prediales V4",
        options,
        Box::new(move |cc| {
            Ok(Box::new(VisorApp::new(
                cc,
                paths,
                dataset,
                notes,
                edits,
                edits_path,
                catastro,
                entorno,
                terreno,
                is_first_run,
            )))
        }),
    )
}

fn load_app_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../assets/icon.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn setup_modern_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.5);
    style.spacing.button_padding = egui::vec2(9.0, 5.0);
    style.spacing.window_margin = egui::Margin::same(12);
    style.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(5);
    style.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(5);
    style.visuals.widgets.active.corner_radius = egui::CornerRadius::same(5);
    style.visuals.window_corner_radius = egui::CornerRadius::same(8);
    style.visuals.panel_fill = Color32::from_rgb(18, 24, 34);
    style.visuals.extreme_bg_color = Color32::from_rgb(12, 16, 24);
    ctx.set_style(style);
}

struct PendingNrfCapture {
    prop_idx: u32,
    rut_num: u32,
    rut_dv: String,
    last_seq: u32,
    opened_at: Instant,
    candidate_name: Option<String>,
}

struct VisorApp {
    paths: AppPaths,
    setup: SetupState,
    hide_all_polygons: bool,
    comuna_search: String,
    dataset: Dataset,
    notes: NotesStore,
    edits: UserEdits,
    edits_path: PathBuf,
    catastro: CatastroStore,
    catastro_filter_idx: CatastroFilterIndex,
    catastro_filter: CatastroFilterState,
    catastro_popup: CatastroPopupState,
    entorno: EntornoStore,
    entorno_filter: EntornoFilterState,
    terreno: TerrenoStore,
    terreno_filter: TerrenoFilterState,
    show_terrain_slope: bool,
    show_terrain_relief: bool,
    show_rios_dga: bool,
    terrain_alpha: f32,
    suelos: SoilStore,
    soil_filter: SoilFilterState,
    show_soil_overlay: bool,
    clima: ClimaStore,
    clima_prop_cache: Vec<[f32; 2]>,
    clima_filter: ClimateFilterState,
    vicana_cache: HashMap<u32, VicanaRolInfo>,
    vicana_rx: Option<std::sync::mpsc::Receiver<(u32, Result<VicanaRolInfo, String>)>>,
    vicana_batch_rx: Option<std::sync::mpsc::Receiver<(u32, VicanaRolInfo)>>,
    vicana_pdf_rx: Option<std::sync::mpsc::Receiver<Result<PathBuf, String>>>,
    vicana_loading: Option<u32>,
    vicana_msg: Option<String>,
    pending_nrf_capture: Option<PendingNrfCapture>,
    rut_to_props: HashMap<u32, Vec<u32>>,
    prop_to_rut: HashMap<u32, String>,
    rut_owner_names: HashMap<u32, String>,
    filter_by_rut: Option<u32>,
    filter_by_rut_label: String,
    filter_by_rut_set: HashSet<u32>,
    show_assign_filtered_modal: bool,
    assign_filtered_folder: String,
    assign_filtered_new_folder: String,
    assign_filtered_skip_existing: bool,
    siblings: SiblingIndex,
    siblings_expanded: bool,
    show_urban_limit: bool,
    show_wetlands: bool,
    show_prc_risk: bool,
    show_remates: bool,
    // Tablas planas O(1) de renderizado (cero Strings / cero HashMap en draw_polygons)
    render_meta: Vec<PropRenderMeta>,
    resolved_names: Vec<String>,
    folder_palette: Vec<FolderStyleSlot>,
    custom_geom_by_idx: HashMap<u32, String>,
    custom_geom_list: Vec<u32>,
    data_edit_gen: u64,
    // Filtros
    folder_enabled: HashMap<String, bool>,
    show_unclassified_roles: bool,
    filters_bypassed: bool,
    comuna_enabled: Vec<bool>,
    active_comuna_mask: u64,
    destino_enabled: Vec<bool>,
    active_destino_mask: u32,
    avaluo_min_str: String,
    avaluo_max_str: String,
    avaluo_min: u64,
    avaluo_max: u64,
    area_unit_ha: bool,
    area_min_str: String,
    area_max_str: String,
    area_min_m2: f32,
    area_max_m2: f32,
    filtered_match_count: Option<usize>,
    // Ventanas pop-up desacoplables de filtros (al cerrar vuelven al panel izquierdo)
    popout_folders: bool,
    popout_comunas: bool,
    popout_filters: bool,
    // Visualización
    base_map: BaseMap,
    show_outline: bool,
    show_fill: bool,
    show_labels: bool,
    fill_opacity: f32,
    outline_width: f32,
    show_sidebar: bool,
    show_color_settings: bool,
    show_manage_folders: bool,
    manage_new_folder: String,
    renaming_folder: Option<(String, String)>,
    confirm_delete_folder: Option<String>,
    manage_folder_error: Option<String>,
    colors_dirty: bool,
    unclassified_stroke: [u8; 3],
    unclassified_fill: [u8; 4],
    // Cámara / Tile engine / Caché GPU retenida
    tiles: TileManager,
    camera: Camera,
    needs_initial_fit: bool,
    last_map_rect: Rect,
    scene_cache: RetainedSceneCache,
    scratch: RenderScratch,
    tri_cache: HashMap<u32, TriIndices>,
    // Interacción & herramientas
    mode: ToolMode,
    search_query: String,
    search_results: Vec<u32>,
    selected: Option<u32>,
    hovered: Option<u32>,
    last_hover_pos: Option<Pos2>,
    multi_selected: Vec<u32>,
    // Edición de ficha / lote / fusión
    new_folder_input: String,
    new_link_input: String,
    merge_draft: MergeDraft,
    bulk_draft: BulkEditDraft,
    // Undo & auto-guardado
    undo_stack: Vec<UserEdits>,
    edits_dirty: bool,
    last_edit_at: Option<Instant>,
    last_undo_tag: Option<(String, Instant)>,
    // Edición de vértices
    editing_rol: Option<String>,
    editing_prop_idx: Option<u32>,
    editing_ring: Vec<[f32; 2]>,
    dragging_vertex: Option<usize>,
    // Regla de medición, calculadora y portapapeles emergentes
    ruler_pts: Vec<[f32; 2]>,
    ruler_dragging: Option<usize>,
    calc: CalculatorState,
    clipboard: ClipboardHistory,
    portal_empresas: PortalEmpresasState,
    // Telemetría / estado
    cursor_latlon: Option<(f64, f64)>,
    drag_distance: f32,
    press_pos: Option<Pos2>,
    press_in_map: bool,
    frame_ms: f32,
    visible_count: usize,
    classified_role_count: usize,
    drawn_polys: usize,
    drawn_dots: usize,
    cache_hit: bool,
    status_msg: Option<String>,
    catastro_idx_rx: Option<std::sync::mpsc::Receiver<(CatastroFilterIndex, SiblingIndex)>>,
}

impl VisorApp {
    #[allow(clippy::too_many_arguments)]
    fn new(
        cc: &eframe::CreationContext<'_>,
        paths: AppPaths,
        dataset: Dataset,
        notes: NotesStore,
        edits: UserEdits,
        edits_path: PathBuf,
        catastro: CatastroStore,
        entorno: EntornoStore,
        terreno: TerrenoStore,
        is_first_run: bool,
    ) -> Self {
        setup_modern_theme(&cc.egui_ctx);
        let mut setup = SetupState::new(is_first_run, &[]);
        if !dataset.comunas.is_empty() {
            let names: Vec<String> = dataset.comunas.iter().map(|c| c.name.clone()).collect();
            setup.preselect_by_names(&names);
        }
        let comuna_enabled = vec![true; dataset.comunas.len()];
        let destino_enabled = vec![true; dataset.destinos.len()];
        let mut folder_enabled = HashMap::new();
        for f in &notes.folders {
            folder_enabled.insert(f.name.clone(), true);
        }

        let cache_dir = paths.cache_tiles_dir.clone();

        let tiles = TileManager::new(cache_dir, cc.egui_ctx.clone());
        let (min_x, min_y, max_x, max_y) = dataset.global_bounds;
        let camera = Camera::new(
            0.5 * (min_x as f64 + max_x as f64),
            0.5 * (min_y as f64 + max_y as f64),
            10.5,
        );

        let (def_s, def_f) = default_folder_colors("Roles");
        let (unclassified_stroke, unclassified_fill) = edits
            .folder_colors
            .get(UNCLASSIFIED_COLOR_KEY)
            .map(|&(s, f)| ([s.0, s.1, s.2], [f.0, f.1, f.2, f.3]))
            .unwrap_or((
                [def_s.r(), def_s.g(), def_s.b()],
                [def_f.0, def_f.1, def_f.2, 0],
            ));

        // Índices de filtro y paños hermanos se construyen en segundo plano para abrir el mapa al instante
        let catastro_filter_idx = CatastroFilterIndex::empty();
        let siblings = SiblingIndex::empty();

        let n_props = dataset.props.len();
        let suelos = SoilStore::load_sharded(&paths.comunas_dir(), &dataset);
        let clima = ClimaStore::load(&paths.clima_bin_path());
        let clima_prop_cache = clima.build_prop_filter_cache(&dataset, &terreno);
        let portal_empresas = PortalEmpresasState::new(
            paths.empresas_db_path(),
            paths.empresas_graph_cache_path(),
            paths.empresas_sii_raw_dir(),
            paths.vicana_db_path(),
        );
        let mut app = Self {
            paths,
            setup,
            hide_all_polygons: false,
            comuna_search: String::new(),
            dataset,
            notes,
            edits,
            edits_path,
            catastro,
            catastro_filter_idx,
            catastro_filter: CatastroFilterState::default(),
            catastro_popup: CatastroPopupState::default(),
            entorno,
            entorno_filter: EntornoFilterState::default(),
            terreno,
            terreno_filter: TerrenoFilterState::default(),
            show_terrain_slope: false,
            show_terrain_relief: false,
            show_rios_dga: false,
            terrain_alpha: 0.55,
            suelos,
            soil_filter: SoilFilterState::new(),
            show_soil_overlay: false,
            clima,
            clima_prop_cache,
            clima_filter: ClimateFilterState::new(),
            vicana_cache: HashMap::new(),
            vicana_rx: None,
            vicana_batch_rx: None,
            vicana_pdf_rx: None,
            vicana_loading: None,
            vicana_msg: None,
            pending_nrf_capture: None,
            rut_to_props: HashMap::new(),
            prop_to_rut: HashMap::new(),
            rut_owner_names: HashMap::new(),
            filter_by_rut: None,
            filter_by_rut_label: String::new(),
            filter_by_rut_set: HashSet::new(),
            show_assign_filtered_modal: false,
            assign_filtered_folder: "En estudio".into(),
            assign_filtered_new_folder: String::new(),
            assign_filtered_skip_existing: true,
            siblings,
            siblings_expanded: false,
            show_urban_limit: true,
            show_wetlands: false,
            show_prc_risk: false,
            show_remates: true,
            render_meta: vec![
                PropRenderMeta {
                    folder_id: UNCLASSIFIED_FOLDER_ID,
                    flags: 0,
                    _pad: 0,
                    name_idx: NO_NAME,
                };
                n_props
            ],
            resolved_names: Vec::new(),
            folder_palette: Vec::new(),
            custom_geom_by_idx: HashMap::new(),
            custom_geom_list: Vec::new(),
            data_edit_gen: 1,
            folder_enabled,
            show_unclassified_roles: true,
            filters_bypassed: false,
            comuna_enabled,
            active_comuna_mask: u64::MAX,
            destino_enabled,
            active_destino_mask: u32::MAX,
            avaluo_min_str: String::new(),
            avaluo_max_str: String::new(),
            avaluo_min: 0,
            avaluo_max: u64::MAX,
            area_unit_ha: true,
            area_min_str: String::new(),
            area_max_str: String::new(),
            area_min_m2: 0.0,
            area_max_m2: f32::INFINITY,
            filtered_match_count: None,
            popout_folders: false,
            popout_comunas: false,
            popout_filters: false,
            base_map: BaseMap::EsriSatellite,
            show_outline: true,
            show_fill: true,
            show_labels: true,
            fill_opacity: 0.75,
            outline_width: 1.15,
            show_sidebar: true,
            show_color_settings: false,
            show_manage_folders: false,
            manage_new_folder: String::new(),
            renaming_folder: None,
            confirm_delete_folder: None,
            manage_folder_error: None,
            colors_dirty: false,
            unclassified_stroke,
            unclassified_fill,
            tiles,
            camera,
            needs_initial_fit: true,
            last_map_rect: Rect::from_min_size(Pos2::ZERO, egui::vec2(1024.0, 768.0)),
            scene_cache: RetainedSceneCache::new(),
            scratch: RenderScratch::new(),
            tri_cache: HashMap::with_capacity(4096),
            mode: ToolMode::Browse,
            search_query: String::new(),
            search_results: Vec::new(),
            selected: None,
            hovered: None,
            last_hover_pos: None,
            multi_selected: Vec::new(),
            new_folder_input: String::new(),
            new_link_input: String::new(),
            merge_draft: MergeDraft {
                folder: "Conocidos".into(),
                ..Default::default()
            },
            bulk_draft: BulkEditDraft::default(),
            undo_stack: Vec::with_capacity(MAX_UNDO_STEPS),
            edits_dirty: false,
            last_edit_at: None,
            last_undo_tag: None,
            editing_rol: None,
            editing_prop_idx: None,
            editing_ring: Vec::new(),
            dragging_vertex: None,
            ruler_pts: Vec::new(),
            ruler_dragging: None,
            calc: CalculatorState::default(),
            clipboard: ClipboardHistory::default(),
            portal_empresas,
            cursor_latlon: None,
            drag_distance: 0.0,
            press_pos: None,
            press_in_map: false,
            frame_ms: 0.0,
            visible_count: 0,
            classified_role_count: 0,
            drawn_polys: 0,
            drawn_dots: 0,
            cache_hit: false,
            status_msg: None,
            catastro_idx_rx: None,
        };
        app.rebuild_render_index();
        app.rebuild_rut_property_index();
        if app.catastro.is_loaded() && !app.dataset.props.is_empty() {
            app.spawn_catastro_indexing(cc.egui_ctx.clone());
        }
        app
    }

    fn spawn_catastro_indexing(&mut self, ctx: egui::Context) {
        let active_opt = data::load_active_comunas(&self.paths.active_comunas_json());
        let cat_path = self.paths.catastro_bin();
        if (active_opt.is_none() && !cat_path.exists()) || self.dataset.props.is_empty() {
            self.catastro_filter_idx = CatastroFilterIndex::empty();
            self.siblings = SiblingIndex::empty();
            self.catastro_idx_rx = None;
            return;
        }
        let role_keys: Vec<(u32, u32, u32)> = self
            .dataset
            .props
            .iter()
            .map(|p| {
                let code = self
                    .dataset
                    .comunas
                    .get(p.comuna_idx as usize)
                    .map(|c| c.code)
                    .unwrap_or(0);
                (code, p.manzana, p.predio)
            })
            .collect();
        let prop_poly_areas: Vec<f32> = self.dataset.props.iter().map(|p| p.area_m2).collect();
        let prop_dirs: Vec<String> = self
            .dataset
            .props
            .iter()
            .map(|p| self.dataset.direccion(p).to_owned())
            .collect();

        let comunas_dir = self.paths.comunas_dir();
        let (tx, rx) = std::sync::mpsc::channel();
        self.catastro_idx_rx = Some(rx);
        std::thread::spawn(move || {
            let res = if let Some(active) = active_opt {
                CatastroStore::load_or_build_filter_and_sibling_indices_sharded(
                    &comunas_dir,
                    &active,
                    &role_keys,
                    &prop_poly_areas,
                    &prop_dirs,
                )
            } else {
                CatastroStore::build_filter_and_sibling_indices_from_path(
                    &cat_path,
                    &role_keys,
                    &prop_poly_areas,
                    &prop_dirs,
                )
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    fn reload_datasets_from_disk(&mut self, ctx: &egui::Context) {
        let (ds, _notes_unused, cat, env, terr, is_first_run) = load_all_stores(&self.paths);
        if !ds.props.is_empty() {
            self.dataset = ds;
            self.comuna_enabled = vec![true; self.dataset.comunas.len()];
            self.destino_enabled = vec![true; self.dataset.destinos.len()];
            let names: Vec<String> = self.dataset.comunas.iter().map(|c| c.name.clone()).collect();
            self.setup.preselect_by_names(&names);
            self.edits = UserEdits::load(&self.edits_path, self.dataset.origin_mx, self.dataset.origin_my);

            let old_notas = self.paths.notas_bin();
            if old_notas.exists() {
                let bak = old_notas.with_extension("bin.v2_bak");
                if !bak.exists() {
                    let _ = std::fs::rename(&old_notas, &bak);
                }
            }
            let mut fresh_notes = NotesStore::empty();
            fresh_notes.ensure_folder("Roles");
            for &fname in STANDARD_FOLDERS {
                if fname != "Roles" && !self.edits.hidden_folders.iter().any(|h| h == fname) {
                    fresh_notes.ensure_folder(fname);
                }
            }
            for fname in &self.edits.folder_order {
                if !self.edits.hidden_folders.iter().any(|h| h == fname) {
                    fresh_notes.ensure_folder(fname);
                }
            }
            for m in self.edits.meta.values() {
                if !m.folder.is_empty() && !self.edits.hidden_folders.iter().any(|h| h == &m.folder)
                {
                    fresh_notes.ensure_folder(&m.folder);
                }
            }
            for g in &self.edits.groups {
                if !g.folder.is_empty() && !self.edits.hidden_folders.iter().any(|h| h == &g.folder)
                {
                    fresh_notes.ensure_folder(&g.folder);
                }
            }
            for (fname, &((lr, lg, lb), fill)) in &self.edits.folder_colors {
                if fname != UNCLASSIFIED_COLOR_KEY
                    && !self.edits.hidden_folders.iter().any(|h| h == fname)
                {
                    fresh_notes.set_folder_colors(fname, Color32::from_rgb(lr, lg, lb), fill);
                }
            }
            for f in &fresh_notes.folders {
                self.folder_enabled.entry(f.name.clone()).or_insert(true);
            }
            self.notes = fresh_notes;

            self.needs_initial_fit = true;
            self.selected = None;
            self.multi_selected.clear();
            self.hovered = None;
            self.tri_cache.clear();
        }
        self.catastro = cat;
        self.catastro_filter_idx = CatastroFilterIndex::empty();
        self.siblings = SiblingIndex::empty();
        self.entorno = env;
        self.terreno = terr;
        self.suelos = SoilStore::load_sharded(&self.paths.comunas_dir(), &self.dataset);
        self.clima = ClimaStore::load(&self.paths.clima_bin_path());
        self.clima_prop_cache = self.clima.build_prop_filter_cache(&self.dataset, &self.terreno);
        self.setup.is_first_run = is_first_run;
        self.setup.open = false;
        self.rebuild_render_index();
        self.rebuild_rut_property_index();
        if self.catastro.is_loaded() && !self.dataset.props.is_empty() {
            self.spawn_catastro_indexing(ctx.clone());
        }
        self.status_msg = Some("Datos recargados correctamente.".into());
    }

    fn visibility_view(&self) -> VisibilityView<'_> {
        VisibilityView {
            filters_bypassed: self.filters_bypassed,
            props: &self.dataset.props,
            comuna_enabled: &self.comuna_enabled,
            active_destino_mask: self.active_destino_mask,
            avaluo_min: self.avaluo_min,
            avaluo_max: self.avaluo_max,
            render_meta: &self.render_meta,
            show_unclassified_roles: self.show_unclassified_roles,
            folder_palette: &self.folder_palette,
            area_min_m2: self.area_min_m2,
            area_max_m2: self.area_max_m2,
            custom_geom_by_idx: &self.custom_geom_by_idx,
            edits_geoms: &self.edits.geoms,
            cat_active: self.catastro_filter_active(),
            cat_idx: &self.catastro_filter_idx,
            cat_filter: &self.catastro_filter,
            env_active: self.entorno_filter_active(),
            entorno: &self.entorno,
            env_filter: &self.entorno_filter,
            terr_active: self.terreno_filter_active(),
            hidro_active: self.hidro_filter_active(),
            terreno: &self.terreno,
            terr_filter: &self.terreno_filter,
            rut_filter_active: self.filter_by_rut.is_some(),
            rut_filter_set: &self.filter_by_rut_set,
            soil_active: self.suelos.loaded && self.soil_filter.is_active(),
            suelos: &self.suelos,
            soil_filter: &self.soil_filter,
            clima_active: self.clima_filter.is_active(),
            clima_prop_cache: &self.clima_prop_cache,
            clima_filter: &self.clima_filter,
        }
    }

    fn collect_filtered_indices(&self) -> Vec<u32> {
        let n = self.dataset.props.len();
        let view = self.visibility_view();
        if n < 150_000 {
            let mut out = Vec::new();
            for i in 0..n {
                let idx = i as u32;
                if view.is_visible(idx) {
                    out.push(idx);
                }
            }
            return out;
        }
        let workers = std::thread::available_parallelism()
            .map(|w| w.get())
            .unwrap_or(4)
            .min(8)
            .max(1);
        let chunk = (n + workers - 1) / workers;
        let parts: Vec<Vec<u32>> = std::thread::scope(|s| {
            let mut hs = Vec::with_capacity(workers);
            for wi in 0..workers {
                let st = wi * chunk;
                if st >= n {
                    break;
                }
                let en = (st + chunk).min(n);
                hs.push(s.spawn(move || {
                    let mut loc = Vec::new();
                    for i in st..en {
                        let idx = i as u32;
                        if view.is_visible(idx) {
                            loc.push(idx);
                        }
                    }
                    loc
                }));
            }
            hs.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        let total: usize = parts.iter().map(|v| v.len()).sum();
        let mut out = Vec::with_capacity(total);
        for v in parts {
            out.extend_from_slice(&v);
        }
        out
    }

    fn run_filtered_export(&mut self, fmt: ExportFormat) {
        let indices = self.collect_filtered_indices();
        if indices.is_empty() {
            self.status_msg = Some("No hay propiedades visibles con los filtros actuales para exportar.".into());
            return;
        }
        let (ext, desc, default_name) = match fmt {
            ExportFormat::Xlsx => ("xlsx", "Excel (.xlsx)", "predios_filtrados.xlsx"),
            ExportFormat::Kmz => ("kmz", "Google Earth (.kmz)", "predios_filtrados.kmz"),
            ExportFormat::Kml => ("kml", "Google Earth (.kml)", "predios_filtrados.kml"),
        };
        let Some(target) = rfd::FileDialog::new()
            .set_directory(&self.paths.exports_dir)
            .set_file_name(default_name)
            .add_filter(desc, &[ext])
            .save_file()
        else {
            return;
        };
        let owner_fn = |idx: u32| -> (String, String) {
            let rm = self.render_meta[idx as usize];
            let owner = if rm.name_idx != NO_NAME {
                self.resolved_names[rm.name_idx as usize].clone()
            } else {
                String::new()
            };
            let folder = if rm.folder_id == UNCLASSIFIED_FOLDER_ID {
                "Sin clasificar".to_owned()
            } else {
                self.notes
                    .folders
                    .get(rm.folder_id as usize)
                    .map(|f| f.name.clone())
                    .unwrap_or_default()
            };
            (owner, folder)
        };
        let prop_ruts = &self.prop_to_rut;
        let has_ruts = !prop_ruts.is_empty();
        let rut_fn = |pidx: u32| -> Option<String> { prop_ruts.get(&pidx).cloned() };
        let extras = ExtraExportStores {
            suelos: &self.suelos,
            clima: &self.clima,
        };
        let res = match fmt {
            ExportFormat::Xlsx => export_xlsx(
                &target,
                &indices,
                &self.dataset,
                &self.edits,
                &self.catastro_filter_idx,
                &self.entorno,
                &self.terreno,
                &extras,
                has_ruts,
                rut_fn,
                owner_fn,
            ),
            ExportFormat::Kmz => export_kml_or_kmz(
                &target,
                true,
                &indices,
                &self.dataset,
                &self.edits,
                &self.entorno,
                owner_fn,
            ),
            ExportFormat::Kml => export_kml_or_kmz(
                &target,
                false,
                &indices,
                &self.dataset,
                &self.edits,
                &self.entorno,
                owner_fn,
            ),
        };
        match res {
            Ok(n) => {
                self.status_msg = Some(format!("Exportados {n} predios filtrados -> {}", target.display()));
            }
            Err(e) => {
                self.status_msg = Some(format!("Error al exportar: {e}"));
            }
        }
    }

    /// Reconstruye el índice plano O(1) (`render_meta`, `resolved_names`, `folder_palette`,
    /// `custom_geom_by_idx` y flags `has_classified` en el BVH).
    /// Solo corre al inicio o cuando cambian ediciones/fusiones/geometrías (~0.2 ms!).
    fn rebuild_render_index(&mut self) {
        let n = self.dataset.props.len();
        self.render_meta.clear();
        self.render_meta.resize(
            n,
            PropRenderMeta {
                folder_id: UNCLASSIFIED_FOLDER_ID,
                flags: 0,
                _pad: 0,
                name_idx: NO_NAME,
            },
        );
        self.resolved_names.clear();
        self.custom_geom_by_idx.clear();
        self.custom_geom_list.clear();

        // Mapa nombre carpeta -> folder_id
        let mut name_to_fid: HashMap<String, u16> = HashMap::with_capacity(self.notes.folders.len());
        for (i, f) in self.notes.folders.iter().enumerate() {
            name_to_fid.insert(f.name.clone(), i as u16);
        }

        // 1. Base: anotaciones de Propiedades.kml (notas.bin)
        let roles_fid = *name_to_fid
            .entry("Roles".to_owned())
            .or_insert_with(|| self.notes.ensure_folder("Roles"));
        for pid in self.notes.all_prop_indices() {
            if let Some(e) = self.notes.primary_entry_for(pid) {
                let is_hidden = self
                    .notes
                    .folders
                    .get(e.folder_idx as usize)
                    .map_or(false, |f| self.edits.hidden_folders.iter().any(|h| h == &f.name));
                let nid = if e.name.is_empty() {
                    NO_NAME
                } else {
                    let id = self.resolved_names.len() as u32;
                    self.resolved_names.push(e.name.clone());
                    id
                };
                if let Some(rm) = self.render_meta.get_mut(pid as usize) {
                    rm.folder_id = if is_hidden {
                        if nid == NO_NAME {
                            UNCLASSIFIED_FOLDER_ID
                        } else {
                            roles_fid
                        }
                    } else {
                        e.folder_idx
                    };
                    rm.name_idx = nid;
                }
            }
        }

        // 2. Ediciones individuales de metadatos (aplica a TODOS los polígonos con el mismo ROL)
        for (rol_c, m) in &self.edits.meta {
            let pids = self.dataset.indices_by_rol_completo(rol_c);
            if pids.is_empty() {
                continue;
            }
            let fname = if m.folder.is_empty() {
                "Roles"
            } else {
                m.folder.as_str()
            };
            let fid = *name_to_fid
                .entry(fname.to_owned())
                .or_insert_with(|| self.notes.ensure_folder(fname));
            let nid = if m.name.trim().is_empty() {
                NO_NAME
            } else {
                let id = self.resolved_names.len() as u32;
                self.resolved_names.push(m.name.trim().to_owned());
                id
            };
            for pid in pids {
                if let Some(rm) = self.render_meta.get_mut(pid as usize) {
                    rm.folder_id = fid;
                    rm.name_idx = nid;
                }
            }
        }

        // 3. Grupos fusionados por el usuario (máxima prioridad sobre META obsoleta y aplica a TODOS los polígonos del ROL)
        for g in &self.edits.groups {
            let fname = if g.folder.is_empty() {
                "Roles"
            } else {
                g.folder.as_str()
            };
            let fid = *name_to_fid
                .entry(fname.to_owned())
                .or_insert_with(|| self.notes.ensure_folder(fname));
            let nid = if g.name.trim().is_empty() {
                NO_NAME
            } else {
                let id = self.resolved_names.len() as u32;
                self.resolved_names.push(g.name.trim().to_owned());
                id
            };
            for rol_c in &g.roles {
                for pid in self.dataset.indices_by_rol_completo(rol_c) {
                    if let Some(rm) = self.render_meta.get_mut(pid as usize) {
                        rm.folder_id = fid;
                        rm.name_idx = nid;
                    }
                }
            }
        }

        // 3b. Remates TGR: asignar el nombre del deudor como dueño por defecto (si no hay nombre manual ni KML)
        for &pid in &self.entorno.remate_prop_idxs {
            if let Some(r) = self.entorno.remate_for_prop(pid) {
                let d_name = r.deudor.trim();
                if d_name.is_empty() {
                    continue;
                }
                if let Some(rm) = self.render_meta.get_mut(pid as usize) {
                    if rm.name_idx == NO_NAME {
                        let id = self.resolved_names.len() as u32;
                        self.resolved_names.push(d_name.to_owned());
                        rm.name_idx = id;
                    }
                }
            }
        }

        // 4. Geometrías editadas (elige el polígono más cercano al centro de la geometría si el ROL tiene duplicados)
        for (rol_c, ge) in &self.edits.geoms {
            let pids = self.dataset.indices_by_rol_completo(rol_c);
            if pids.is_empty() {
                continue;
            }
            let gcx = 0.5 * (ge.bbox.0 + ge.bbox.2);
            let gcy = 0.5 * (ge.bbox.1 + ge.bbox.3);
            let best_pid = pids
                .into_iter()
                .min_by(|&a, &b| {
                    let ba = self.dataset.bboxes[a as usize];
                    let bb = self.dataset.bboxes[b as usize];
                    let da = (0.5 * (ba[0] + ba[2]) - gcx).powi(2)
                        + (0.5 * (ba[1] + ba[3]) - gcy).powi(2);
                    let db = (0.5 * (bb[0] + bb[2]) - gcx).powi(2)
                        + (0.5 * (bb[1] + bb[3]) - gcy).powi(2);
                    da.total_cmp(&db)
                })
                .unwrap();
            if let Some(rm) = self.render_meta.get_mut(best_pid as usize) {
                rm.flags |= FLAG_CUSTOM_GEOM;
            }
            self.custom_geom_by_idx.insert(best_pid, rol_c.clone());
            self.custom_geom_list.push(best_pid);
        }

        // 5. Propagar `has_classified` bottom-up en el Hilbert BVH (< 0.2 ms)
        let meta_ref = &self.render_meta;
        self.dataset
            .bvh
            .update_classified_flags(|pid| meta_ref[pid as usize].folder_id != UNCLASSIFIED_FOLDER_ID);

        self.recount_folder_props();
        self.sync_palette_and_masks();
        self.data_edit_gen = self.data_edit_gen.wrapping_add(1);
        self.scene_cache.invalidate();
    }

    /// Recalcula en vivo la cantidad de **roles únicos** por carpeta y el total clasificado
    /// directamente desde `render_meta` (funciona con `cambios_usuario.txt`, fusiones y cualquier `roles.bin`).
    fn recount_folder_props(&mut self) {
        for f in &mut self.notes.folders {
            f.prop_count = 0;
        }
        let mut seen: HashSet<(u16, u32, u32)> = HashSet::new();
        let n_folders = self.notes.folders.len();
        for (idx, rm) in self.render_meta.iter().enumerate() {
            let fid = rm.folder_id as usize;
            if rm.folder_id == UNCLASSIFIED_FOLDER_ID || fid >= n_folders {
                continue;
            }
            let p = &self.dataset.props[idx];
            if seen.insert((p.comuna_idx, p.manzana, p.predio)) {
                self.notes.folders[fid].prop_count += 1;
            }
        }
        self.classified_role_count = seen.len();
    }

    /// Actualización incremental O(log N) para uno o varios ROLes completos y TODOS sus polígonos duplicados.
    fn update_roles_render_meta(
        &mut self,
        roles: &[String],
        folder_name: &str,
        prop_name: &str,
        visual_changed: bool,
    ) {
        let fname = if folder_name.is_empty() {
            "Roles"
        } else {
            folder_name
        };
        let fid = self.ensure_active_folder(fname);
        let nid = if prop_name.trim().is_empty() {
            NO_NAME
        } else {
            let id = self.resolved_names.len() as u32;
            self.resolved_names.push(prop_name.trim().to_owned());
            id
        };
        let mut changed_pids: Vec<u32> = Vec::new();
        for rol_c in roles {
            for pid in self.dataset.indices_by_rol_completo(rol_c) {
                let prev_classified = self
                    .render_meta
                    .get(pid as usize)
                    .map_or(false, |rm| rm.folder_id != UNCLASSIFIED_FOLDER_ID);
                if let Some(rm) = self.render_meta.get_mut(pid as usize) {
                    rm.folder_id = fid;
                    rm.name_idx = nid;
                }
                let now_classified = fid != UNCLASSIFIED_FOLDER_ID;
                if prev_classified != now_classified {
                    changed_pids.push(pid);
                }
            }
        }
        if !changed_pids.is_empty() {
            let meta_ref = &self.render_meta;
            for pid in changed_pids {
                self.dataset.bvh.update_classified_single(pid, |id| {
                    meta_ref[id as usize].folder_id != UNCLASSIFIED_FOLDER_ID
                });
            }
        }
        self.recount_folder_props();
        self.sync_palette_and_masks();
        if visual_changed {
            self.data_edit_gen = self.data_edit_gen.wrapping_add(1);
            self.scene_cache.invalidate();
        }
    }

    #[inline(always)]
    fn catastro_filter_active(&self) -> bool {
        self.catastro_filter_idx.loaded && self.catastro_filter.is_active()
    }

    #[inline(always)]
    fn entorno_filter_active(&self) -> bool {
        self.entorno.loaded && self.entorno.props_aligned && self.entorno_filter.is_active()
    }

    #[inline(always)]
    fn terreno_filter_active(&self) -> bool {
        self.terreno.loaded_terreno && self.terreno_filter.is_terreno_active()
    }

    #[inline(always)]
    fn hidro_filter_active(&self) -> bool {
        self.terreno.loaded_hidro && self.terreno_filter.is_hidro_active()
    }

    #[inline(always)]
    fn has_attr_filters(&self) -> bool {
        self.active_destino_mask != u32::MAX
            || self.avaluo_min > 0
            || self.avaluo_max < u64::MAX
            || self.area_min_m2 > 0.0
            || self.area_max_m2.is_finite()
            || self.catastro_filter_active()
            || self.entorno_filter_active()
            || self.terreno_filter_active()
            || self.hidro_filter_active()
            || self.filter_by_rut.is_some()
    }

    fn active_filter_count(&self) -> usize {
        let mut n = 0usize;
        if !self.show_unclassified_roles || self.folder_enabled.values().any(|&v| !v) {
            n += 1;
        }
        if self.comuna_enabled.iter().any(|&v| !v) {
            n += 1;
        }
        if self.avaluo_min > 0 || self.avaluo_max < u64::MAX {
            n += 1;
        }
        if self.area_min_m2 > 0.0 || self.area_max_m2.is_finite() {
            n += 1;
        }
        if self.active_destino_mask != u32::MAX {
            n += 1;
        }
        if self.catastro_filter_idx.loaded {
            n += self.catastro_filter.active_group_count();
        }
        if self.entorno.loaded {
            n += self.entorno_filter.active_group_count();
        }
        if self.terreno.loaded_terreno || self.terreno.loaded_hidro {
            n += self.terreno_filter.active_group_count();
        }
        if self.filter_by_rut.is_some() {
            n += 1;
        }
        n
    }

    #[inline]
    fn has_any_filter(&self) -> bool {
        self.active_filter_count() > 0
    }

    /// Restablece TODOS los filtros (Carpetas, Comunas, Avalúo, Tamaño y Destino) en 1 clic.
    fn reset_all_filters(&mut self) {
        for v in self.folder_enabled.values_mut() {
            *v = true;
        }
        self.show_unclassified_roles = true;
        for v in &mut self.comuna_enabled {
            *v = true;
        }
        self.clear_attr_filters();
        self.filters_bypassed = false;
        self.status_msg = Some("Todos los filtros eliminados.".into());
    }

    #[inline(always)]
    fn current_query_filter(&self) -> QueryFilter {
        if self.filters_bypassed {
            return QueryFilter {
                comuna_mask: u64::MAX,
                comuna_fold_collision: false,
                destino_mask: u32::MAX,
                min_area: 0.0,
                max_area: f32::INFINITY,
                min_avaluo: 0,
                max_avaluo: u64::MAX,
                only_classified: false,
                disable_collapse: false,
            };
        }
        let fold_collision =
            self.comuna_enabled.len() > 64 && self.comuna_enabled.iter().any(|&v| !v);
        QueryFilter {
            comuna_mask: self.active_comuna_mask,
            comuna_fold_collision: fold_collision,
            destino_mask: self.active_destino_mask,
            min_area: self.area_min_m2,
            max_area: self.area_max_m2,
            min_avaluo: self.avaluo_min,
            max_avaluo: self.avaluo_max,
            only_classified: !self.show_unclassified_roles,
            disable_collapse: self.catastro_filter_active() || self.entorno_filter_active(),
        }
    }

    fn recompute_filtered_match_count(&mut self) {
        if !self.has_attr_filters() {
            self.filtered_match_count = None;
            return;
        }
        let n = self.dataset.props.len();
        let view = self.visibility_view();
        if n < 150_000 {
            let mut count = 0usize;
            for idx in 0..n {
                if view.is_visible(idx as u32) {
                    count += 1;
                }
            }
            self.filtered_match_count = Some(count);
            return;
        }
        let workers = std::thread::available_parallelism()
            .map(|w| w.get())
            .unwrap_or(4)
            .min(8)
            .max(1);
        let chunk = (n + workers - 1) / workers;
        let count: usize = std::thread::scope(|s| {
            let mut hs = Vec::with_capacity(workers);
            for wi in 0..workers {
                let st = wi * chunk;
                if st >= n {
                    break;
                }
                let en = (st + chunk).min(n);
                hs.push(s.spawn(move || {
                    let mut loc = 0usize;
                    for idx in st..en {
                        if view.is_visible(idx as u32) {
                            loc += 1;
                        }
                    }
                    loc
                }));
            }
            hs.into_iter().filter_map(|h| h.join().ok()).sum()
        });
        self.filtered_match_count = Some(count);
    }

    fn clear_attr_filters(&mut self) {
        for v in &mut self.destino_enabled {
            *v = true;
        }
        self.avaluo_min_str.clear();
        self.avaluo_max_str.clear();
        self.avaluo_min = 0;
        self.avaluo_max = u64::MAX;
        self.area_min_str.clear();
        self.area_max_str.clear();
        self.area_min_m2 = 0.0;
        self.area_max_m2 = f32::INFINITY;
        self.catastro_filter.reset();
        self.entorno_filter.reset();
        self.terreno_filter.reset();
        self.filter_by_rut = None;
        self.filter_by_rut_label.clear();
        self.filter_by_rut_set.clear();
        self.sync_palette_and_masks();
    }

    fn sync_parsed_range_filters(&mut self) {
        self.avaluo_min = parse_clp_input(&self.avaluo_min_str).unwrap_or(0);
        self.avaluo_max = parse_clp_input(&self.avaluo_max_str).unwrap_or(u64::MAX);
        self.area_min_m2 = parse_area_input(&self.area_min_str, self.area_unit_ha).unwrap_or(0.0);
        self.area_max_m2 =
            parse_area_input(&self.area_max_str, self.area_unit_ha).unwrap_or(f32::INFINITY);
        self.recompute_filtered_match_count();
    }

    /// Actualiza en < 0.001 ms la paleta plana de colores/visibilidad por carpeta y las máscaras de filtro.
    fn sync_palette_and_masks(&mut self) {
        self.folder_palette.clear();
        self.folder_palette.reserve(self.notes.folders.len());
        for f in &self.notes.folders {
            let (fr, fg, fb, fa) = f.fill_base;
            let alpha = ((fa as f32) * self.fill_opacity).clamp(0.0, 230.0) as u8;
            let enabled = *self.folder_enabled.get(&f.name).unwrap_or(&true);
            self.folder_palette.push(FolderStyleSlot {
                stroke: f.stroke,
                fill: Color32::from_rgba_unmultiplied(fr, fg, fb, alpha),
                enabled,
            });
        }
        let mut cmask = 0u64;
        for (i, &en) in self.comuna_enabled.iter().enumerate() {
            if en {
                cmask |= comuna_bit(i as u16);
            }
        }
        self.active_comuna_mask = cmask;

        if self.destino_enabled.iter().all(|&e| e) {
            self.active_destino_mask = u32::MAX;
        } else {
            let mut dmask = 0u32;
            for (&d, &en) in self.dataset.destinos.iter().zip(self.destino_enabled.iter()) {
                if en {
                    dmask |= destino_bit_char(d);
                }
            }
            self.active_destino_mask = dmask;
        }
        self.recompute_filtered_match_count();
    }

    /// Huella digital de 64 bits de todo el estado visual: hace imposible mostrar caché obsoleta.
    fn compute_style_gen(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.data_edit_gen.hash(&mut h);
        self.show_unclassified_roles.hash(&mut h);
        self.filters_bypassed.hash(&mut h);
        self.show_outline.hash(&mut h);
        self.show_fill.hash(&mut h);
        self.show_labels.hash(&mut h);
        self.fill_opacity.to_bits().hash(&mut h);
        self.outline_width.to_bits().hash(&mut h);
        self.active_destino_mask.hash(&mut h);
        self.avaluo_min.hash(&mut h);
        self.avaluo_max.hash(&mut h);
        self.area_min_m2.to_bits().hash(&mut h);
        self.area_max_m2.to_bits().hash(&mut h);
        self.active_comuna_mask.hash(&mut h);
        self.comuna_enabled.hash(&mut h);
        self.hide_all_polygons.hash(&mut h);
        self.unclassified_stroke.hash(&mut h);
        self.unclassified_fill.hash(&mut h);
        self.editing_prop_idx.hash(&mut h);
        self.show_soil_overlay.hash(&mut h);
        self.soil_filter.class_mask.hash(&mut h);
        self.soil_filter.only_arable.hash(&mut h);
        self.clima_filter.hf_min.to_bits().hash(&mut h);
        self.clima_filter.late_frost_max.to_bits().hash(&mut h);
        if self.catastro_filter_idx.loaded {
            self.catastro_filter.hash_into(&mut h);
        }
        if self.entorno.loaded {
            self.entorno_filter.hash_into(&mut h);
        }
        if self.terreno.loaded_terreno || self.terreno.loaded_hidro {
            self.terreno_filter.hash_into(&mut h);
        }
        self.filter_by_rut.hash(&mut h);
        for slot in &self.folder_palette {
            slot.enabled.hash(&mut h);
            slot.stroke.to_array().hash(&mut h);
            slot.fill.to_array().hash(&mut h);
        }
        h.finish()
    }

    #[inline(always)]
    fn unclassified_colors(&self) -> (Color32, Color32) {
        let [sr, sg, sb] = self.unclassified_stroke;
        let [fr, fg, fb, fa] = self.unclassified_fill;
        let s_soft = Color32::from_rgba_unmultiplied(sr, sg, sb, 165);
        let alpha = ((fa as f32) * self.fill_opacity).clamp(0.0, 210.0) as u8;
        (s_soft, Color32::from_rgba_unmultiplied(fr, fg, fb, alpha))
    }

    #[inline(always)]
    fn prop_is_visible_fast(&self, idx: u32) -> bool {
        self.visibility_view().is_visible(idx)
    }

    fn prop_bbox_and_area(&self, idx: u32) -> ((f32, f32, f32, f32), f32) {
        if (self.render_meta[idx as usize].flags & FLAG_CUSTOM_GEOM) != 0 {
            if let Some(rol_c) = self.custom_geom_by_idx.get(&idx) {
                if let Some(ge) = self.edits.geoms.get(rol_c) {
                    return (ge.bbox, ge.area_m2);
                }
            }
        }
        let b = self.dataset.bboxes[idx as usize];
        ((b[0], b[1], b[2], b[3]), self.dataset.props[idx as usize].area_m2)
    }

    fn fit_all(&mut self, rect: Rect) {
        if !self.show_unclassified_roles || self.has_attr_filters() {
            let mut min_x = f32::INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            let mut any = false;
            for i in 0..self.dataset.props.len() {
                let idx = i as u32;
                if !self.prop_is_visible_fast(idx) {
                    continue;
                }
                let ((x0, y0, x1, y1), _) = self.prop_bbox_and_area(idx);
                min_x = min_x.min(x0);
                min_y = min_y.min(y0);
                max_x = max_x.max(x1);
                max_y = max_y.max(y1);
                any = true;
            }
            if any {
                self.camera.fit_bounds(min_x, min_y, max_x, max_y, rect, 0.12);
                return;
            }
        }
        let (min_x, min_y, max_x, max_y) = self.dataset.global_bounds;
        self.camera.fit_bounds(min_x, min_y, max_x, max_y, rect, 0.08);
    }

    fn focus_property(&mut self, idx: u32, rect: Rect) {
        let ((min_x, min_y, max_x, max_y), _) = self.prop_bbox_and_area(idx);
        self.camera.fit_bounds(min_x, min_y, max_x, max_y, rect, 0.35);
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_STEPS {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(self.edits.clone());
        self.last_undo_tag = None;
    }

    fn push_undo_grouped(&mut self, tag: &str) {
        let now = Instant::now();
        let same_burst = self
            .last_undo_tag
            .as_ref()
            .map_or(false, |(t, ts)| t == tag && now.duration_since(*ts).as_secs_f32() < 1.2);
        if !same_burst {
            if self.undo_stack.len() >= MAX_UNDO_STEPS {
                self.undo_stack.remove(0);
            }
            self.undo_stack.push(self.edits.clone());
        }
        self.last_undo_tag = Some((tag.to_owned(), now));
    }

    fn mark_dirty(&mut self) {
        self.edits_dirty = true;
        self.last_edit_at = Some(Instant::now());
    }

    fn maybe_autosave(&mut self) {
        if !self.edits_dirty {
            return;
        }
        let ready = self
            .last_edit_at
            .map_or(true, |t| t.elapsed().as_millis() as u64 >= AUTOSAVE_DEBOUNCE_MS);
        if ready {
            self.save_edits();
        }
    }

    fn sync_folder_colors_from_edits(&mut self) {
        let (def_s, def_f) = default_folder_colors("Roles");
        let (us, uf) = self
            .edits
            .folder_colors
            .get(UNCLASSIFIED_COLOR_KEY)
            .map(|&(s, f)| ([s.0, s.1, s.2], [f.0, f.1, f.2, f.3]))
            .unwrap_or((
                [def_s.r(), def_s.g(), def_s.b()],
                [def_f.0, def_f.1, def_f.2, 0],
            ));
        self.unclassified_stroke = us;
        self.unclassified_fill = uf;

        let all_names = self.folder_names_sorted();
        for fname in all_names {
            if let Some(&((lr, lg, lb), fill)) = self.edits.folder_colors.get(&fname) {
                self.notes
                    .set_folder_colors(&fname, Color32::from_rgb(lr, lg, lb), fill);
            } else {
                let (ds, df) = default_folder_colors(&fname);
                self.notes.set_folder_colors(&fname, ds, df);
            }
        }
        self.sync_palette_and_masks();
    }

    fn perform_undo(&mut self) {
        let Some(prev) = self.undo_stack.pop() else {
            self.status_msg = Some("Nada que deshacer.".into());
            return;
        };
        self.edits = prev;
        self.last_undo_tag = None;
        self.renaming_folder = None;
        self.confirm_delete_folder = None;
        self.manage_folder_error = None;
        self.ensure_known_folders_from_edits();
        self.sync_folder_colors_from_edits();
        self.rebuild_render_index();
        self.refresh_setup_folder_choices();
        if let Some(rol) = self.editing_rol.clone() {
            if let Some(ge) = self.edits.geoms.get(&rol) {
                self.editing_ring = ge.ring_merc.clone();
            } else if let Some(idx) = self.dataset.idx_by_rol_completo(&rol) {
                let p = &self.dataset.props[idx as usize];
                let part = &self.dataset.polys[p.poly_start as usize];
                let r = &self.dataset.rings[part.ring_start as usize];
                self.editing_ring = self.dataset.ring_verts(r).to_vec();
            }
        }
        self.mark_dirty();
        self.status_msg = Some(format!(
            "Acción deshecha (quedan {} en historial).",
            self.undo_stack.len()
        ));
    }

    fn select_property_no_zoom(&mut self, idx: u32) {
        if self.selected != Some(idx) {
            self.new_folder_input.clear();
            self.new_link_input.clear();
            self.last_undo_tag = None;
            self.siblings_expanded = false;
        }
        self.selected = Some(idx);
        if self.mode == ToolMode::EditShape {
            self.start_edit_shape(idx);
        }
    }

    fn start_edit_shape(&mut self, idx: u32) {
        let p = &self.dataset.props[idx as usize];
        let rol_c = self.dataset.rol_completo(p);
        let ring = if let Some(ge) = self.edits.geoms.get(&rol_c) {
            ge.ring_merc.clone()
        } else {
            let part = &self.dataset.polys[p.poly_start as usize];
            let r = &self.dataset.rings[part.ring_start as usize];
            self.dataset.ring_verts(r).to_vec()
        };
        if ring.len() >= 3 {
            self.editing_rol = Some(rol_c);
            self.editing_prop_idx = Some(idx);
            self.editing_ring = ring;
            self.dragging_vertex = None;
            self.mode = ToolMode::EditShape;
            self.status_msg = Some(
                "Editando forma: arrastra vértices, clic en '+' para agregar, clic derecho para borrar."
                    .into(),
            );
        }
    }

    fn stop_edit_shape(&mut self) {
        self.editing_rol = None;
        self.editing_prop_idx = None;
        self.editing_ring.clear();
        self.dragging_vertex = None;
        if self.mode == ToolMode::EditShape {
            self.mode = ToolMode::Browse;
        }
    }

    fn save_edits(&mut self) {
        match self.edits.save(&self.edits_path) {
            Ok(_) => {
                self.edits_dirty = false;
                self.last_edit_at = None;
                self.colors_dirty = false;
                self.status_msg = Some(format!(
                    "Guardado automático ({} cambios).",
                    self.edits.total_changes()
                ));
            }
            Err(e) => self.status_msg = Some(e),
        }
    }

    fn run_search(&mut self) {
        let q = self.search_query.trim();
        if q.is_empty() {
            self.search_results.clear();
            return;
        }
        let mut combined: Vec<u32> = Vec::new();
        let mut seen = HashSet::new();

        let ql = q.to_lowercase();
        let q_digits: String = q.chars().filter(|c| c.is_ascii_digit()).collect();
        let q_rut_prefix = if !q_digits.is_empty() && q.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-' || c == 'k' || c == 'K') {
            Some(q_digits.as_str())
        } else {
            None
        };
        // Búsqueda instantánea por RUT o razón social cruzada (offline O(1)/O(K))
        if let Some(rp) = q_rut_prefix {
            if rp.len() >= 4 {
                for (&rn, idxs) in &self.rut_to_props {
                    if rn.to_string().starts_with(rp) {
                        for &i in idxs {
                            if seen.insert(i) {
                                combined.push(i);
                            }
                        }
                    }
                }
            }
        }
        for (&rn, owner_n) in &self.rut_owner_names {
            if owner_n.to_lowercase().contains(&ql) {
                if let Some(idxs) = self.rut_to_props.get(&rn) {
                    for &i in idxs {
                        if seen.insert(i) {
                            combined.push(i);
                        }
                    }
                }
            }
        }

        for (rol, m) in &self.edits.meta {
            if m.name.to_lowercase().contains(&ql)
                || m.desc.to_lowercase().contains(&ql)
                || m.folder.to_lowercase().contains(&ql)
                || rol.contains(q)
            {
                for i in self.dataset.indices_by_rol_completo(rol) {
                    if seen.insert(i) {
                        combined.push(i);
                    }
                }
            }
        }
        for g in &self.edits.groups {
            if g.name.to_lowercase().contains(&ql)
                || g.desc.to_lowercase().contains(&ql)
                || g.folder.to_lowercase().contains(&ql)
            {
                for r in &g.roles {
                    for i in self.dataset.indices_by_rol_completo(r) {
                        if seen.insert(i) {
                            combined.push(i);
                        }
                    }
                }
            }
        }

        for i in self.notes.search(q, 20) {
            if seen.insert(i) {
                combined.push(i);
            }
        }

        if combined.len() < 30 {
            for &pid in &self.entorno.remate_prop_idxs {
                if let Some(r) = self.entorno.remate_for_prop(pid) {
                    if r.deudor.to_lowercase().contains(&ql)
                        || r.ubicacion.to_lowercase().contains(&ql)
                        || r.expediente.to_lowercase().contains(&ql)
                    {
                        if seen.insert(pid) {
                            combined.push(pid);
                        }
                    }
                }
            }
        }

        if combined.len() < 30 {
            for i in self.dataset.search(q, 30 - combined.len()) {
                if seen.insert(i) {
                    combined.push(i);
                }
            }
        }
        self.search_results = combined;
    }

    /// Hit-testing O(log N) con cero asignaciones de heap usando Hilbert BVH + tabla plana O(1).
    fn pick_visible_property(&mut self, wx: f32, wy: f32) -> Option<u32> {
        if self.hide_all_polygons {
            return None;
        }
        let mut best: Option<(u32, f32)> = None;
        let qfilter = self.current_query_filter();

        // Extraemos referencias inmutables disjuntas para evitar cualquier copia
        let dataset = &self.dataset;
        let render_meta = &self.render_meta;
        let folder_palette = &self.folder_palette;
        let comuna_enabled = &self.comuna_enabled;
        let show_unclassified = self.filters_bypassed || self.show_unclassified_roles;
        let bypassed = self.filters_bypassed;
        let check_catastro = !bypassed && self.catastro_filter_active();
        let cat_idx = &self.catastro_filter_idx;
        let cat_flt = &self.catastro_filter;
        let check_entorno = !bypassed && self.entorno_filter_active();
        let env_store = &self.entorno;
        let env_flt = &self.entorno_filter;
        let check_terreno = !bypassed && self.terreno_filter_active();
        let check_hidro = !bypassed && self.hidro_filter_active();
        let terr_store = &self.terreno;
        let terr_flt = &self.terreno_filter;
        let check_rut = !bypassed && self.filter_by_rut.is_some();
        let rut_set = &self.filter_by_rut_set;
        let pick_stack = &mut self.scratch.pick_stack;

        dataset.bvh.query_point(wx, wy, qfilter, pick_stack, |idx| {
            // Filtro rápido de AABB (SoA: 4 cajas por línea de caché!)
            let b = dataset.bboxes[idx as usize];
            if wx < b[0] || wx > b[2] || wy < b[1] || wy > b[3] {
                return;
            }
            if check_rut && !rut_set.contains(&idx) {
                return;
            }
            if check_terreno && !terr_store.prop(idx).map_or(false, |st| terr_flt.matches_terreno(st)) {
                return;
            }
            if check_hidro && !terr_store.dist_rio(idx).map_or(false, |dm| terr_flt.matches_hidro(dm)) {
                return;
            }
            let rm = render_meta[idx as usize];
            if (rm.flags & FLAG_CUSTOM_GEOM) != 0 {
                return; // Las editadas se prueban aparte abajo con su nueva geometría
            }
            if !bypassed {
                if rm.folder_id == UNCLASSIFIED_FOLDER_ID {
                    if !show_unclassified {
                        return;
                    }
                } else if !folder_palette
                    .get(rm.folder_id as usize)
                    .map_or(true, |s| s.enabled)
                {
                    return;
                }
            }
            let p = &dataset.props[idx as usize];
            if !bypassed
                && !comuna_enabled
                    .get(p.comuna_idx as usize)
                    .copied()
                    .unwrap_or(true)
            {
                return;
            }
            if qfilter.destino_mask != u32::MAX
                && (destino_bit_u16(p.destino) & qfilter.destino_mask) == 0
            {
                return;
            }
            if p.avaluo < qfilter.min_avaluo
                || p.avaluo > qfilter.max_avaluo
                || p.area_m2 < qfilter.min_area
                || p.area_m2 > qfilter.max_area
            {
                return;
            }
            if best.map_or(false, |(_, ba)| p.area_m2 >= ba) {
                return;
            }
            if check_catastro {
                if let Some(cm) = cat_idx.get(idx) {
                    if !cat_flt.matches(cm) {
                        return;
                    }
                } else {
                    return;
                }
            }
            if check_entorno {
                if let Some(em) = env_store.prop(idx) {
                    if !env_flt.matches(em) {
                        return;
                    }
                } else {
                    return;
                }
            }
            if dataset.contains_point(p, wx, wy) {
                best = Some((idx, p.area_m2));
            }
        });

        // Revisar las pocas propiedades cuya geometría fue editada manualmente
        for &idx in &self.custom_geom_list {
            if !self.prop_is_visible_fast(idx) {
                continue;
            }
            if let Some(rol_c) = self.custom_geom_by_idx.get(&idx) {
                if let Some(ge) = self.edits.geoms.get(rol_c) {
                    if wx >= ge.bbox.0
                        && wx <= ge.bbox.2
                        && wy >= ge.bbox.1
                        && wy <= ge.bbox.3
                        && best.map_or(true, |(_, ba)| ge.area_m2 < ba)
                        && point_in_ring(&ge.ring_merc, wx, wy)
                    {
                        best = Some((idx, ge.area_m2));
                    }
                }
            }
        }

        best.map(|(i, _)| i)
    }

    fn toggle_multi_select(&mut self, idx: u32) {
        if self.multi_selected.is_empty() {
            if let Some(prev) = self.selected {
                if prev != idx {
                    self.multi_selected.push(prev);
                }
            }
        }
        if let Some(pos) = self.multi_selected.iter().position(|&x| x == idx) {
            self.multi_selected.remove(pos);
        } else {
            self.multi_selected.push(idx);
        }
        self.selected = Some(idx);
    }

    fn rebuild_rut_property_index(&mut self) {
        self.rut_to_props.clear();
        self.prop_to_rut.clear();
        self.rut_owner_names.clear();
        let links = sii_vicana::load_all_rut_links(&self.paths.vicana_db_path());
        for entry in links {
            let idxs = self
                .dataset
                .indices_by_cmp(entry.comuna_code, entry.manzana, entry.predio);
            let rut_fmt = if entry.rut_dv.contains('-') {
                entry.rut_dv
            } else {
                portal_empresas::models::format_rut_u32(entry.rut_num, 0)
            };
            if !idxs.is_empty() {
                for &pidx in &idxs {
                    self.prop_to_rut
                        .entry(pidx)
                        .or_insert_with(|| rut_fmt.clone());
                }
                self.rut_to_props
                    .entry(entry.rut_num)
                    .or_default()
                    .extend(idxs);
            }
            if !entry.display_name.is_empty() {
                self.rut_owner_names
                    .entry(entry.rut_num)
                    .or_insert(entry.display_name);
            }
        }
        for vec in self.rut_to_props.values_mut() {
            vec.sort_unstable();
            vec.dedup();
        }
        self.filter_by_rut_set.clear();
        if let Some(rn) = self.filter_by_rut {
            if let Some(v) = self.rut_to_props.get(&rn) {
                self.filter_by_rut_set.extend(v.iter().copied());
            }
        }
    }

    /// Inserción incremental O(1) de un vínculo recién descargado sin releer toda la base de datos.
    fn index_single_rut_link(&mut self, info: &VicanaRolInfo) {
        let Some(rn) = info.rut_num else {
            return;
        };
        let idxs = self
            .dataset
            .indices_by_cmp(info.comuna_code, info.manzana, info.predio);
        let rut_fmt = if info.rut_dv.contains('-') {
            info.rut_dv.clone()
        } else {
            portal_empresas::models::format_rut_u32(rn, 0)
        };
        if !idxs.is_empty() {
            let bucket = self.rut_to_props.entry(rn).or_default();
            for pidx in idxs {
                self.prop_to_rut
                    .entry(pidx)
                    .or_insert_with(|| rut_fmt.clone());
                if !bucket.contains(&pidx) {
                    bucket.push(pidx);
                }
                if self.filter_by_rut == Some(rn) {
                    self.filter_by_rut_set.insert(pidx);
                }
            }
        }
        if let Some(ref cn) = info.company_name {
            if !cn.trim().is_empty() {
                self.rut_owner_names
                    .entry(rn)
                    .or_insert_with(|| cn.trim().to_owned());
            }
        }
    }

    fn focus_and_filter_by_rut(&mut self, rut_num: u32, map_rect: Rect) {
        let rut_fmt = portal_empresas::models::format_rut_u32(rut_num, 0);
        self.focus_and_filter_by_ruts(format!("RUT {rut_fmt}"), &[rut_num], map_rect);
    }

    fn focus_and_filter_by_ruts(&mut self, label: String, ruts: &[u32], map_rect: Rect) {
        self.filter_by_rut = ruts.first().copied();
        self.filter_by_rut_label = label.clone();
        self.filter_by_rut_set.clear();
        let (mut mn_x, mut mn_y, mut mx_x, mut mx_y) =
            (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for &rn in ruts {
            if let Some(v) = self.rut_to_props.get(&rn) {
                for &idx in v {
                    if self.filter_by_rut_set.insert(idx) {
                        let b = self.dataset.bboxes[idx as usize];
                        mn_x = mn_x.min(b[0]);
                        mn_y = mn_y.min(b[1]);
                        mx_x = mx_x.max(b[2]);
                        mx_y = mx_y.max(b[3]);
                    }
                }
            }
        }
        self.sync_palette_and_masks();
        self.mark_dirty();
        if mn_x.is_finite() {
            self.camera.fit_bounds(mn_x, mn_y, mx_x, mx_y, map_rect, 0.16);
            self.camera.clamp_to_chile(self.dataset.origin_mx, self.dataset.origin_my);
        }
        let cnt = self.filter_by_rut_set.len();
        self.status_msg = Some(format!("Filtrando mapa por {label} ({cnt} predios)."));
    }

    fn assign_filtered_to_folder(&mut self, target_folder: &str, skip_existing: bool) -> (usize, usize) {
        let folder = target_folder.trim();
        if folder.is_empty() {
            return (0, 0);
        }
        let indices = self.collect_filtered_indices();
        if indices.is_empty() {
            return (0, 0);
        }
        self.push_undo();
        self.ensure_active_folder(folder);

        let mut assigned = 0usize;
        let mut skipped = 0usize;
        let mut seen_rol = HashSet::with_capacity(indices.len());
        for idx in indices {
            let p = &self.dataset.props[idx as usize];
            let rol_c = self.dataset.rol_completo(p);
            if !seen_rol.insert(rol_c.clone()) {
                continue;
            }
            let is_classified = self.render_meta[idx as usize].folder_id != UNCLASSIFIED_FOLDER_ID;
            if skip_existing && is_classified {
                skipped += 1;
                continue;
            }
            let cur = self.base_meta_for(idx);
            if let Some(grp) = self.edits.group_for_role_mut(&rol_c) {
                grp.folder = folder.to_owned();
            } else {
                let mut m = cur;
                m.folder = folder.to_owned();
                self.edits.meta.insert(rol_c, m);
            }
            assigned += 1;
        }
        self.rebuild_render_index();
        self.refresh_setup_folder_choices();
        self.save_edits();
        self.status_msg = Some(format!(
            "✓ {assigned} rol(es) agregados a carpeta \"{folder}\" ({skipped} omitidos por ya tener carpeta)."
        ));
        (assigned, skipped)
    }

    fn refresh_setup_folder_choices(&mut self) {
        let mut counts: HashMap<String, HashSet<String>> = HashMap::new();
        for (i, rm) in self.render_meta.iter().enumerate() {
            if rm.folder_id == UNCLASSIFIED_FOLDER_ID {
                continue;
            }
            if let Some(f) = self.notes.folders.get(rm.folder_id as usize) {
                let p = &self.dataset.props[i];
                let rol_c = self.dataset.rol_completo(p);
                counts.entry(f.name.clone()).or_default().insert(rol_c);
            }
        }
        let mut out: Vec<(String, usize)> = counts
            .into_iter()
            .map(|(k, s)| (k, s.len()))
            .collect();
        let order_idx = |name: &str| -> usize {
            self.edits
                .folder_order
                .iter()
                .position(|n| n == name)
                .unwrap_or(usize::MAX)
        };
        out.sort_by(|a, b| order_idx(&a.0).cmp(&order_idx(&b.0)).then_with(|| a.0.cmp(&b.0)));
        self.setup.folder_choices_cache = out;
    }

    fn start_batch_vicana_for_folder(&mut self, folder_name: &str) {
        if self.setup.running {
            return;
        }
        let mut roles: Vec<(u32, u32, String, u32, u32)> = Vec::new();
        let mut seen = HashSet::new();
        for (i, rm) in self.render_meta.iter().enumerate() {
            if rm.folder_id == UNCLASSIFIED_FOLDER_ID {
                continue;
            }
            let Some(f) = self.notes.folders.get(rm.folder_id as usize) else {
                continue;
            };
            if f.name != folder_name {
                continue;
            }
            let p = &self.dataset.props[i];
            let com = &self.dataset.comunas[p.comuna_idx as usize];
            let key = (com.code, p.manzana, p.predio);
            if seen.insert(key) {
                roles.push((i as u32, com.code, com.name.clone(), p.manzana, p.predio));
            }
        }
        if roles.is_empty() {
            self.setup.last_error = Some(format!("La carpeta \"{folder_name}\" no tiene roles."));
            return;
        }
        let db_p = self.paths.vicana_db_path();
        let emp_db = self.paths.empresas_db_path();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.setup.cancel_flag = std::sync::Arc::clone(&cancel);
        self.setup.running = true;
        self.setup.last_error = None;
        self.setup.logs.clear();
        self.setup.progress_frac = 0.02;
        self.setup.progress_label = format!(
            "Consultando RUTs de \"{folder_name}\" (máx. {}, 1 req/s)…",
            sii_vicana::MAX_BATCH_VICANA_ROLES
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let (btx, brx) = std::sync::mpsc::channel();
        self.setup.rx = Some(rx);
        self.vicana_batch_rx = Some(brx);
        let fname = folder_name.to_owned();
        let total_folder = roles.len();

        std::thread::spawn(move || {
            let emp_opt = emp_db.exists().then_some(emp_db.as_path());
            let tx_cb = tx.clone();
            let tx_pause = tx.clone();
            let res = sii_vicana::lookup_roles_batch_polite_with_pause(
                &db_p,
                emp_opt,
                &roles,
                &cancel,
                |done, total, pidx, r| {
                    let frac = if total > 0 { done as f32 / total as f32 } else { 1.0 };
                    match r {
                        Ok(info) => {
                            let label = match &info.company_name {
                                Some(cn) => format!("{done}/{total} · {} → {cn}", info.rut_dv),
                                None => format!("{done}/{total} · {}", info.rut_dv),
                            };
                            let _ = tx_cb.send(etl_sii::EtlProgress::Stage { label: label.clone(), frac });
                            let _ = tx_cb.send(etl_sii::EtlProgress::Log(format!("✓ {label}")));
                            let _ = btx.send((pidx, info));
                        }
                        Err(e) => {
                            let prefix = if sii_vicana::is_role_not_found_err(&e)
                                || sii_vicana::is_service_unavailable_503(&e)
                            {
                                "ℹ"
                            } else {
                                "⚠"
                            };
                            let _ = tx_cb.send(etl_sii::EtlProgress::Log(format!("{prefix} {done}/{total}: {e}")));
                        }
                    }
                },
                |rem, done, total| {
                    let mins = rem / 60;
                    let secs = rem % 60;
                    let frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
                    let _ = tx_pause.send(etl_sii::EtlProgress::Stage {
                        label: format!(
                            "SII ocupado (503) · Reanudando en {mins}:{secs:02} ({done}/{total})…"
                        ),
                        frac,
                    });
                },
            );
            match res {
                Ok(st) => {
                    let note = if st.stopped_early {
                        " (detenido por cancelación, límite SII o errores consecutivos)"
                    } else {
                        ""
                    };
                    let msg = format!(
                        "Carpeta \"{fname}\" ({total_folder} roles): {} consultados, {} ya en caché, {} omitidos (predio 90xxx), {} no encontrados en SII{note}.",
                        st.fetched, st.skipped_cached, st.skipped_provisional, st.not_found
                    );
                    let _ = tx.send(etl_sii::EtlProgress::Done {
                        ok: true,
                        message: msg,
                        roles_updated: false,
                        catastro_updated: false,
                        entorno_updated: false,
                    });
                }
                Err(e) => {
                    let _ = tx.send(etl_sii::EtlProgress::Done {
                        ok: false,
                        message: e,
                        roles_updated: false,
                        catastro_updated: false,
                        entorno_updated: false,
                    });
                }
            }
        });
    }

    fn draw_assign_filtered_folder_window(&mut self, ctx: &egui::Context) {
        if !self.show_assign_filtered_modal {
            return;
        }
        let mut open = self.show_assign_filtered_modal;
        let mut do_apply = false;
        let mut do_cancel = false;
        let n_vis = self.filtered_match_count.unwrap_or_else(|| self.collect_filtered_indices().len());
        let folder_choices = self.folder_names_sorted();
        egui::Window::new("Guardar filtrados en carpeta")
            .id(egui::Id::new("assign_filtered_folder_win"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(360.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!("Se asignarán los {n_vis} predios que cumplen los filtros activos."))
                        .strong(),
                );
                ui.add_space(6.0);
                ui.label(RichText::new("Carpeta destino existente:").small().weak());
                egui::ComboBox::from_id_salt("assign_filtered_combo")
                    .selected_text(folder_display(&self.assign_filtered_folder))
                    .width(ui.available_width().max(180.0))
                    .show_ui(ui, |ui| {
                        for f in &folder_choices {
                            ui.selectable_value(
                                &mut self.assign_filtered_folder,
                                f.clone(),
                                folder_display(f),
                            );
                        }
                    });
                ui.add_space(4.0);
                ui.label(RichText::new("O crear nueva carpeta:").small().weak());
                ui.add(
                    egui::TextEdit::singleline(&mut self.assign_filtered_new_folder)
                        .hint_text("Ej. Campos planos >15ha")
                        .desired_width(ui.available_width().max(180.0)),
                );
                ui.add_space(4.0);
                ui.checkbox(
                    &mut self.assign_filtered_skip_existing,
                    "Omitir roles que ya están en otra carpeta (ej. Conocidos)",
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let apply_btn = egui::Button::new(
                        RichText::new(format!("📁 Guardar en carpeta ({n_vis})")).color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(37, 99, 235));
                    if ui.add_enabled(n_vis > 0, apply_btn).clicked() {
                        do_apply = true;
                    }
                    if ui.button("Cancelar").clicked() {
                        do_cancel = true;
                    }
                });
            });
        self.show_assign_filtered_modal = open && !do_cancel;
        if do_apply {
            let target = if !self.assign_filtered_new_folder.trim().is_empty() {
                let nf = self.assign_filtered_new_folder.trim().to_owned();
                self.assign_filtered_new_folder.clear();
                nf
            } else {
                self.assign_filtered_folder.clone()
            };
            self.assign_filtered_to_folder(&target, self.assign_filtered_skip_existing);
            self.show_assign_filtered_modal = false;
        }
    }

    fn run_batch_rut_match(&mut self) {
        let comuna_by_code: HashMap<u32, &str> = self
            .dataset
            .comunas
            .iter()
            .map(|c| (c.code, c.name.as_str()))
            .collect();
        let mut named_roles: Vec<(u32, String, u32, u32, String)> = Vec::new();
        for (rol_c, meta) in &self.edits.meta {
            let nm = meta.name.trim();
            if nm.is_empty() {
                continue;
            }
            let mut it = rol_c.split('-');
            if let (Some(cs), Some(ms), Some(ps), None) = (it.next(), it.next(), it.next(), it.next()) {
                if let (Ok(cc), Ok(mz), Ok(pr)) = (
                    cs.parse::<u32>(),
                    ms.parse::<u32>(),
                    ps.parse::<u32>(),
                ) {
                    let cn = comuna_by_code.get(&cc).copied().unwrap_or("").to_owned();
                    named_roles.push((cc, cn, mz, pr, nm.to_owned()));
                }
            }
        }
        for grp in &self.edits.groups {
            let nm = grp.name.trim();
            if nm.is_empty() {
                continue;
            }
            for rol_c in &grp.roles {
                let mut it = rol_c.split('-');
                if let (Some(cs), Some(ms), Some(ps), None) = (it.next(), it.next(), it.next(), it.next()) {
                    if let (Ok(cc), Ok(mz), Ok(pr)) = (
                        cs.parse::<u32>(),
                        ms.parse::<u32>(),
                        ps.parse::<u32>(),
                    ) {
                        let cn = comuna_by_code.get(&cc).copied().unwrap_or("").to_owned();
                        named_roles.push((cc, cn, mz, pr, nm.to_owned()));
                    }
                }
            }
        }
        match sii_vicana::batch_cross_reference_local(
            &self.paths.vicana_db_path(),
            &self.paths.empresas_db_path(),
            &named_roles,
        ) {
            Ok((upd_rut, matched_name, assignments)) => {
                // Índice O(1) de Conocidos + 1 único push_undo + 1 único save_edits al final!
                let conocidos_idx = self.build_conocidos_index();
                let mut pushed_undo = false;
                let mut assigned = 0usize;
                let mut commented = 0usize;
                let mut moved_conocidos = 0usize;
                for (rol_c, rut_dv, cname) in assignments {
                    let idxs = self.dataset.indices_by_rol_completo(&rol_c);
                    if let Some(&first_idx) = idxs.first() {
                        if cname.trim().is_empty() {
                            if self.assign_conocidos_if_rut_known_inner(
                                first_idx,
                                &rut_dv,
                                Some(&conocidos_idx),
                                &mut pushed_undo,
                                true,
                            ) {
                                moved_conocidos += 1;
                            }
                        } else {
                            match self.apply_company_name_to_role_inner(
                                first_idx,
                                &cname,
                                Some(&rut_dv),
                                false,
                                Some(&conocidos_idx),
                                &mut pushed_undo,
                                true,
                            ) {
                                1 => assigned += 1,
                                2 => commented += 1,
                                3 => moved_conocidos += 1,
                                _ => {}
                            }
                        }
                    }
                }
                if pushed_undo {
                    self.rebuild_render_index();
                    self.mark_dirty();
                    self.save_edits();
                }
                self.rebuild_rut_property_index();
                let msg = format!(
                    "✓ Cruce completado: {upd_rut} razón(es) social(es) desde RUT, {matched_name} RUT(s) vinculados por nombre, {assigned} rol(es) nombrados, {moved_conocidos} asignado(s) a Conocidos, {commented} guardados en comentarios (sin pisar existentes)."
                );
                self.setup.logs.push(msg.clone());
                self.status_msg = Some(msg);
            }
            Err(e) => {
                self.setup.last_error = Some(e);
            }
        }
    }

    /// Índice hash O(1) de la carpeta `Conocidos` para evitar barridos O(N×M) sobre 50.000+ fichas.
    fn build_conocidos_index(&self) -> (HashMap<u32, String>, HashMap<String, String>, HashMap<String, String>) {
        let mut by_rut: HashMap<u32, String> = HashMap::new();
        let mut by_exact: HashMap<String, String> = HashMap::new();
        let mut by_clean: HashMap<String, String> = HashMap::new();

        let conocidos_fid = self
            .notes
            .folders
            .iter()
            .position(|f| f.name.eq_ignore_ascii_case("Conocidos"))
            .map(|i| i as u16);
        if let Some(cfid) = conocidos_fid {
            for (&rn, pids) in &self.rut_to_props {
                let mut matched_any = false;
                let mut best_name = String::new();
                for &pid in pids {
                    if self
                        .render_meta
                        .get(pid as usize)
                        .map_or(false, |rm| rm.folder_id == cfid)
                    {
                        matched_any = true;
                        let m = self.base_meta_for(pid);
                        if !m.name.trim().is_empty() {
                            best_name = m.name.trim().to_owned();
                            break;
                        }
                    }
                }
                if matched_any {
                    by_rut.insert(rn, best_name);
                }
            }
        }

        let mut register_entry = |name: &str, desc: &str| {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                let ex = portal_empresas::models::normalize_ascii_upper(trimmed);
                if ex.len() >= 4 {
                    by_exact.entry(ex).or_insert_with(|| trimmed.to_owned());
                }
                let (cl, _) = portal_empresas::models::clean_owner_query(trimmed);
                if cl.len() >= 6 {
                    by_clean.entry(cl).or_insert_with(|| trimmed.to_owned());
                }
            }
            for line in desc.lines() {
                if let Some(emp) = extract_empresa_sii_name(line) {
                    let ex = portal_empresas::models::normalize_ascii_upper(emp);
                    if ex.len() >= 4 {
                        by_exact.entry(ex).or_insert_with(|| trimmed.to_owned());
                    }
                    let (cl, _) = portal_empresas::models::clean_owner_query(emp);
                    if cl.len() >= 6 {
                        by_clean.entry(cl).or_insert_with(|| trimmed.to_owned());
                    }
                }
            }
        };

        for m in self.edits.meta.values() {
            if m.folder.eq_ignore_ascii_case("Conocidos") {
                register_entry(&m.name, &m.desc);
            }
        }
        for g in &self.edits.groups {
            if g.folder.eq_ignore_ascii_case("Conocidos") {
                register_entry(&g.name, &g.desc);
            }
        }
        (by_rut, by_exact, by_clean)
    }

    fn lookup_conocidos_index(
        idx: &(HashMap<u32, String>, HashMap<String, String>, HashMap<String, String>),
        company_name: &str,
        rut_num: Option<u32>,
    ) -> Option<String> {
        if let Some(rn) = rut_num {
            if let Some(nm) = idx.0.get(&rn) {
                return Some(nm.clone());
            }
        }
        if !company_name.is_empty() {
            let ex = portal_empresas::models::normalize_ascii_upper(company_name.trim());
            if ex.len() >= 4 {
                if let Some(nm) = idx.1.get(&ex) {
                    return Some(nm.clone());
                }
            }
            let (cl, _) = portal_empresas::models::clean_owner_query(company_name);
            if cl.len() >= 6 {
                if let Some(nm) = idx.2.get(&cl) {
                    return Some(nm.clone());
                }
            }
        }
        None
    }

    /// Busca si una sociedad/propietario (por RUT o nombre) ya pertenece a la carpeta `Conocidos`.
    /// Si hay coincidencia, devuelve `Some(nombre_del_conocido)` (cadena vacía si el conocido aún no tenía nombre).
    fn find_conocidos_match(&self, company_name: &str, rut_num: Option<u32>) -> Option<String> {
        // 1. Coincidencia exacta por RUT con cualquier rol ya en Conocidos
        if let Some(rn) = rut_num {
            let conocidos_fid = self
                .notes
                .folders
                .iter()
                .position(|f| f.name.eq_ignore_ascii_case("Conocidos"))
                .map(|i| i as u16);
            if let (Some(cfid), Some(pids)) = (conocidos_fid, self.rut_to_props.get(&rn)) {
                let mut matched_any = false;
                let mut best_name = String::new();
                for &pid in pids {
                    if self
                        .render_meta
                        .get(pid as usize)
                        .map_or(false, |rm| rm.folder_id == cfid)
                    {
                        matched_any = true;
                        let m = self.base_meta_for(pid);
                        if !m.name.trim().is_empty() {
                            best_name = m.name.trim().to_owned();
                            break;
                        }
                    }
                }
                if matched_any {
                    return Some(best_name);
                }
            }
        }

        // 2. Coincidencia por nombre normalizado o razón social guardada en "Empresa SII: ..." dentro de Conocidos
        let target_exact = portal_empresas::models::normalize_ascii_upper(company_name.trim());
        let (target_clean, _) = portal_empresas::models::clean_owner_query(company_name);
        if target_exact.len() < 4 && target_clean.len() < 6 {
            return None;
        }
        let matches_raw = |raw: &str| -> bool {
            let ex = portal_empresas::models::normalize_ascii_upper(raw.trim());
            if target_exact.len() >= 4 && ex.len() >= 4 && ex == target_exact {
                return true;
            }
            if target_clean.len() >= 6 {
                let (cl, _) = portal_empresas::models::clean_owner_query(raw);
                if cl.len() >= 6 && cl == target_clean {
                    return true;
                }
            }
            false
        };
        let matches_entry = |name: &str, desc: &str| -> bool {
            if !name.trim().is_empty() && matches_raw(name) {
                return true;
            }
            for line in desc.lines() {
                if let Some(emp) = extract_empresa_sii_name(line) {
                    if matches_raw(emp) {
                        return true;
                    }
                }
            }
            false
        };
        for m in self.edits.meta.values() {
            if m.folder.eq_ignore_ascii_case("Conocidos") && matches_entry(&m.name, &m.desc) {
                return Some(m.name.trim().to_owned());
            }
        }
        for g in &self.edits.groups {
            if g.folder.eq_ignore_ascii_case("Conocidos") && matches_entry(&g.name, &g.desc) {
                return Some(g.name.trim().to_owned());
            }
        }
        None
    }

    /// Si el RUT devuelto por SII ya existe en `Conocidos` (aunque no tenga razón social de empresa),
    /// asigna el rol automáticamente a la carpeta `Conocidos` y conserva el nombre del conocido
    /// si la propiedad todavía no tenía nombre propio.
    fn assign_conocidos_if_rut_known(&mut self, idx: u32, rut_dv: &str) -> bool {
        let mut pushed = false;
        self.assign_conocidos_if_rut_known_inner(idx, rut_dv, None, &mut pushed, false)
    }

    fn assign_conocidos_if_rut_known_inner(
        &mut self,
        idx: u32,
        rut_dv: &str,
        conocidos_idx: Option<&(HashMap<u32, String>, HashMap<String, String>, HashMap<String, String>)>,
        pushed_undo: &mut bool,
        batch_mode: bool,
    ) -> bool {
        if (idx as usize) >= self.dataset.props.len() {
            return false;
        }
        let Some(rn) = sii_vicana::parse_rut_num(rut_dv) else {
            return false;
        };
        let mut meta = self.base_meta_for(idx);
        if meta.folder.eq_ignore_ascii_case("Conocidos") {
            return false;
        }
        let found = match conocidos_idx {
            Some(cidx) => Self::lookup_conocidos_index(cidx, "", Some(rn)),
            None => self.find_conocidos_match("", Some(rn)),
        };
        let Some(known_name) = found else {
            return false;
        };
        let rol_c = self.dataset.rol_completo(&self.dataset.props[idx as usize]);
        if !*pushed_undo {
            self.push_undo();
            *pushed_undo = true;
        }
        self.ensure_active_folder("Conocidos");
        meta.folder = "Conocidos".to_owned();
        if meta.name.trim().is_empty() && !known_name.is_empty() {
            meta.name = known_name.clone();
        }
        let folder_now = meta.folder.clone();
        let name_now = meta.name.clone();
        if let Some(grp) = self.edits.group_for_role_mut(&rol_c) {
            grp.folder = folder_now.clone();
            if grp.name.trim().is_empty() && !name_now.is_empty() {
                grp.name = name_now.clone();
            }
            let group_roles = grp.roles.clone();
            for r in &group_roles {
                self.edits.meta.remove(r);
            }
            if !batch_mode {
                self.update_roles_render_meta(&group_roles, &folder_now, &name_now, true);
            }
        } else {
            self.edits.meta.insert(rol_c.clone(), meta);
            if !batch_mode {
                self.update_roles_render_meta(std::slice::from_ref(&rol_c), &folder_now, &name_now, true);
            }
        }
        if !batch_mode {
            self.mark_dirty();
            self.save_edits();
            self.status_msg = Some(if name_now.is_empty() {
                format!("✓ {rol_c} asignado automáticamente a 'Conocidos' por coincidencia de RUT ({rut_dv}).")
            } else {
                format!("✓ {rol_c} asignado automáticamente a 'Conocidos' ({name_now}).")
            });
        }
        true
    }

    /// Asigna razón social de empresa a una propiedad **sin pisar** nombres existentes ni la carpeta `Conocidos`.
    /// Si la sociedad/RUT coincide con alguien ya en `Conocidos`, mueve el rol a la carpeta `Conocidos`
    /// (conservando su color) y hereda el **nombre del conocido** si el predio aún no tenía nombre propio.
    /// Retorna: `0` = sin cambio, `1` = asignado como nombre, `2` = guardado en comentarios, `3` = movido a `Conocidos`.
    fn apply_company_name_to_role(
        &mut self,
        idx: u32,
        company_name: &str,
        rut_dv_opt: Option<&str>,
        force_overwrite: bool,
    ) -> u8 {
        let mut pushed = false;
        self.apply_company_name_to_role_inner(
            idx,
            company_name,
            rut_dv_opt,
            force_overwrite,
            None,
            &mut pushed,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_company_name_to_role_inner(
        &mut self,
        idx: u32,
        company_name: &str,
        rut_dv_opt: Option<&str>,
        force_overwrite: bool,
        conocidos_idx: Option<&(HashMap<u32, String>, HashMap<String, String>, HashMap<String, String>)>,
        pushed_undo: &mut bool,
        batch_mode: bool,
    ) -> u8 {
        let name_clean = company_name.trim();
        if name_clean.is_empty() || (idx as usize) >= self.dataset.props.len() {
            return 0;
        }
        let rol_c = self.dataset.rol_completo(&self.dataset.props[idx as usize]);
        let mut meta = self.base_meta_for(idx);
        let is_conocidos = meta.folder.eq_ignore_ascii_case("Conocidos");
        let name_empty = meta.name.trim().is_empty();
        let rut_num = rut_dv_opt.and_then(sii_vicana::parse_rut_num);
        let known_match_name = if !force_overwrite && !is_conocidos {
            match conocidos_idx {
                Some(cidx) => Self::lookup_conocidos_index(cidx, name_clean, rut_num),
                None => self.find_conocidos_match(name_clean, rut_num),
            }
        } else {
            None
        };
        let matches_conocidos = known_match_name.is_some();

        if meta.name.trim().eq_ignore_ascii_case(name_clean)
            && !force_overwrite
            && !matches_conocidos
        {
            return 0;
        }

        let outcome: u8;
        if let Some(known_name) = known_match_name {
            // Mover a carpeta "Conocidos" (hereda color) y heredar el nombre del conocido si estaba vacío
            if !*pushed_undo {
                self.push_undo();
                *pushed_undo = true;
            }
            self.ensure_active_folder("Conocidos");
            meta.folder = "Conocidos".to_owned();
            if name_empty && !known_name.is_empty() {
                meta.name = known_name;
            }
            let tag = match rut_dv_opt.filter(|s| !s.trim().is_empty()) {
                Some(rd) => format!("Empresa SII: {name_clean} (RUT {rd})"),
                None => format!("Empresa SII: {name_clean}"),
            };
            if !meta.desc.to_lowercase().contains(&name_clean.to_lowercase()) {
                if meta.desc.trim().is_empty() {
                    meta.desc = tag;
                } else {
                    meta.desc.push('\n');
                    meta.desc.push_str(&tag);
                }
            }
            outcome = 3;
        } else if force_overwrite || (name_empty && !is_conocidos) {
            if !*pushed_undo {
                self.push_undo();
                *pushed_undo = true;
            }
            meta.name = name_clean.to_owned();
            outcome = 1;
        } else {
            // Preservar apodo/nombre existente o carpeta Conocidos: guardar empresa SII en comentarios
            let tag = match rut_dv_opt.filter(|s| !s.trim().is_empty()) {
                Some(rd) => format!("Empresa SII: {name_clean} (RUT {rd})"),
                None => format!("Empresa SII: {name_clean}"),
            };
            if meta.desc.to_lowercase().contains(&name_clean.to_lowercase()) {
                return 0;
            }
            if !*pushed_undo {
                self.push_undo();
                *pushed_undo = true;
            }
            if meta.desc.trim().is_empty() {
                meta.desc = tag;
            } else {
                meta.desc.push('\n');
                meta.desc.push_str(&tag);
            }
            outcome = 2;
        }

        let folder_now = meta.folder.clone();
        let name_now = meta.name.clone();
        let visual_changed = outcome == 1 || outcome == 3;
        if let Some(grp) = self.edits.group_for_role_mut(&rol_c) {
            grp.name = meta.name.clone();
            grp.folder = meta.folder.clone();
            grp.desc = meta.desc.clone();
            let group_roles = grp.roles.clone();
            for r in &group_roles {
                self.edits.meta.remove(r);
            }
            if !batch_mode {
                self.update_roles_render_meta(&group_roles, &folder_now, &name_now, visual_changed);
            }
        } else {
            self.edits.meta.insert(rol_c.clone(), meta);
            if !batch_mode {
                self.update_roles_render_meta(
                    std::slice::from_ref(&rol_c),
                    &folder_now,
                    &name_now,
                    visual_changed,
                );
            }
        }
        if !batch_mode {
            self.mark_dirty();
            self.save_edits();
            self.status_msg = Some(match outcome {
                1 => format!("✓ Nombre asignado a {rol_c}: {name_clean}"),
                3 => format!("✓ {rol_c} asignado automáticamente a 'Conocidos' ({name_clean})."),
                _ => format!("✓ Empresa SII agregada en comentarios de {rol_c} (se mantuvo nombre/Conocidos)."),
            });
        }
        outcome
    }

    fn base_meta_for(&self, idx: u32) -> MetaEdit {
        let p = &self.dataset.props[idx as usize];
        let rol_c = self.dataset.rol_completo(p);
        // Los grupos fusionados tienen prioridad sobre META obsoleta para mantener 100% de coherencia
        if let Some(g) = self.edits.group_for_role(&rol_c) {
            return MetaEdit {
                name: g.name.clone(),
                folder: g.folder.clone(),
                desc: g.desc.clone(),
                links: g.links.clone(),
            };
        }
        if let Some(m) = self.edits.meta.get(&rol_c) {
            return m.clone();
        }
        if let Some(e) = self.notes.primary_entry_for(idx) {
            let folder = self
                .notes
                .folders
                .get(e.folder_idx as usize)
                .map(|f| f.name.clone())
                .unwrap_or_else(|| "Roles".into());
            let name = if e.name.trim().is_empty() {
                self.entorno
                    .remate_for_prop(idx)
                    .map(|r| r.deudor.trim().to_owned())
                    .unwrap_or_default()
            } else {
                e.name.clone()
            };
            return MetaEdit {
                name,
                folder,
                desc: e.desc.clone(),
                links: e.links.clone(),
            };
        }
        let default_name = self
            .entorno
            .remate_for_prop(idx)
            .map(|r| r.deudor.trim().to_owned())
            .unwrap_or_default();
        MetaEdit {
            name: default_name,
            folder: "Roles".into(),
            desc: String::new(),
            links: Vec::new(),
        }
    }

    fn open_merge_editor(&mut self) {
        let mut init_name = String::new();
        let mut init_folder = String::new();
        let mut init_desc = String::new();
        let mut init_links: Vec<String> = Vec::new();
        for &idx in &self.multi_selected {
            let m = self.base_meta_for(idx);
            if init_name.is_empty() && !m.name.trim().is_empty() {
                init_name = m.name.trim().to_owned();
            }
            if init_folder.is_empty()
                && self.render_meta[idx as usize].folder_id != UNCLASSIFIED_FOLDER_ID
                && !m.folder.is_empty()
            {
                init_folder = m.folder.clone();
            }
            if init_desc.is_empty() && !m.desc.trim().is_empty() {
                init_desc = m.desc.trim().to_owned();
            }
            for l in m.links {
                if !init_links.contains(&l) {
                    init_links.push(l);
                }
            }
        }
        self.merge_draft = MergeDraft {
            open: true,
            name: init_name,
            folder: if init_folder.is_empty() {
                "Conocidos".into()
            } else {
                init_folder
            },
            new_folder: String::new(),
            desc: init_desc,
            links_text: init_links.join("\n"),
        };
        self.bulk_draft.open = false;
    }

    fn open_bulk_editor(&mut self) {
        if let Some(&first_idx) = self.multi_selected.first() {
            let base = self.base_meta_for(first_idx);
            self.bulk_draft = BulkEditDraft {
                open: true,
                apply_name: !base.name.is_empty(),
                name: base.name,
                apply_folder: true,
                folder: if base.folder.is_empty() {
                    "Roles".into()
                } else {
                    base.folder
                },
                new_folder: String::new(),
                apply_desc: false,
                desc: base.desc,
                apply_links: false,
                links_text: base.links.join("\n"),
            };
        }
        self.merge_draft.open = false;
    }

    fn ensure_active_folder(&mut self, name: &str) -> u16 {
        self.edits.hidden_folders.retain(|h| h != name);
        let fid = self.notes.ensure_folder(name);
        self.folder_enabled.entry(name.to_owned()).or_insert(true);
        fid
    }

    fn ensure_known_folders_from_edits(&mut self) {
        self.notes.ensure_folder("Roles");
        self.folder_enabled.entry("Roles".into()).or_insert(true);
        let hidden: HashSet<String> = self.edits.hidden_folders.iter().cloned().collect();
        for &fname in STANDARD_FOLDERS {
            if fname != "Roles" && !hidden.contains(fname) {
                self.notes.ensure_folder(fname);
                self.folder_enabled.entry(fname.to_owned()).or_insert(true);
            }
        }
        let order_clone = self.edits.folder_order.clone();
        for fname in order_clone {
            if !hidden.contains(&fname) {
                self.notes.ensure_folder(&fname);
                self.folder_enabled.entry(fname).or_insert(true);
            }
        }
        let meta_folders: Vec<String> = self
            .edits
            .meta
            .values()
            .filter(|m| !m.folder.is_empty() && !hidden.contains(&m.folder))
            .map(|m| m.folder.clone())
            .collect();
        for fname in meta_folders {
            self.notes.ensure_folder(&fname);
            self.folder_enabled.entry(fname).or_insert(true);
        }
        let grp_folders: Vec<String> = self
            .edits
            .groups
            .iter()
            .filter(|g| !g.folder.is_empty() && !hidden.contains(&g.folder))
            .map(|g| g.folder.clone())
            .collect();
        for fname in grp_folders {
            self.notes.ensure_folder(&fname);
            self.folder_enabled.entry(fname).or_insert(true);
        }
    }

    fn folder_names_sorted(&self) -> Vec<String> {
        let mut available: HashSet<String> = self
            .notes
            .folders
            .iter()
            .map(|f| f.name.clone())
            .filter(|n| n == "Roles" || !self.edits.hidden_folders.iter().any(|h| h == n))
            .collect();
        let mut out: Vec<String> = Vec::with_capacity(available.len());
        for name in &self.edits.folder_order {
            if available.remove(name) {
                out.push(name.clone());
            }
        }
        let mut rest: Vec<String> = available.into_iter().collect();
        rest.sort();
        out.extend(rest);
        out
    }

    fn create_folder(&mut self, raw_name: &str) -> Result<(), String> {
        let name = raw_name.trim();
        if name.is_empty() {
            return Err("Escribe un nombre para la carpeta.".into());
        }
        if name.contains('\t') || name.contains('\n') || name.contains('\r') {
            return Err("El nombre no puede contener tabulaciones ni saltos de línea.".into());
        }
        if self
            .folder_names_sorted()
            .iter()
            .any(|f| f.eq_ignore_ascii_case(name))
        {
            return Err(format!("Ya existe la carpeta \"{name}\"."));
        }
        self.push_undo();
        let mut order = self.folder_names_sorted();
        self.ensure_active_folder(name);
        if !order.iter().any(|f| f == name) {
            order.push(name.to_owned());
        }
        self.edits.folder_order = order;
        self.refresh_setup_folder_choices();
        self.sync_palette_and_masks();
        self.save_edits();
        self.status_msg = Some(format!("✓ Carpeta \"{name}\" creada."));
        Ok(())
    }

    fn move_folder(&mut self, name: &str, delta: isize) {
        let all = self.folder_names_sorted();
        let is_venta = name.starts_with("En venta");
        let mut other: Vec<String> = all
            .iter()
            .filter(|n| !n.starts_with("En venta"))
            .cloned()
            .collect();
        let mut venta: Vec<String> = all
            .iter()
            .filter(|n| n.starts_with("En venta"))
            .cloned()
            .collect();
        let list = if is_venta { &mut venta } else { &mut other };
        let Some(pos) = list.iter().position(|n| n == name) else {
            return;
        };
        let target = pos as isize + delta;
        if target < 0 || target as usize >= list.len() {
            return;
        }
        self.push_undo();
        list.swap(pos, target as usize);
        other.extend(venta);
        self.edits.folder_order = other;
        self.refresh_setup_folder_choices();
        self.save_edits();
        self.status_msg = Some(format!("Orden de carpetas actualizado ({name})."));
    }

    fn reset_folder_order(&mut self) {
        if self.edits.folder_order.is_empty() {
            return;
        }
        self.push_undo();
        self.edits.folder_order.clear();
        self.refresh_setup_folder_choices();
        self.save_edits();
        self.status_msg = Some("Orden de carpetas restablecido a alfabético.".into());
    }

    fn rename_folder(&mut self, old_name: &str, raw_new_name: &str) -> Result<(), String> {
        if old_name == "Roles" {
            return Err("La carpeta 'Roles' es base del sistema y no se puede renombrar.".into());
        }
        let new_name = raw_new_name.trim();
        if new_name.is_empty() {
            return Err("El nuevo nombre no puede estar vacío.".into());
        }
        if new_name.contains('\t') || new_name.contains('\n') || new_name.contains('\r') {
            return Err("El nombre no puede contener tabulaciones ni saltos de línea.".into());
        }
        if new_name == old_name {
            return Ok(());
        }
        if new_name == "Roles" {
            return Err("'Roles' está reservada por el sistema.".into());
        }
        let case_only = old_name.eq_ignore_ascii_case(new_name);
        if !case_only
            && self
                .folder_names_sorted()
                .iter()
                .any(|f| f != old_name && f.eq_ignore_ascii_case(new_name))
        {
            return Err(format!("Ya existe otra carpeta llamada \"{new_name}\"."));
        }

        self.push_undo();
        let mut order = self.folder_names_sorted();
        let mut renamed_meta = 0usize;
        for m in self.edits.meta.values_mut() {
            if m.folder == old_name {
                m.folder = new_name.to_owned();
                renamed_meta += 1;
            }
        }
        let mut renamed_groups = 0usize;
        for g in &mut self.edits.groups {
            if g.folder == old_name {
                g.folder = new_name.to_owned();
                renamed_groups += 1;
            }
        }
        if let Some(col) = self.edits.folder_colors.remove(old_name) {
            self.edits.folder_colors.insert(new_name.to_owned(), col);
        }
        if let Some(en) = self.folder_enabled.remove(old_name) {
            self.folder_enabled.insert(new_name.to_owned(), en);
        } else {
            self.folder_enabled.insert(new_name.to_owned(), true);
        }
        for slot in &mut order {
            if slot == old_name {
                *slot = new_name.to_owned();
            }
        }
        let mut dedup_order = Vec::with_capacity(order.len());
        for s in order {
            if !dedup_order.contains(&s) {
                dedup_order.push(s);
            }
        }
        self.edits.folder_order = dedup_order;
        self.edits.hidden_folders.retain(|h| h != new_name);
        if STANDARD_FOLDERS.contains(&old_name)
            && !case_only
            && !self.edits.hidden_folders.iter().any(|h| h == old_name)
        {
            self.edits.hidden_folders.push(old_name.to_owned());
        }
        self.notes.rename_folder(old_name, new_name);
        self.sync_folder_colors_from_edits();
        self.rebuild_render_index();
        self.refresh_setup_folder_choices();
        self.save_edits();
        self.status_msg = Some(format!(
            "✓ Carpeta renombrada: \"{old_name}\" → \"{new_name}\" ({renamed_meta} rol(es), {renamed_groups} fusión(es))."
        ));
        Ok(())
    }

    fn delete_folder(&mut self, name: &str) -> Result<(usize, usize), String> {
        if name == "Roles" {
            return Err("La carpeta 'Roles' es base del sistema y no se puede eliminar.".into());
        }
        self.push_undo();
        let meta_keys: Vec<String> = self
            .edits
            .meta
            .iter()
            .filter(|(_, m)| m.folder == name)
            .map(|(k, _)| k.clone())
            .collect();
        let mut cleared_unclassified = 0usize;
        let mut kept_in_roles = 0usize;
        for k in meta_keys {
            let is_empty_meta = self.edits.meta.get(&k).map_or(false, |m| {
                m.name.trim().is_empty() && m.desc.trim().is_empty() && m.links.is_empty()
            });
            if is_empty_meta {
                self.edits.meta.remove(&k);
                cleared_unclassified += 1;
            } else if let Some(m) = self.edits.meta.get_mut(&k) {
                m.folder = "Roles".to_owned();
                kept_in_roles += 1;
            }
        }
        for g in &mut self.edits.groups {
            if g.folder == name {
                g.folder = "Roles".to_owned();
                kept_in_roles += g.roles.len();
            }
        }
        self.edits.folder_colors.remove(name);
        self.folder_enabled.remove(name);
        self.edits.folder_order.retain(|f| f != name);
        if !self.edits.hidden_folders.iter().any(|h| h == name) {
            self.edits.hidden_folders.push(name.to_owned());
        }
        self.notes.remove_folder_if_unused(name);
        self.rebuild_render_index();
        self.refresh_setup_folder_choices();
        self.save_edits();
        if cleared_unclassified == 0 && kept_in_roles == 0 {
            self.status_msg = Some(format!("✓ Carpeta \"{name}\" eliminada."));
        } else {
            self.status_msg = Some(format!(
                "✓ Carpeta \"{name}\" eliminada ({cleared_unclassified} sin clasificar, {kept_in_roles} con notas/nombre conservados en 'Roles')."
            ));
        }
        Ok((cleared_unclassified, kept_in_roles))
    }

    fn draw_top_toolbar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_toolbar")
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(15, 23, 36))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(39, 51, 70)))
                    .inner_margin(egui::Margin::symmetric(10, 6)),
            )
            .show(ctx, |ui| {
                // Fila 1: Herramientas (izq) y Acciones/Ventanas (der)
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(self.show_sidebar, if self.show_sidebar { "◀ Panel" } else { "▶ Panel" })
                        .on_hover_text("Mostrar u ocultar panel lateral (H)")
                        .clicked()
                    {
                        self.show_sidebar = !self.show_sidebar;
                    }
                    ui.separator();
                    if ui
                        .selectable_label(self.mode == ToolMode::Browse, "🖱 Navegar")
                        .clicked()
                    {
                        self.stop_edit_shape();
                        self.mode = ToolMode::Browse;
                    }
                    if ui
                        .selectable_label(self.mode == ToolMode::MergeSelect, "🔗 Fusionar (G)")
                        .on_hover_text("Seleccionar varios predios para apilar avalúos/destinos y fusionarlos")
                        .clicked()
                    {
                        self.stop_edit_shape();
                        if self.mode == ToolMode::MergeSelect {
                            self.mode = ToolMode::Browse;
                        } else {
                            self.mode = ToolMode::MergeSelect;
                            if self.multi_selected.is_empty() {
                                if let Some(s) = self.selected {
                                    self.multi_selected.push(s);
                                }
                            }
                        }
                    }
                    if ui
                        .selectable_label(self.mode == ToolMode::Ruler, "📏 Regla (M)")
                        .clicked()
                    {
                        self.stop_edit_shape();
                        self.mode = if self.mode == ToolMode::Ruler {
                            ToolMode::Browse
                        } else {
                            ToolMode::Ruler
                        };
                    }
                    if ui
                        .add_enabled(
                            !self.undo_stack.is_empty(),
                            egui::Button::new(format!("↶ ({})", self.undo_stack.len())),
                        )
                        .on_hover_text("Deshacer última acción (Ctrl+Z)")
                        .clicked()
                    {
                        self.perform_undo();
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let cfg_btn = egui::Button::new(RichText::new("⚙ Datos y Comunas").color(Color32::WHITE))
                            .fill(Color32::from_rgb(37, 99, 235));
                        if ui
                            .add(cfg_btn)
                            .on_hover_text("Agregar regiones/comunas, cargar Catastro SII con ClaveÚnica o actualizar Entorno")
                            .clicked()
                        {
                            if !self.setup.running {
                                let names: Vec<String> =
                                    self.dataset.comunas.iter().map(|c| c.name.clone()).collect();
                                self.setup.sync_loaded_names(&names);
                                self.refresh_setup_folder_choices();
                            }
                            self.setup.open = true;
                        }
                        if ui.selectable_label(self.clipboard.open, "📋 Portapapeles").clicked() {
                            self.clipboard.open = !self.clipboard.open;
                        }
                        if ui
                            .selectable_label(self.portal_empresas.open, "🏢 Empresas SII")
                            .on_hover_text("Abrir Portal Empresas SII (directorio de 1,7M+ empresas y grafo de dueños/socios)")
                            .clicked()
                        {
                            if self.portal_empresas.open {
                                self.portal_empresas.open = false;
                            } else {
                                self.portal_empresas.open_window();
                            }
                        }
                        if ui.selectable_label(self.calc.open, "Calc (K)").clicked() {
                            self.calc.open = !self.calc.open;
                        }
                        ui.menu_button("📤 Exportar", |ui| {
                            let n_vis = self.filtered_match_count.unwrap_or(self.dataset.props.len());
                            ui.label(
                                RichText::new(format!("Exportar según filtros activos ({n_vis} aprox.)"))
                                    .small()
                                    .weak(),
                            );
                            ui.separator();
                            if ui.button("📊 Excel (.xlsx) con Resumen").clicked() {
                                ui.close_menu();
                                self.run_filtered_export(ExportFormat::Xlsx);
                            }
                            if ui.button("🌍 Google Earth (.kmz)").clicked() {
                                ui.close_menu();
                                self.run_filtered_export(ExportFormat::Kmz);
                            }
                            if ui.button("📄 Google Earth (.kml)").clicked() {
                                ui.close_menu();
                                self.run_filtered_export(ExportFormat::Kml);
                            }
                        });
                    });
                });

                ui.add_space(4.0);
                // Fila 2: Visualización rápida y filtros activos (horizontal_wrapped para nunca solaparse)
                ui.horizontal_wrapped(|ui| {
                    let clean_btn = if self.hide_all_polygons {
                        egui::Button::new(RichText::new("👁 Mostrar polígonos (V)").color(Color32::WHITE))
                            .fill(Color32::from_rgb(14, 116, 144))
                    } else {
                        egui::Button::new("👁 Mapa limpio (V)")
                    };
                    if ui
                        .add(clean_btn)
                        .on_hover_text("Ocultar o mostrar temporalmente TODOS los polígonos y capas dejando solo el mapa satelital (sin borrar filtros)")
                        .clicked()
                    {
                        self.hide_all_polygons = !self.hide_all_polygons;
                    }
                    if self.entorno.loaded {
                        let urb_btn = if self.show_urban_limit {
                            egui::Button::new(RichText::new("Radio urbano").color(Color32::WHITE))
                                .fill(Color32::from_rgb(8, 145, 178))
                        } else {
                            egui::Button::new("Radio urbano")
                        };
                        if ui.add(urb_btn).clicked() {
                            self.show_urban_limit = !self.show_urban_limit;
                        }
                    }
                    let n_filt = self.active_filter_count();
                    let pause_btn = if self.filters_bypassed {
                        egui::Button::new(RichText::new(format!("▶ Activar filtros ({n_filt})")).color(Color32::WHITE))
                            .fill(Color32::from_rgb(180, 83, 9))
                    } else {
                        egui::Button::new("⏸ Pausar")
                    };
                    if ui
                        .add_enabled(n_filt > 0 || self.filters_bypassed, pause_btn)
                        .on_hover_text("Desactivar o reactivar filtros temporalmente")
                        .clicked()
                    {
                        self.filters_bypassed = !self.filters_bypassed;
                        self.mark_dirty();
                    }
                    if let Some(rn) = self.filter_by_rut {
                        let lbl_short = if self.filter_by_rut_label.is_empty() {
                            format!("RUT {}", portal_empresas::models::format_rut_u32(rn, 0))
                        } else {
                            self.filter_by_rut_label.clone()
                        };
                        let cnt = self.filter_by_rut_set.len();
                        let rbtn = egui::Button::new(
                            RichText::new(format!("🏢 {lbl_short} ({cnt}) ✕")).color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(14, 116, 144));
                        if ui
                            .add(rbtn)
                            .on_hover_text("Quitar filtro por RUT/Grupo y volver a mostrar todos los predios")
                            .clicked()
                        {
                            self.filter_by_rut = None;
                            self.filter_by_rut_label.clear();
                            self.filter_by_rut_set.clear();
                            self.sync_palette_and_masks();
                        }
                    }
                    if n_filt > 0
                        && ui
                            .button("📁 → Carpeta")
                            .on_hover_text("Guardar todos los predios que cumplen los filtros activos en una carpeta")
                            .clicked()
                    {
                        self.show_assign_filtered_modal = true;
                    }
                    if n_filt > 0
                        && ui
                            .add(
                                egui::Button::new(RichText::new(format!("✖ Limpiar ({n_filt})")).color(Color32::WHITE))
                                    .fill(Color32::from_rgb(185, 28, 28)),
                            )
                            .clicked()
                    {
                        self.reset_all_filters();
                    }
                    if self.catastro_idx_rx.is_some() {
                        ui.label(
                            RichText::new("⏳ Indexando catastro…")
                                .small()
                                .color(Color32::from_rgb(251, 191, 36)),
                        );
                    }
                });
            });
    }

    fn draw_sidebar(&mut self, ctx: &egui::Context, last_map_rect: Rect) {
        egui::SidePanel::left("sidebar")
            .resizable(true)
            .default_width(335.0)
            .min_width(275.0)
            .max_width(480.0)
            .show(ctx, |ui| {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!(
                        "{} predios SII · {} clasificados · {} cambios",
                        self.dataset.props.len(),
                        self.classified_role_count,
                        self.edits.total_changes()
                    ))
                    .small()
                    .weak(),
                );
                ui.add_space(4.0);

                ui.label(RichText::new("🔍 Buscar dueño, ROL, nota o dirección").strong());
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.search_query)
                        .hint_text("Ej: 218-36, propietario, avenida, parcela")
                        .desired_width(f32::INFINITY),
                );
                if resp.changed() {
                    self.run_search();
                }

                if !self.search_results.is_empty() {
                    let results = self.search_results.clone();
                    let mut clicked_idx: Option<u32> = None;
                    let mut dbl_idx: Option<u32> = None;
                    egui::ScrollArea::vertical()
                        .id_salt("search_scroll")
                        .max_height(145.0)
                        .show(ui, |ui| {
                            for idx in results {
                                let p = &self.dataset.props[idx as usize];
                                let com_name = self
                                    .dataset
                                    .comunas
                                    .get(p.comuna_idx as usize)
                                    .map(|c| c.name.as_str())
                                    .unwrap_or("?");
                                let rm = self.render_meta[idx as usize];
                                let tag = if rm.name_idx != NO_NAME {
                                    format!("★ {} · ", self.resolved_names[rm.name_idx as usize])
                                } else {
                                    String::new()
                                };
                                let label = format!(
                                    "{tag}{}-{} · {com_name} · {}",
                                    p.manzana,
                                    p.predio,
                                    self.dataset.direccion(p)
                                );
                                let r = ui.selectable_label(self.selected == Some(idx), label);
                                if r.double_clicked() {
                                    dbl_idx = Some(idx);
                                } else if r.clicked() {
                                    clicked_idx = Some(idx);
                                }
                            }
                        });
                    if let Some(i) = dbl_idx {
                        self.select_property_no_zoom(i);
                        self.focus_property(i, last_map_rect);
                    } else if let Some(i) = clicked_idx {
                        self.select_property_no_zoom(i);
                    }
                    ui.label(
                        RichText::new("Clic: ver ficha arriba a la derecha · Doble clic: ir")
                            .small()
                            .weak(),
                    );
                } else if !self.search_query.trim().is_empty() {
                    ui.label(RichText::new("Sin coincidencias").small().weak());
                }

                ui.separator();

                egui::ScrollArea::vertical()
                    .id_salt("sidebar_main_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // 1. Carpetas (anclado o en pop-up flotante)
                        if self.popout_folders {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Carpetas (en ventana flotante)")
                                        .small()
                                        .weak(),
                                );
                                if ui.small_button("↙ Devolver").clicked() {
                                    self.popout_folders = false;
                                }
                            });
                        } else {
                            self.draw_folder_tree(ui, true);
                        }
                        ui.separator();

                        // 2. Regiones y Comunas (anclado o en pop-up flotante)
                        if self.popout_comunas {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Regiones / Comunas (en ventana flotante)")
                                        .small()
                                        .weak(),
                                );
                                if ui.small_button("↙ Devolver").clicked() {
                                    self.popout_comunas = false;
                                }
                            });
                        } else {
                            self.draw_comunas_panel(ui, true);
                        }

                        ui.separator();
                        // 3. Filtros avanzados (anclado o en pop-up flotante)
                        if self.popout_filters {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Filtros (en ventana flotante)")
                                        .small()
                                        .weak(),
                                );
                                if ui.small_button("↙ Devolver").clicked() {
                                    self.popout_filters = false;
                                }
                            });
                        } else {
                            self.draw_filters_panel(ui, true);
                        }
                        ui.separator();

                        ui.label(RichText::new("Mapa y visualización").strong());
                        egui::ComboBox::from_id_salt("basemap_combo")
                            .selected_text(self.base_map.label())
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for m in [
                                    BaseMap::EsriSatellite,
                                    BaseMap::OpenStreetMap,
                                    BaseMap::EsriTopo,
                                ] {
                                    ui.selectable_value(&mut self.base_map, m, m.label());
                                }
                            });

                        ui.checkbox(&mut self.show_outline, "Contornos");
                        ui.checkbox(&mut self.show_fill, "Relleno translúcido");
                        ui.checkbox(&mut self.show_labels, "Etiquetas sin solapamiento");
                        if self.entorno.loaded {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("Capas V2 (entorno)")
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(45, 212, 191)),
                            );
                            ui.checkbox(
                                &mut self.show_urban_limit,
                                format!("Radio urbano MINVU ({})", self.entorno.urban_polys.len()),
                            );
                            ui.checkbox(
                                &mut self.show_wetlands,
                                format!("Humedales CONAF/MMA ({})", self.entorno.wetland_polys.len()),
                            );
                            ui.checkbox(
                                &mut self.show_prc_risk,
                                format!("Áreas de riesgo PRC ({})", self.entorno.riesgo_polys.len()),
                            );
                            ui.checkbox(
                                &mut self.show_remates,
                                format!("Resaltar remates TGR ({})", self.entorno.remates.len()),
                            );
                        }
                        if self.terreno.loaded_terreno || self.terreno.loaded_hidro {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("Terreno e Hidrografía (Copernicus 30 m / DGA)")
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(134, 239, 172)),
                            );
                            if self.terreno.loaded_terreno {
                                ui.checkbox(&mut self.show_terrain_slope, "Pendiente (verde–rojo)");
                                ui.checkbox(&mut self.show_terrain_relief, "Relieve / Sombreado");
                                ui.add(
                                    egui::Slider::new(&mut self.terrain_alpha, 0.1..=1.0)
                                        .text("Opacidad terreno"),
                                );
                            }
                            if self.terreno.loaded_hidro {
                                ui.checkbox(
                                    &mut self.show_rios_dga,
                                    format!("Ríos oficiales DGA ({})", self.terreno.rio_count),
                                );
                            }
                            if self.terreno.loaded_terreno {
                                ui.label(
                                    RichText::new("DEM: Copernicus GLO-30 (referencial 30 m) © DLR/Airbus/ESA")
                                        .small()
                                        .weak(),
                                );
                            }
                        }
                        if self.suelos.loaded {
                            ui.add_space(4.0);
                            ui.checkbox(
                                &mut self.show_soil_overlay,
                                "Overlay Clases de Suelo CIREN (I–VIII)",
                            );
                        }
                        if ui
                            .add(
                                egui::Slider::new(&mut self.fill_opacity, 0.0..=1.5)
                                    .text("Opacidad relleno"),
                            )
                            .changed()
                        {
                            self.sync_palette_and_masks();
                        }
                        ui.add(
                            egui::Slider::new(&mut self.outline_width, 0.5..=3.0)
                                .text("Grosor borde"),
                        );

                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Ver todo (F)").clicked() {
                                self.fit_all(last_map_rect);
                            }
                            if ui
                                .button("📊 Exportar Excel")
                                .on_hover_text("Exporta los predios visibles (según filtros activos) a Excel (.xlsx) con link a Google Maps")
                                .clicked()
                            {
                                self.run_filtered_export(ExportFormat::Xlsx);
                            }
                            if ui.button("Limpiar caché").clicked() {
                                match self.tiles.clear_disk_cache() {
                                    Ok(_) => {
                                        self.status_msg = Some("Caché satelital limpiada.".into())
                                    }
                                    Err(e) => self.status_msg = Some(format!("Error: {e}")),
                                }
                            }
                        });

                        if let Some(msg) = &self.status_msg {
                            ui.add_space(4.0);
                            ui.label(RichText::new(msg).small().color(Color32::LIGHT_GREEN));
                        }

                        ui.add_space(10.0);
                        ui.separator();
                        let fps = if self.frame_ms > 0.01 {
                            (1000.0 / self.frame_ms).min(999.0)
                        } else {
                            999.0
                        };
                        let mode_tag = if self.cache_hit { "fluido" } else { "en vivo" };
                        ui.label(
                            RichText::new(format!(
                                "{fps:.0} cuadros/s ({mode_tag}) · acercamiento {:.1}",
                                self.camera.zoom
                            ))
                            .small()
                            .strong(),
                        );
                        ui.label(
                            RichText::new(format!(
                                "En pantalla: {} predios · {} agrupados",
                                self.drawn_polys,
                                self.drawn_dots
                            ))
                            .small()
                            .weak(),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Datos: {:.1} MB · Tiles: {}/{} ({:.0} MB) · cola: {}",
                                self.dataset.approx_memory_mb(),
                                self.tiles.cached_count(),
                                self.tiles.max_tiles(),
                                self.tiles.approx_ram_mb(),
                                self.tiles.pending_count(),
                            ))
                            .small()
                            .weak(),
                        );
                        if let Some((lat, lon)) = self.cursor_latlon {
                            ui.label(
                                RichText::new(format!("{lat:.6}, {lon:.6}"))
                                    .small()
                                    .weak(),
                            );
                        }
                    });
            });
    }

    fn draw_folder_tree(&mut self, ui: &mut egui::Ui, show_header: bool) {
        if show_header {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Carpetas").strong());
                if ui
                    .small_button("↗ Pop-up")
                    .on_hover_text("Desacoplar Carpetas a ventana flotante redimensionable")
                    .clicked()
                {
                    self.popout_folders = true;
                }
            });
        }
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            if ui.small_button("Todas").clicked() {
                for v in self.folder_enabled.values_mut() {
                    *v = true;
                }
                self.show_unclassified_roles = true;
                changed = true;
            }
            if ui.small_button("Solo mis propiedades").clicked() {
                for v in self.folder_enabled.values_mut() {
                    *v = true;
                }
                self.show_unclassified_roles = false;
                changed = true;
            }
            if ui.small_button("Ninguna").clicked() {
                for v in self.folder_enabled.values_mut() {
                    *v = false;
                }
                self.show_unclassified_roles = false;
                changed = true;
            }
            if ui.small_button("🎨 Colores").clicked() {
                self.show_color_settings = !self.show_color_settings;
            }
            if ui
                .small_button("⚙ Gestionar")
                .on_hover_text("Crear, renombrar, eliminar o reordenar carpetas")
                .clicked()
            {
                self.show_manage_folders = !self.show_manage_folders;
                self.manage_folder_error = None;
            }
        });

        let all_names = self.folder_names_sorted();
        let venta_names: Vec<String> = all_names
            .iter()
            .filter(|n| n.starts_with("En venta"))
            .cloned()
            .collect();
        let other_names: Vec<String> = all_names
            .iter()
            .filter(|n| !n.starts_with("En venta"))
            .cloned()
            .collect();

        for fname in &other_names {
            let (stroke, _) = self.notes.folder_colors_by_name(fname);
            let count = self
                .notes
                .folders
                .iter()
                .find(|f| &f.name == fname)
                .map(|f| f.prop_count)
                .unwrap_or(0);
            let entry = self.folder_enabled.entry(fname.clone()).or_insert(true);
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), Sense::hover());
                ui.painter().rect_filled(r, 2.0, stroke);
                let label = if fname == "Roles" {
                    format!("Roles (marcados: {count})")
                } else {
                    format!("{fname} ({count})")
                };
                if ui.checkbox(entry, label).changed() {
                    changed = true;
                }
            });
        }

        ui.horizontal(|ui| {
            let [sr, sg, sb] = self.unclassified_stroke;
            let s_soft = Color32::from_rgba_unmultiplied(sr, sg, sb, 165);
            let (r, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), Sense::hover());
            ui.painter().rect_filled(r, 2.0, s_soft);
            if ui
                .checkbox(
                    &mut self.show_unclassified_roles,
                    "Roles (SII sin clasificar)",
                )
                .changed()
            {
                changed = true;
            }
        });

        if !venta_names.is_empty() {
            let all_venta_on = venta_names
                .iter()
                .all(|n| *self.folder_enabled.get(n).unwrap_or(&true));
            let mut master = all_venta_on;
            let (v_stroke, _) = default_folder_colors("En venta/Terrenos");
            let venta_total: usize = venta_names
                .iter()
                .map(|vn| {
                    self.notes
                        .folders
                        .iter()
                        .find(|f| &f.name == vn)
                        .map(|f| f.prop_count)
                        .unwrap_or(0)
                })
                .sum();
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), Sense::hover());
                ui.painter().rect_filled(r, 2.0, v_stroke);
                if ui
                    .checkbox(
                        &mut master,
                        RichText::new(format!("En venta ({venta_total})")).strong(),
                    )
                    .changed()
                {
                    for vn in &venta_names {
                        self.folder_enabled.insert(vn.clone(), master);
                    }
                    changed = true;
                }
            });
            ui.indent("venta_indent", |ui| {
                for vn in &venta_names {
                    let count = self
                        .notes
                        .folders
                        .iter()
                        .find(|f| &f.name == vn)
                        .map(|f| f.prop_count)
                        .unwrap_or(0);
                    let short = vn.strip_prefix("En venta/").unwrap_or(vn);
                    let entry = self.folder_enabled.entry(vn.clone()).or_insert(true);
                    if ui.checkbox(entry, format!("{short} ({count})")).changed() {
                        changed = true;
                    }
                }
            });
        }

        if changed {
            self.sync_palette_and_masks();
        }
    }

    fn draw_comunas_panel(&mut self, ui: &mut egui::Ui, show_header: bool) {
        if show_header {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Regiones y Comunas").strong());
                if ui
                    .small_button("↗ Pop-up")
                    .on_hover_text("Desacoplar Regiones y Comunas a ventana flotante")
                    .clicked()
                {
                    self.popout_comunas = true;
                }
            });
        }
        let mut comuna_changed = false;
        ui.horizontal(|ui| {
            if ui.small_button("Todas").clicked() {
                for v in &mut self.comuna_enabled {
                    *v = true;
                }
                comuna_changed = true;
            }
            if ui.small_button("Ninguna").clicked() {
                for v in &mut self.comuna_enabled {
                    *v = false;
                }
                comuna_changed = true;
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.comuna_search)
                    .hint_text("Filtrar comuna…")
                    .desired_width(120.0),
            );
        });
        let q = crate::chile::normalize_name(&self.comuna_search);
        // Agrupar comunas cargadas en subcarpetas por Región (orden Norte -> Sur)
        let mut by_reg: Vec<(usize, Vec<usize>)> = Vec::new();
        for (i, com) in self.dataset.comunas.iter().enumerate() {
            let reg = region_for_comuna(com.code, &com.name);
            if let Some((_, list)) = by_reg.iter_mut().find(|(o, _)| *o == reg.order) {
                list.push(i);
            } else {
                by_reg.push((reg.order, vec![i]));
            }
        }
        by_reg.sort_by_key(|(o, _)| *o);

        for (reg_order, indices) in by_reg {
            let reg = &REGIONS[reg_order];
            let visible_idxs: Vec<usize> = indices
                .iter()
                .copied()
                .filter(|&i| {
                    q.is_empty()
                        || crate::chile::normalize_name(&self.dataset.comunas[i].name).contains(&q)
                        || reg.name.to_ascii_uppercase().contains(&q)
                })
                .collect();
            if visible_idxs.is_empty() {
                continue;
            }
            let active_in_reg = indices.iter().filter(|&&i| self.comuna_enabled[i]).count();
            let mut master = active_in_reg == indices.len();
            ui.horizontal(|ui| {
                if ui.checkbox(&mut master, "").changed() {
                    for &i in &indices {
                        self.comuna_enabled[i] = master;
                    }
                    comuna_changed = true;
                }
                let label = format!(
                    "[{}] {} ({}/{})",
                    reg.roman,
                    reg.name,
                    active_in_reg,
                    indices.len()
                );
                egui::CollapsingHeader::new(RichText::new(label).small().strong())
                    .id_salt(format!("sidebar_reg_{}_{}", reg.roman, show_header))
                    .default_open(indices.len() <= 16 || !q.is_empty())
                    .show(ui, |ui| {
                        for i in visible_idxs {
                            let com = &self.dataset.comunas[i];
                            if ui
                                .checkbox(
                                    &mut self.comuna_enabled[i],
                                    format!("{} ({})", com.name, com.code),
                                )
                                .changed()
                            {
                                comuna_changed = true;
                            }
                        }
                    });
            });
        }
        if comuna_changed {
            self.sync_palette_and_masks();
        }
    }

    fn draw_filters_panel(&mut self, ui: &mut egui::Ui, show_header: bool) {
        let active_any = self.has_any_filter();
        if show_header {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Filtros avanzados").strong());
                if ui
                    .small_button("↗ Pop-up")
                    .on_hover_text("Desacoplar Filtros a ventana flotante redimensionable")
                    .clicked()
                {
                    self.popout_filters = true;
                }
            });
        }
        let in_popout = !show_header;
        let id_sfx = if in_popout { "pop" } else { "side" };
        // Reserva fija para evitar que al escribir el primer dígito aparezcan widgets encima y desplacen el layout.
        ui.horizontal(|ui| {
            let match_txt = if let Some(cnt) = self.filtered_match_count {
                RichText::new(format!("● {} de {} predios", cnt, self.dataset.props.len()))
                    .small()
                    .color(Color32::from_rgb(56, 189, 248))
            } else {
                RichText::new("Sin filtros de atributos activos").small().weak()
            };
            ui.label(match_txt);
            if active_any
                && ui
                    .add(
                        egui::Button::new(
                            RichText::new("✖ Limpiar").small().color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(185, 28, 28)),
                    )
                    .on_hover_text(
                        "Restablecer todos los filtros (Carpetas, Comunas, Avalúo, Tamaño, Destino y Catastro)",
                    )
                    .clicked()
            {
                self.reset_all_filters();
            }
        });

        // 1. Filtro por Avalúo Fiscal (CLP)
        ui.add_space(4.0);
        ui.label(RichText::new("Avalúo fiscal (CLP)").small().strong());
        let mut range_changed = false;
        // En el panel lateral usar ancho fijo (evita feedback de auto-expansión del SidePanel).
        // En pop-up restar margen amplio para que nunca empuje el ancho de la ventana.
        let av_field_w = if in_popout {
            ((ui.available_width() - 128.0) * 0.5).clamp(54.0, 200.0)
        } else {
            84.0
        };
        ui.horizontal(|ui| {
            ui.label("Mín:");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.avaluo_min_str)
                        .id(egui::Id::new(format!("flt_avaluo_min_{id_sfx}")))
                        .hint_text("Ej: 50M")
                        .desired_width(av_field_w),
                )
                .changed()
            {
                range_changed = true;
            }
            ui.label("Máx:");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.avaluo_max_str)
                        .id(egui::Id::new(format!("flt_avaluo_max_{id_sfx}")))
                        .hint_text("Sin máx")
                        .desired_width(av_field_w),
                )
                .changed()
            {
                range_changed = true;
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(self.avaluo_min == 0 && self.avaluo_max == u64::MAX, "Todos")
                .clicked()
            {
                self.avaluo_min_str.clear();
                self.avaluo_max_str.clear();
                range_changed = true;
            }
            for (lbl, min_s) in [
                (">$10M", "10M"),
                (">$50M", "50M"),
                (">$100M", "100M"),
                (">$500M", "500M"),
            ] {
                let target_v = parse_clp_input(min_s).unwrap_or(0);
                let sel = self.avaluo_min == target_v && self.avaluo_max == u64::MAX;
                if ui.selectable_label(sel, lbl).clicked() {
                    self.avaluo_min_str = min_s.into();
                    self.avaluo_max_str.clear();
                    range_changed = true;
                }
            }
        });
        if self.avaluo_min > 0 || self.avaluo_max < u64::MAX {
            let lo = if self.avaluo_min > 0 {
                formatear_clp(self.avaluo_min)
            } else {
                "$0".into()
            };
            let hi = if self.avaluo_max < u64::MAX {
                formatear_clp(self.avaluo_max)
            } else {
                "∞".into()
            };
            ui.label(RichText::new(format!("Rango: {lo} – {hi}")).small().weak());
        }

        // 2. Filtro por Tamaño del Terreno (ha / m²)
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Tamaño del terreno").small().strong());
            let prev_ha = self.area_unit_ha;
            if ui.selectable_label(self.area_unit_ha, "ha").clicked() {
                self.area_unit_ha = true;
            }
            if ui.selectable_label(!self.area_unit_ha, "m²").clicked() {
                self.area_unit_ha = false;
            }
            if prev_ha != self.area_unit_ha {
                // Convertir los límites actuales a la nueva unidad sin perder el filtro
                if self.area_min_m2 > 0.0 {
                    self.area_min_str = format_area_input(self.area_min_m2, self.area_unit_ha);
                }
                if self.area_max_m2.is_finite() {
                    self.area_max_str = format_area_input(self.area_max_m2, self.area_unit_ha);
                }
            }
        });
        let unit_lbl = if self.area_unit_ha { "ha" } else { "m²" };
        let area_field_w = if in_popout {
            ((ui.available_width() - 152.0) * 0.5).clamp(50.0, 190.0)
        } else {
            74.0
        };
        ui.horizontal(|ui| {
            ui.label("Mín:");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.area_min_str)
                        .id(egui::Id::new(format!("flt_area_min_{id_sfx}")))
                        .hint_text(if self.area_unit_ha { "Ej: 1" } else { "Ej: 500" })
                        .desired_width(area_field_w),
                )
                .changed()
            {
                range_changed = true;
            }
            ui.label("Máx:");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.area_max_str)
                        .id(egui::Id::new(format!("flt_area_max_{id_sfx}")))
                        .hint_text("Sin máx")
                        .desired_width(area_field_w),
                )
                .changed()
            {
                range_changed = true;
            }
            ui.label(RichText::new(unit_lbl).small().weak());
        });
        ui.horizontal_wrapped(|ui| {
            let no_area = self.area_min_m2 <= 0.0 && !self.area_max_m2.is_finite();
            if ui.selectable_label(no_area, "Todos").clicked() {
                self.area_min_str.clear();
                self.area_max_str.clear();
                range_changed = true;
            }
            if self.area_unit_ha {
                for (lbl, lo, hi) in [
                    ("<0,5 ha", "", "0.5"),
                    ("0,5–5 ha", "0.5", "5"),
                    ("5–50 ha", "5", "50"),
                    (">50 ha", "50", ""),
                ] {
                    let lo_m = parse_area_input(lo, true).unwrap_or(0.0);
                    let hi_m = parse_area_input(hi, true).unwrap_or(f32::INFINITY);
                    let sel = (self.area_min_m2 - lo_m).abs() < 0.5
                        && ((hi_m.is_infinite() && self.area_max_m2.is_infinite())
                            || (self.area_max_m2 - hi_m).abs() < 0.5);
                    if ui.selectable_label(sel, lbl).clicked() {
                        self.area_min_str = lo.into();
                        self.area_max_str = hi.into();
                        range_changed = true;
                    }
                }
            } else {
                for (lbl, lo, hi) in [
                    ("<500 m²", "", "500"),
                    ("500–2k", "500", "2000"),
                    ("2k–5k", "2000", "5000"),
                    (">5.000 m²", "5000", ""),
                ] {
                    let lo_m = parse_area_input(lo, false).unwrap_or(0.0);
                    let hi_m = parse_area_input(hi, false).unwrap_or(f32::INFINITY);
                    let sel = (self.area_min_m2 - lo_m).abs() < 0.5
                        && ((hi_m.is_infinite() && self.area_max_m2.is_infinite())
                            || (self.area_max_m2 - hi_m).abs() < 0.5);
                    if ui.selectable_label(sel, lbl).clicked() {
                        self.area_min_str = lo.into();
                        self.area_max_str = hi.into();
                        range_changed = true;
                    }
                }
            }
        });
        if range_changed {
            self.sync_parsed_range_filters();
        }

        // 3. Filtro por Destino SII (multi-selección con bitmask 1 ciclo CPU)
        ui.add_space(6.0);
        let enabled_dests: Vec<char> = self
            .dataset
            .destinos
            .iter()
            .zip(self.destino_enabled.iter())
            .filter_map(|(&d, &en)| if en { Some(d) } else { None })
            .collect();
        let dest_header = if enabled_dests.len() == self.dataset.destinos.len() {
            "Destino SII (Todos)".to_owned()
        } else if enabled_dests.is_empty() {
            "Destino SII (Ninguno)".to_owned()
        } else if enabled_dests.len() <= 2 {
            let names: Vec<&str> = enabled_dests.iter().map(|&c| destino_nombre(c)).collect();
            format!("Destino SII ({})", names.join(", "))
        } else {
            format!(
                "Destino SII ({}/{})",
                enabled_dests.len(),
                self.dataset.destinos.len()
            )
        };

        let mut dest_changed = false;
        egui::CollapsingHeader::new(RichText::new(dest_header).small().strong())
            .id_salt(if in_popout {
                "destino_multi_header_popout"
            } else {
                "destino_multi_header"
            })
            .default_open(in_popout)
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.small_button("Todos").clicked() {
                        for v in &mut self.destino_enabled {
                            *v = true;
                        }
                        dest_changed = true;
                    }
                    if ui.small_button("Ninguno").clicked() {
                        for v in &mut self.destino_enabled {
                            *v = false;
                        }
                        dest_changed = true;
                    }
                    for (lbl, code) in [
                        ("Solo Agrícola", 'A'),
                        ("Solo Habitacional", 'H'),
                        ("Solo Eriazo", 'W'),
                    ] {
                        if ui.small_button(lbl).clicked() {
                            for (i, &d) in self.dataset.destinos.iter().enumerate() {
                                self.destino_enabled[i] = d.eq_ignore_ascii_case(&code);
                            }
                            dest_changed = true;
                        }
                    }
                });
                // Sin max_height fijo: la lista de Destinos llega hasta el fondo y se estira con la ventana
                for (i, &d) in self.dataset.destinos.iter().enumerate() {
                    if ui
                        .checkbox(
                            &mut self.destino_enabled[i],
                            format!("{} ({d})", destino_nombre(d)),
                        )
                        .changed()
                    {
                        dest_changed = true;
                    }
                }
            });
        if dest_changed {
            self.sync_palette_and_masks();
        }

        // 4. Filtros Catastrales (Serie, Ubicación, Fiscal, Variación Δ%, Construcciones y Suelos)
        if self.catastro_filter_idx.loaded {
            ui.add_space(4.0);
            ui.separator();
            if draw_catastro_filters_ui(
                ui,
                &mut self.catastro_filter,
                &self.catastro_filter_idx,
                in_popout,
            ) {
                self.sync_palette_and_masks();
            }
        }

        // 5. Filtros Entorno V2 (Radio Urbano/PRC, Remates TGR, Humedales, Frutales CIREN, Uso CONAF)
        if self.entorno.loaded {
            ui.add_space(4.0);
            ui.separator();
            if draw_entorno_filters_ui(ui, &mut self.entorno_filter, &self.entorno, in_popout) {
                self.sync_palette_and_masks();
            }
        }

        // 6. Filtros de Terreno (Pendiente, % plano <15°, Altitud, Orientación) e Hidrografía DGA
        if self.terreno.loaded_terreno || self.terreno.loaded_hidro {
            ui.add_space(4.0);
            ui.separator();
            if draw_terreno_filters_ui(ui, &mut self.terreno_filter, &self.terreno, in_popout) {
                self.sync_palette_and_masks();
            }
        }

        // 7. Filtros de Clase de Suelo CIREN (I–VIII)
        if self.suelos.loaded {
            ui.add_space(4.0);
            ui.separator();
            if draw_soil_filters_ui(ui, &mut self.soil_filter) {
                self.sync_palette_and_masks();
            }
        }

        // 8. Filtros de Clima (Horas Frío y Heladas tardías)
        ui.add_space(4.0);
        ui.separator();
        if draw_climate_filters_ui(ui, &mut self.clima_filter) {
            self.sync_palette_and_masks();
        }
    }

    fn draw_selected_panel(&mut self, ui: &mut egui::Ui, idx: u32, last_map_rect: Rect) {
        let (manzana, predio, avaluo, semestre, agno, com_code, com_name, rol_c, dir_sii, bc_sii, dest_sii) = {
            let p = &self.dataset.props[idx as usize];
            let com = &self.dataset.comunas[p.comuna_idx as usize];
            (
                p.manzana,
                p.predio,
                p.avaluo,
                p.semestre,
                p.agno,
                com.code,
                com.name.clone(),
                self.dataset.rol_completo(p),
                self.dataset.direccion(p).to_owned(),
                self.dataset.bien_comun(p).to_owned(),
                self.dataset.destino_char(p),
            )
        };
        let (bbox_now, area_now) = self.prop_bbox_and_area(idx);
        let (gmap_lon, gmap_lat) = mercator_to_lonlat(
            0.5 * (bbox_now.0 as f64 + bbox_now.2 as f64) + self.dataset.origin_mx,
            0.5 * (bbox_now.1 as f64 + bbox_now.3 as f64) + self.dataset.origin_my,
        );
        let has_custom_geom = self.edits.geoms.contains_key(&rol_c);
        let has_custom_meta = self.edits.meta.contains_key(&rol_c);
        let group_opt = self.edits.group_for_role(&rol_c).cloned();
        let mut live_meta = self.base_meta_for(idx);
        let folder_choices = self.folder_names_sorted();

        let mut do_center = false;
        let mut do_close = false;
        let mut do_toggle_shape = false;
        let mut do_restore_shape = false;
        let mut do_restore_meta = false;
        let mut do_dissolve_group: Option<u32> = None;
        let mut search_owner_in_portal: Option<String> = None;
        let mut search_rut_in_portal: Option<u32> = None;
        let mut do_query_vicana: Option<bool> = None;
        let mut do_apply_company_name: Option<String> = None;
        let mut do_open_nrf: Option<(u32, String)> = None;
        let mut do_apply_nrf_name: Option<(u32, String, String)> = None;
        let mut do_dismiss_nrf = false;
        let mut do_download_avaluo_pdf: Option<VicanaRolInfo> = None;
        // Cargar instantáneamente desde SQLite si ya fue consultado antes (0 ms)
        if !self.vicana_cache.contains_key(&idx) {
            let emp_db = self.paths.empresas_db_path();
            let emp_opt = emp_db.exists().then_some(emp_db.as_path());
            if let Some(cached) = sii_vicana::get_cached_rol(&self.paths.vicana_db_path(), emp_opt, com_code, manzana, predio) {
                self.vicana_cache.insert(idx, cached);
            }
        }
        let vicana_info_opt = self.vicana_cache.get(&idx).cloned();
        let vicana_busy = self.vicana_loading == Some(idx);

        let mut meta_changed_tag: Option<&'static str> = None;
        let mut add_folder_name: Option<String> = None;
        let mut force_immediate_save = false;
        let mut clicked_sibling: Option<u32> = None;
        let mut dbl_clicked_sibling: Option<u32> = None;
        let sib_list: Vec<(u32, SiblingReason)> = self
            .siblings
            .get(idx)
            .iter()
            .map(|e| (e.prop_idx, e.reason))
            .collect();

        let is_editing_this_shape =
            self.mode == ToolMode::EditShape && self.editing_prop_idx == Some(idx);

        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("ROL {manzana}-{predio}"))
                        .size(16.0)
                        .strong(),
                );
                if self.edits_dirty {
                    ui.label(
                        RichText::new("● guardando…")
                            .small()
                            .color(Color32::from_rgb(250, 204, 21)),
                    );
                } else if has_custom_meta || has_custom_geom {
                    ui.label(
                        RichText::new("✓ guardado")
                            .small()
                            .color(Color32::LIGHT_GREEN),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("🔗 Fusionar (G)")
                        .on_hover_text("Sumar este predio con otros para apilar avalúos y fusionar (G)")
                        .clicked()
                    {
                        self.mode = ToolMode::MergeSelect;
                        if !self.multi_selected.contains(&idx) {
                            self.multi_selected.push(idx);
                        }
                    }
                });
            });
            let same_rol_count = self.dataset.indices_by_rol_completo(&rol_c).len();
            if same_rol_count > 1 {
                ui.label(
                    RichText::new(format!(
                        "ROL SII: {rol_c} · {com_name} ({same_rol_count} polígonos)"
                    ))
                    .color(Color32::from_rgb(56, 189, 248)),
                );
            } else {
                ui.label(format!("ROL SII: {rol_c} · {com_name}"));
            }
            ui.label(format!(
                "Superficie: {}{}",
                formatear_area(area_now),
                if has_custom_geom { " (editada)" } else { " (SII)" }
            ));
            if let Some(st) = self.terreno.prop(idx) {
                ui.label(
                    RichText::new(format!(
                        "Terreno: {}–{} m s.n.m. · pend. {:.1}° · {}% <15° · {}",
                        st.alt_min_m,
                        st.alt_max_m,
                        st.pend_deg(),
                        st.pct_menor_15,
                        st.orient_label()
                    ))
                    .small()
                    .color(Color32::from_rgb(134, 239, 172)),
                );
            }
            if let Some(dm) = self.terreno.dist_rio(idx) {
                ui.label(
                    RichText::new(format!("Río DGA más cercano: {dm} m"))
                        .small()
                        .color(Color32::from_rgb(56, 189, 248)),
                );
            }
            if self.catastro_filter_idx.loaded {
                if let Some(cm) = self.catastro_filter_idx.get(idx) {
                    if cm.terreno_sii_m2 > 1.0 && cm.area_diff_x10 != NO_VAR_X10 {
                        let diff_pct = cm.area_diff_x10 as f32 / 10.0;
                        let sign = if diff_pct > 0.05 { "+" } else { "" };
                        ui.label(
                            RichText::new(format!(
                                "Terreno Catastro SII: {} (políg. {sign}{diff_pct:.1}%)",
                                formatear_area(cm.terreno_sii_m2)
                            ))
                            .small(),
                        );
                    }
                }
            }
            ui.label(format!("Dirección SII: {dir_sii}"));
            ui.label(format!("Destino: {}", destino_nombre(dest_sii)));
            ui.label(format!("Avalúo: {}", formatear_clp(avaluo)));
            ui.label(format!("Periodo: {semestre}-{agno} · BC: {bc_sii}"));

            // Resumen Entorno V2 (MINVU, CIREN, CONAF, TGR)
            if self.entorno.loaded {
                if let Some(em) = self.entorno.prop(idx) {
                    ui.add_space(3.0);
                    ui.separator();
                    if let Some(r) = self.entorno.remate(em.remate_idx) {
                        egui::Frame::NONE
                            .fill(Color32::from_rgba_unmultiplied(136, 19, 55, 225))
                            .inner_margin(egui::Margin::symmetric(6, 5))
                            .corner_radius(4.0)
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(format!("● {}", format_remate_short(r)))
                                        .small()
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                                if !r.deudor.is_empty() {
                                    ui.label(
                                        RichText::new(format!("Deudor: {}", r.deudor))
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
                            });
                    }
                    if em.in_urbano() {
                        ui.label(
                            RichText::new("Radio urbano: Dentro del Radio Urbano")
                                .small()
                                .color(Color32::from_rgb(34, 211, 238)),
                        );
                    } else if em.dist_urbano_m >= 0.0 && em.dist_urbano_m.is_finite() {
                        let d_txt = if em.dist_urbano_m >= 1000.0 {
                            format!("{:.2} km", em.dist_urbano_m / 1000.0)
                        } else {
                            format!("{:.0} m", em.dist_urbano_m)
                        };
                        ui.label(
                            RichText::new(format!("Radio urbano: Fuera ({d_txt} al borde)"))
                                .small()
                                .weak(),
                        );
                    }
                    if let Some(z) = self.entorno.prc_zone(em.prc_zone_idx) {
                        let z_lbl = if !z.nom.is_empty() && z.nom != z.zona {
                            format!("PRC: {} · {}", z.zona, z.nom)
                        } else {
                            format!("PRC: {}", z.zona)
                        };
                        let resp = ui.label(RichText::new(z_lbl).small());
                        if !z.uperm.is_empty() {
                            resp.on_hover_text(format!("Usos permitidos: {}", z.uperm));
                        }
                    }
                    if em.in_prc_riesgo() {
                        ui.label(
                            RichText::new("▲ Área de Riesgo PRC")
                                .small()
                                .strong()
                                .color(Color32::from_rgb(251, 146, 60)),
                        );
                    }
                    if em.in_humedal() {
                        ui.label(
                            RichText::new("● En humedal (CONAF / MMA)")
                                .small()
                                .strong()
                                .color(Color32::from_rgb(45, 212, 191)),
                        );
                    } else if em.near_humedal_200() {
                        ui.label(
                            RichText::new(format!(
                                "Humedal cercano: {} m",
                                em.dist_humedal_m
                            ))
                            .small()
                            .color(Color32::from_rgb(94, 234, 212)),
                        );
                    }
                    if let Some(ft) = self.entorno.frut_text(idx) {
                        ui.label(RichText::new(format!("Frutales: {ft}")).small());
                    }
                    if let Some(uso) = self.entorno.conaf_uso_name(em.conaf_uso_idx) {
                        ui.label(RichText::new(format!("Uso CONAF 2021: {uso}")).small().weak());
                    }
                }
            }

            // Paños hermanos (hasta 3 inline + expandir resto)
            if !sib_list.is_empty() {
                ui.add_space(3.0);
                ui.separator();
                ui.label(
                    RichText::new(format!("Paños hermanos ({})", sib_list.len()))
                        .small()
                        .strong(),
                );
                let render_sib_rows = |ui: &mut egui::Ui,
                                       rows: &[(u32, SiblingReason)],
                                       clicked: &mut Option<u32>,
                                       dbl: &mut Option<u32>| {
                    for &(sidx, reason) in rows {
                        let sp = &self.dataset.props[sidx as usize];
                        let srm = self.render_meta[sidx as usize];
                        let lbl = if srm.name_idx != NO_NAME {
                            format!(
                                "• {} · {}-{} · {}",
                                self.resolved_names[srm.name_idx as usize],
                                sp.manzana,
                                sp.predio,
                                reason.label()
                            )
                        } else {
                            format!("• {}-{} · {}", sp.manzana, sp.predio, reason.label())
                        };
                        let r = ui
                            .selectable_label(false, RichText::new(lbl).small())
                            .on_hover_text("Clic: ver ficha · Doble clic: ir al predio");
                        if r.double_clicked() {
                            *dbl = Some(sidx);
                        } else if r.clicked() {
                            *clicked = Some(sidx);
                        }
                    }
                };
                if self.siblings_expanded {
                    egui::ScrollArea::vertical()
                        .id_salt("siblings_scroll")
                        .max_height(150.0)
                        .show(ui, |ui| {
                            render_sib_rows(
                                ui,
                                &sib_list,
                                &mut clicked_sibling,
                                &mut dbl_clicked_sibling,
                            );
                        });
                } else {
                    let end = sib_list.len().min(3);
                    render_sib_rows(
                        ui,
                        &sib_list[..end],
                        &mut clicked_sibling,
                        &mut dbl_clicked_sibling,
                    );
                }
                if sib_list.len() > 3 {
                    let btn_txt = if self.siblings_expanded {
                        "Mostrar menos".to_owned()
                    } else {
                        format!("Ver todos (+{} más)", sib_list.len() - 3)
                    };
                    if ui.small_button(btn_txt).clicked() {
                        self.siblings_expanded = !self.siblings_expanded;
                    }
                }
            }

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let cat_lbl = if self.multi_selected.len() > 1 {
                    format!("Detalle selección ({} roles)", self.multi_selected.len())
                } else if let Some(ref g) = group_opt {
                    format!("Detalle fusión ({} roles)", g.roles.len())
                } else if self.catastro.is_loaded() {
                    format!(
                        "Detalle catastral ({} sem.)",
                        self.catastro.period_count()
                    )
                } else {
                    "Detalle catastral e historial".to_owned()
                };
                let cat_btn = if self.catastro_popup.open {
                    egui::Button::new(RichText::new(cat_lbl).color(Color32::WHITE))
                        .fill(Color32::from_rgb(15, 118, 110))
                } else {
                    egui::Button::new(RichText::new(cat_lbl).color(Color32::WHITE))
                        .fill(Color32::from_rgb(30, 64, 175))
                };
                if ui
                    .add(cat_btn)
                    .on_hover_text(
                        "Abrir pop-up con detalle catastral (o consolidado de fusión/selección) e historial 2018–2026 (tecla D)",
                    )
                    .clicked()
                {
                    self.catastro_popup.open = !self.catastro_popup.open;
                }
            });
            ui.add_space(3.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button("Centrar (C)").clicked() {
                    do_center = true;
                }
                if ui
                    .button("📍 Google Maps ↗")
                    .on_hover_text(format!(
                        "Abrir ubicación ({gmap_lat:.6}, {gmap_lon:.6}) en Google Maps"
                    ))
                    .clicked()
                {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(format!(
                        "https://www.google.com/maps/search/?api=1&query={gmap_lat:.6},{gmap_lon:.6}"
                    )));
                }
                let remate_deudor = if self.entorno.loaded {
                    self.entorno
                        .prop(idx)
                        .and_then(|em| self.entorno.remate(em.remate_idx))
                        .map(|r| r.deudor.trim())
                        .filter(|s| !s.is_empty())
                } else {
                    None
                };
                let owner_candidate = {
                    let n = live_meta.name.trim();
                    if !n.is_empty() {
                        Some(n)
                    } else {
                        remate_deudor
                    }
                };
                if let Some(owner) = owner_candidate {
                    let is_comp = portal_empresas::models::is_likely_company_name(owner);
                    let emp_btn = if is_comp {
                        egui::Button::new(
                            RichText::new("🏢 Buscar empresa en SII").color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(14, 116, 144))
                    } else {
                        egui::Button::new("🏢 Buscar en Empresas SII")
                    };
                    if ui
                        .add(emp_btn)
                        .on_hover_text(format!(
                            "Buscar \"{owner}\" en el directorio y grafo societario SII"
                        ))
                        .clicked()
                    {
                        search_owner_in_portal = Some(owner.to_owned());
                    }
                }
                if vicana_busy {
                    ui.label(RichText::new("⏳ Consultando SII…").small().color(Color32::from_rgb(251, 191, 36)));
                } else if vicana_info_opt.is_none() {
                    if ui
                        .button("🔍 Dueño SII (RUT)")
                        .on_hover_text("Consulta puntual en la API pública del SII para obtener el RUT propietario y habilitar el Certificado de Avalúo en PDF")
                        .clicked()
                    {
                        do_query_vicana = Some(false);
                    }
                }
                let shape_lbl = if is_editing_this_shape {
                    "Listo forma (E)"
                } else {
                    "Editar forma (E)"
                };
                if ui.button(shape_lbl).clicked() {
                    do_toggle_shape = true;
                }
                if has_custom_meta && ui.small_button("Restaurar datos").clicked() {
                    do_restore_meta = true;
                }
                if ui.button("Cerrar").clicked() {
                    do_close = true;
                }
            });

            if let Some(ref vi) = vicana_info_opt {
                ui.add_space(3.0);
                egui::Frame::NONE
                    .fill(Color32::from_rgb(14, 26, 28))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(35, 86, 75)))
                    .corner_radius(5.0)
                    .inner_margin(egui::Margin::symmetric(7, 5))
                    .show(ui, |ui| {
                        let tag = if vi.from_cache { " (caché)" } else { "" };
                        let rut_txt = if vi.rut_dv.is_empty() { "S/I" } else { &vi.rut_dv };
                        if let Some(ref cname) = vi.company_name {
                            ui.label(
                                RichText::new(format!("Dueño SII: {rut_txt} · {cname}{tag}"))
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(52, 211, 153)),
                            );
                        } else {
                            ui.label(
                                RichText::new(format!("Dueño SII: {rut_txt}{tag}"))
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(52, 211, 153)),
                            );
                            ui.label(
                                RichText::new("Sin coincidencia en base de empresas SII (probable persona natural).")
                                    .small()
                                    .weak(),
                            );
                        }
                        ui.horizontal_wrapped(|ui| {
                            if let Some(ref cname) = vi.company_name {
                                if live_meta.name.trim() != cname.trim()
                                    && ui
                                        .small_button("Asignar nombre")
                                        .on_hover_text("Asignar la razón social de esta empresa como nombre de la propiedad")
                                        .clicked()
                                {
                                    do_apply_company_name = Some(cname.clone());
                                }
                            }
                            if let Some(rn) = vi.rut_num {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("🏢 Ver empresa/socios").small().color(Color32::WHITE),
                                        )
                                        .fill(Color32::from_rgb(14, 116, 144)),
                                    )
                                    .on_hover_text("Buscar este RUT en el directorio y red de dueños/socios")
                                    .clicked()
                                {
                                    search_rut_in_portal = Some(rn);
                                }
                                let nrf_url = portal_empresas::models::nombrefirma_url(rn);
                                if ui
                                    .small_button("🔎 NombreRutYFirma ↗")
                                    .on_hover_text(format!("Abre nombrerutyfirma.com ({}) y detecta el nombre apenas lo copies al portapapeles", portal_empresas::models::format_rut_u32(rn, 0)))
                                    .clicked()
                                {
                                    AppPaths::open_url(&nrf_url);
                                    do_open_nrf = Some((rn, vi.rut_dv.clone()));
                                }
                            }
                            if ui
                                .small_button("📄 PDF Avalúo")
                                .on_hover_text("Descargar Certificado de Avalúo Fiscal Simple oficial en PDF")
                                .clicked()
                            {
                                do_download_avaluo_pdf = Some(vi.clone());
                            }
                            if ui
                                .small_button("↻")
                                .on_hover_text("Refrescar consulta en el SII")
                                .clicked()
                            {
                                do_query_vicana = Some(true);
                            }
                        });
                    });
                if let Some(ref cap) = self.pending_nrf_capture {
                    if cap.prop_idx == idx {
                        ui.add_space(4.0);
                        if let Some(ref cand) = cap.candidate_name {
                            egui::Frame::NONE
                                .fill(Color32::from_rgb(20, 42, 34))
                                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(52, 211, 153)))
                                .corner_radius(5.0)
                                .inner_margin(egui::Margin::symmetric(7, 5))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!("📋 Nombre copiado: {cand}"))
                                            .small()
                                            .strong()
                                            .color(Color32::from_rgb(134, 239, 172)),
                                    );
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("✓ Asignar a este rol y RUT").small().color(Color32::WHITE),
                                                )
                                                .fill(Color32::from_rgb(16, 120, 82)),
                                            )
                                            .clicked()
                                        {
                                            do_apply_nrf_name = Some((cap.rut_num, cap.rut_dv.clone(), cand.clone()));
                                        }
                                        if ui.small_button("Descartar").clicked() {
                                            do_dismiss_nrf = true;
                                        }
                                    });
                                });
                        } else {
                            ui.label(
                                RichText::new("📋 Esperando copia desde NombreRutYFirma… (selecciona y copia el nombre o la fila completa).")
                                    .small()
                                    .color(Color32::from_rgb(165, 243, 252)),
                            );
                        }
                    }
                }
            }
            if let Some(ref vm) = self.vicana_msg {
                ui.label(RichText::new(vm).small().color(Color32::from_rgb(251, 191, 36)));
            }
            egui::CollapsingHeader::new(RichText::new("Accesos rápidos (Due diligence)").small())
                .id_salt("due_diligence_links")
                .default_open(false)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.small_button("Copiar ROL").clicked() {
                            ui.ctx().copy_text(rol_c.clone());
                            self.status_msg = Some(format!("ROL {rol_c} copiado."));
                        }
                        if ui.small_button("TGR Contribuciones ↗").clicked() {
                            AppPaths::open_url("https://tgr.gob.cl/tramites-tgr/certificado-de-deuda-de-contribuciones/");
                        }
                        if ui.small_button("SERVIU No Exprop. ↗").clicked() {
                            AppPaths::open_url("https://cne.minvu.cl/Public/IngresarSolicitud.aspx");
                        }
                        if ui.small_button("SII Avalúo Web ↗").clicked() {
                            AppPaths::open_url("https://www2.sii.cl/vicana/Menu/ConsultarAntecedentesSC");
                        }
                        if ui
                            .small_button("⚖ Boletín Concursal ↗")
                            .on_hover_text("Copia el RUT (si está cargado) y abre Boletín Concursal Superir")
                            .clicked()
                        {
                            if let Some(rd) = self.prop_to_rut.get(&idx) {
                                ui.ctx().copy_text(rd.clone());
                                self.status_msg = Some(format!("RUT {rd} copiado — pégalo en Boletín Concursal."));
                            }
                            AppPaths::open_url("https://www.boletinconcursal.cl/");
                        }
                        if ui
                            .small_button("🔨 Remates TGR ↗")
                            .clicked()
                        {
                            AppPaths::open_url("https://remates.tgr.cl/remates/inicio");
                        }
                        if ui
                            .small_button("🏛 Mercado Público ↗")
                            .on_hover_text("Copia el RUT (si está cargado) y abre ChileCompra / Mercado Público")
                            .clicked()
                        {
                            if let Some(rd) = self.prop_to_rut.get(&idx) {
                                ui.ctx().copy_text(rd.clone());
                                self.status_msg = Some(format!("RUT {rd} copiado — búscalo en Mercado Público."));
                            }
                            AppPaths::open_url("https://www.mercadopublico.cl/");
                        }
                    });
                });
            // Resumen compacto de Suelo CIREN, Clima (HF/Heladas), Alertas unificadas y ChileCompra
            {
                let sc = self.suelos.get(idx);
                if sc.class > 0 {
                    ui.label(
                        RichText::new(format!("Suelo CIREN: {}", format_soil_label(sc)))
                            .small()
                            .strong()
                            .color(soil_color(sc.class, 240)),
                    );
                }
                let elev_opt = self.terreno.prop(idx).map(|s| s.alt_med_m as f32);
                let ce = self.clima.estimate(gmap_lat, gmap_lon, elev_opt, &com_name);
                let src_tag = if ce.is_regional_fallback {
                    "ref. regional"
                } else {
                    "estación cercana"
                };
                ui.label(
                    RichText::new(format!(
                        "Clima ({src_tag}): ~{:.0} HF · {:.0} heladas/año ({:.1} tardías) · Tmin {:.1} °C",
                        ce.hf_base7, ce.frost_days_yr, ce.late_frost_days, ce.tmin_abs_c
                    ))
                    .small()
                    .color(Color32::from_rgb(125, 211, 252)),
                );
                if let Some(frut) = self.entorno.frut_text(idx) {
                    if let Some(hint) = clima::fruit_chill_hint(ce.hf_base7, frut) {
                        ui.label(RichText::new(format!("Aptitud clima: {hint}")).small().weak());
                    }
                }
            }

            if is_editing_this_shape {
                ui.separator();
                let live_area = compute_area_m2_from_merc(&self.editing_ring, self.dataset.origin_my);
                ui.label(
                    RichText::new(format!(
                        "Forma editable ({} vértices · {}) — auto-guardado",
                        self.editing_ring.len(),
                        formatear_area(live_area)
                    ))
                    .small()
                    .strong()
                    .color(Color32::from_rgb(56, 189, 248)),
                );
                ui.label(
                    RichText::new("Arrastra vértices · '+' agrega · clic derecho borra")
                        .small()
                        .weak(),
                );
                if has_custom_geom && ui.small_button("Restaurar forma SII").clicked() {
                    do_restore_shape = true;
                }
            }

            ui.separator();
            ui.label(RichText::new("Nombre / Dueño").small().strong());
            let field_w = (ui.available_width() - 6.0).max(120.0);
            if ui
                .add(
                    egui::TextEdit::singleline(&mut live_meta.name)
                        .hint_text("Sin nombre asignado…")
                        .desired_width(field_w),
                )
                .changed()
            {
                meta_changed_tag = Some("name");
            }

            ui.label(RichText::new("Carpeta").small().strong());
            let prev_folder = live_meta.folder.clone();
            let combo_w = (ui.available_width() - 6.0).max(120.0);
            egui::ComboBox::from_id_salt("live_folder_combo")
                .selected_text(folder_display(&live_meta.folder))
                .width(combo_w)
                .show_ui(ui, |ui| {
                    for fc in &folder_choices {
                        ui.selectable_value(
                            &mut live_meta.folder,
                            fc.clone(),
                            folder_display(fc),
                        );
                    }
                });
            if live_meta.folder != prev_folder {
                meta_changed_tag = Some("folder");
                force_immediate_save = true;
            }
            let row_h = ui.spacing().interact_size.y.max(24.0);
            let row_w = (ui.available_width() - 6.0).max(160.0);
            ui.allocate_ui_with_layout(
                egui::vec2(row_w, row_h),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    let add_clicked = ui.small_button("+ Crear").clicked();
                    let nf_w = (ui.available_width() - 4.0).max(80.0);
                    let nf_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.new_folder_input)
                            .hint_text("Nueva carpeta…")
                            .desired_width(nf_w),
                    );
                    let enter_nf =
                        nf_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if (add_clicked || enter_nf) && !self.new_folder_input.trim().is_empty() {
                        let nf = self.new_folder_input.trim().to_owned();
                        add_folder_name = Some(nf.clone());
                        live_meta.folder = nf;
                        self.new_folder_input.clear();
                        meta_changed_tag = Some("folder_new");
                        force_immediate_save = true;
                    }
                },
            );

            ui.label(RichText::new("Comentarios / Valores").small().strong());
            let desc_w = (ui.available_width() - 6.0).max(120.0);
            if ui
                .add(
                    egui::TextEdit::multiline(&mut live_meta.desc)
                        .hint_text("Notas, precios, contacto…")
                        .desired_rows(4)
                        .desired_width(desc_w),
                )
                .changed()
            {
                meta_changed_tag = Some("desc");
            }

            ui.label(RichText::new("Links").small().strong());
            let mut remove_link: Option<usize> = None;
            let link_row_w = (ui.available_width() - 6.0).max(160.0);
            for (li, url) in live_meta.links.iter_mut().enumerate() {
                ui.allocate_ui_with_layout(
                    egui::vec2(link_row_w, row_h),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        if ui.small_button("✖").clicked() {
                            remove_link = Some(li);
                        }
                        if !url.trim().is_empty() {
                            ui.hyperlink_to("↗", url.trim());
                        }
                        let link_w = (ui.available_width() - 4.0).max(80.0);
                        if ui
                            .add(egui::TextEdit::singleline(url).desired_width(link_w))
                            .changed()
                        {
                            meta_changed_tag = Some("link_edit");
                        }
                    },
                );
            }
            if let Some(li) = remove_link {
                live_meta.links.remove(li);
                meta_changed_tag = Some("link_del");
                force_immediate_save = true;
            }
            ui.allocate_ui_with_layout(
                egui::vec2(link_row_w, row_h),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    let add_link_clicked = ui.small_button("+ Link").clicked();
                    let nl_w = (ui.available_width() - 4.0).max(80.0);
                    let nl_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.new_link_input)
                            .hint_text("https://…")
                            .desired_width(nl_w),
                    );
                    let enter_nl =
                        nl_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if (add_link_clicked || enter_nl) && !self.new_link_input.trim().is_empty() {
                        live_meta.links.push(self.new_link_input.trim().to_owned());
                        self.new_link_input.clear();
                        meta_changed_tag = Some("link_add");
                        force_immediate_save = true;
                    }
                },
            );

            if let Some(g) = &group_opt {
                ui.separator();
                let mut g_idxs: Vec<u32> = Vec::new();
                for r in &g.roles {
                    g_idxs.extend(self.dataset.indices_by_rol_completo(r));
                }
                if !g_idxs.is_empty() {
                    self.draw_stacked_summary_widget(ui, &g_idxs, &format!("🔗 Fusión: {}", g.name));
                } else {
                    ui.label(
                        RichText::new(format!("🔗 Fusión: {} ({} roles)", g.name, g.roles.len()))
                            .small()
                            .strong(),
                    );
                }
                ui.label(RichText::new(g.roles.join(", ")).small().weak());
                if ui.small_button("Separar roles fusionados").clicked() {
                    do_dissolve_group = Some(g.id);
                }
            }

            if let Some(note_idxs) = self.notes.entries_for(idx) {
                if note_idxs.len() > 1
                    || self
                        .notes
                        .entries
                        .get(note_idxs[0])
                        .map_or(false, |e| e.group_roles_count > 1)
                {
                    ui.separator();
                    egui::CollapsingHeader::new(format!(
                        "Origen Propiedades.kml ({})",
                        note_idxs.len()
                    ))
                    .default_open(false)
                    .show(ui, |ui| {
                        for &ei in note_idxs {
                            let e = &self.notes.entries[ei];
                            ui.label(
                                RichText::new(format!("• {} ({})", e.name, e.method))
                                    .small()
                                    .strong(),
                            );
                            if e.group_roles_count > 1 {
                                ui.label(
                                    RichText::new(format!(
                                        "Agrupaba {} roles: {}",
                                        e.group_roles_count, e.grouped_roles
                                    ))
                                    .small()
                                    .weak(),
                                );
                            }
                        }
                    });
                }
            }
        });

        if let Some(tag) = meta_changed_tag {
            let group_key = format!("{rol_c}:{tag}");
            if force_immediate_save {
                self.push_undo();
            } else {
                self.push_undo_grouped(&group_key);
            }
            if let Some(nf) = add_folder_name {
                self.ensure_active_folder(&nf);
            }
            let visual_changed = matches!(tag, "name" | "folder" | "folder_new");
            let folder_now = live_meta.folder.clone();
            let name_now = live_meta.name.clone();

            // Si el rol pertenece a una fusión, editar actualiza el grupo completo y TODOS sus roles/polígonos
            if let Some(grp) = self.edits.group_for_role_mut(&rol_c) {
                grp.name = live_meta.name.clone();
                grp.folder = live_meta.folder.clone();
                grp.desc = live_meta.desc.clone();
                grp.links = live_meta.links.clone();
                let group_roles = grp.roles.clone();
                for r in &group_roles {
                    self.edits.meta.remove(r);
                }
                self.update_roles_render_meta(&group_roles, &folder_now, &name_now, visual_changed);
            } else {
                self.edits.meta.insert(rol_c.clone(), live_meta);
                self.update_roles_render_meta(
                    std::slice::from_ref(&rol_c),
                    &folder_now,
                    &name_now,
                    visual_changed,
                );
            }
            self.mark_dirty();
            if force_immediate_save {
                self.save_edits();
            }
        }

        if let Some(sidx) = dbl_clicked_sibling {
            self.select_property_no_zoom(sidx);
            self.focus_property(sidx, last_map_rect);
            return;
        }
        if let Some(sidx) = clicked_sibling {
            self.select_property_no_zoom(sidx);
            return;
        }
        if do_center {
            self.focus_property(idx, last_map_rect);
        }
        if do_toggle_shape {
            if is_editing_this_shape {
                self.stop_edit_shape();
            } else {
                self.start_edit_shape(idx);
            }
        }
        if do_restore_shape {
            self.push_undo();
            self.edits.geoms.remove(&rol_c);
            self.stop_edit_shape();
            self.rebuild_render_index();
            self.save_edits();
        }
        if do_restore_meta {
            self.push_undo();
            self.edits.meta.remove(&rol_c);
            self.rebuild_render_index();
            self.save_edits();
        }
        if let Some(gid) = do_dissolve_group {
            self.push_undo();
            self.edits.dissolve_group(gid);
            self.rebuild_render_index();
            self.save_edits();
        }
        if let Some(owner) = search_owner_in_portal {
            self.portal_empresas.open_and_search_owner(&owner);
        }
        if let Some(rn) = search_rut_in_portal {
            self.portal_empresas.open_and_search_rut(rn);
        }
        if let Some(cname) = do_apply_company_name {
            let rd = vicana_info_opt.as_ref().map(|v| v.rut_dv.as_str());
            self.apply_company_name_to_role(idx, &cname, rd, true);
        }
        if let Some((rn, rdv)) = do_open_nrf {
            self.pending_nrf_capture = Some(PendingNrfCapture {
                prop_idx: idx,
                rut_num: rn,
                rut_dv: rdv,
                last_seq: self.clipboard.sequence_number(),
                opened_at: Instant::now(),
                candidate_name: None,
            });
            self.vicana_msg = None;
        }
        if let Some((rn, rdv, pname)) = do_apply_nrf_name {
            let _ = sii_vicana::upsert_custom_entity(
                &self.paths.vicana_db_path(),
                rn,
                &rdv,
                &pname,
                "",
                false,
                true,
            );
            self.rut_owner_names.insert(rn, pname.clone());
            self.apply_company_name_to_role(idx, &pname, Some(&rdv), false);
            self.pending_nrf_capture = None;
            self.vicana_msg = Some(format!("✓ Nombre guardado para el rol y RUT: {pname}"));
        }
        if do_dismiss_nrf {
            self.pending_nrf_capture = None;
        }
        if let Some(force_ref) = do_query_vicana {
            let db_p = self.paths.vicana_db_path();
            let emp_db = self.paths.empresas_db_path();
            let cn = com_name.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            self.vicana_rx = Some(rx);
            self.vicana_loading = Some(idx);
            self.vicana_msg = None;
            std::thread::spawn(move || {
                let emp_opt = emp_db.exists().then_some(emp_db.as_path());
                let res = sii_vicana::lookup_rol(&db_p, emp_opt, com_code, &cn, manzana, predio, force_ref);
                let _ = tx.send((idx, res));
            });
        }
        if let Some(vi) = do_download_avaluo_pdf {
            let out_dir = self.paths.avaluos_dir();
            let (tx, rx) = std::sync::mpsc::channel();
            self.vicana_pdf_rx = Some(rx);
            self.vicana_msg = Some("Descargando PDF oficial de avalúo…".into());
            std::thread::spawn(move || {
                let res = sii_vicana::download_avaluo_pdf(&vi, &out_dir);
                let _ = tx.send(res);
            });
        }
        if do_close {
            if self.edits_dirty {
                self.save_edits();
            }
            self.selected = None;
            if is_editing_this_shape {
                self.stop_edit_shape();
            }
        }
    }

    fn draw_bulk_editor(&mut self, ui: &mut egui::Ui) {
        let folder_choices = self.folder_names_sorted();
        let mut do_apply = false;
        let mut do_cancel = false;

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(
                RichText::new(format!(
                    "Editar {} roles en lote",
                    self.multi_selected.len()
                ))
                .strong()
                .color(Color32::from_rgb(56, 189, 248)),
            );
            ui.label(
                RichText::new("Marca los campos que quieras aplicar a todos los roles seleccionados.")
                    .small()
                    .weak(),
            );
            ui.add_space(4.0);

            ui.checkbox(&mut self.bulk_draft.apply_name, "Nombre / Dueño");
            let bw = (ui.available_width() - 6.0).max(120.0);
            ui.add_enabled(
                self.bulk_draft.apply_name,
                egui::TextEdit::singleline(&mut self.bulk_draft.name)
                    .hint_text("Mismo nombre para todos...")
                    .desired_width(bw),
            );

            ui.checkbox(&mut self.bulk_draft.apply_folder, "Carpeta");
            ui.add_enabled_ui(self.bulk_draft.apply_folder, |ui| {
                let bcw = (ui.available_width() - 6.0).max(120.0);
                egui::ComboBox::from_id_salt("bulk_folder_combo")
                    .selected_text(folder_display(&self.bulk_draft.folder))
                    .width(bcw)
                    .show_ui(ui, |ui| {
                        for fc in &folder_choices {
                            ui.selectable_value(
                                &mut self.bulk_draft.folder,
                                fc.clone(),
                                folder_display(fc),
                            );
                        }
                    });
                ui.add(
                    egui::TextEdit::singleline(&mut self.bulk_draft.new_folder)
                        .hint_text("O crear nueva carpeta...")
                        .desired_width(bcw),
                );
            });

            ui.checkbox(&mut self.bulk_draft.apply_desc, "Comentarios / Valores");
            if self.bulk_draft.apply_desc {
                let bdw = (ui.available_width() - 6.0).max(120.0);
                ui.add(
                    egui::TextEdit::multiline(&mut self.bulk_draft.desc)
                        .desired_rows(2)
                        .desired_width(bdw),
                );
            }

            ui.checkbox(&mut self.bulk_draft.apply_links, "Links (uno por línea)");
            if self.bulk_draft.apply_links {
                let blw = (ui.available_width() - 6.0).max(120.0);
                ui.add(
                    egui::TextEdit::multiline(&mut self.bulk_draft.links_text)
                        .desired_rows(2)
                        .desired_width(blw),
                );
            }

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Aplicar a todos").clicked() {
                    do_apply = true;
                }
                if ui.button("Cancelar").clicked() {
                    do_cancel = true;
                }
            });
        });

        if do_apply {
            self.push_undo();
            let target_folder = if !self.bulk_draft.new_folder.trim().is_empty() {
                self.bulk_draft.new_folder.trim().to_owned()
            } else if self.bulk_draft.folder.is_empty() {
                "Roles".into()
            } else {
                self.bulk_draft.folder.clone()
            };
            if self.bulk_draft.apply_folder {
                self.ensure_active_folder(&target_folder);
            }
            let links_vec: Vec<String> = self
                .bulk_draft
                .links_text
                .lines()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned())
                .collect();

            let selected_ids = self.multi_selected.clone();
            let apply_name = self.bulk_draft.apply_name;
            let new_name = self.bulk_draft.name.trim().to_owned();
            let apply_folder = self.bulk_draft.apply_folder;
            let apply_desc = self.bulk_draft.apply_desc;
            let new_desc = self.bulk_draft.desc.trim().to_owned();
            let apply_links = self.bulk_draft.apply_links;

            for idx in selected_ids {
                let mut m = self.base_meta_for(idx);
                if apply_name {
                    m.name = new_name.clone();
                }
                if apply_folder {
                    m.folder = target_folder.clone();
                }
                if apply_desc {
                    m.desc = new_desc.clone();
                }
                if apply_links {
                    m.links = links_vec.clone();
                }
                let rol_c = self.dataset.rol_completo(&self.dataset.props[idx as usize]);
                if let Some(grp) = self.edits.group_for_role_mut(&rol_c) {
                    if apply_name {
                        grp.name = m.name.clone();
                    }
                    if apply_folder {
                        grp.folder = m.folder.clone();
                    }
                    if apply_desc {
                        grp.desc = m.desc.clone();
                    }
                    if apply_links {
                        grp.links = m.links.clone();
                    }
                } else {
                    self.edits.meta.insert(rol_c, m);
                }
            }
            self.rebuild_render_index();
            self.save_edits();
            self.bulk_draft.open = false;
            self.status_msg = Some(format!(
                "Actualizados {} roles en lote.",
                self.multi_selected.len()
            ));
        } else if do_cancel {
            self.bulk_draft.open = false;
        }
    }

    fn draw_merge_editor(&mut self, ui: &mut egui::Ui) {
        let folder_choices = self.folder_names_sorted();
        let mut do_confirm = false;
        let mut do_cancel = false;

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(
                RichText::new(format!(
                    "Fusionar {} roles seleccionados",
                    self.multi_selected.len()
                ))
                .strong()
                .color(Color32::from_rgb(56, 189, 248)),
            );
            let mw = (ui.available_width() - 6.0).max(120.0);
            ui.label("Nombre / Dueño:");
            ui.add(egui::TextEdit::singleline(&mut self.merge_draft.name).desired_width(mw));
            ui.label("Carpeta:");
            egui::ComboBox::from_id_salt("merge_folder_combo")
                .selected_text(folder_display(&self.merge_draft.folder))
                .width(mw)
                .show_ui(ui, |ui| {
                    for fc in &folder_choices {
                        ui.selectable_value(
                            &mut self.merge_draft.folder,
                            fc.clone(),
                            folder_display(fc),
                        );
                    }
                });
            ui.add(
                egui::TextEdit::singleline(&mut self.merge_draft.new_folder)
                    .hint_text("O crear nueva carpeta...")
                    .desired_width(mw),
            );
            ui.label("Comentarios / Valores:");
            ui.add(
                egui::TextEdit::multiline(&mut self.merge_draft.desc)
                    .desired_rows(2)
                    .desired_width(mw),
            );
            ui.label("Links (uno por línea):");
            ui.add(
                egui::TextEdit::multiline(&mut self.merge_draft.links_text)
                    .desired_rows(2)
                    .desired_width(mw),
            );
            ui.horizontal(|ui| {
                if ui.button("Guardar fusión").clicked() {
                    do_confirm = true;
                }
                if ui.button("Cancelar").clicked() {
                    do_cancel = true;
                }
            });
        });

        if do_confirm {
            self.push_undo();
            let folder = if !self.merge_draft.new_folder.trim().is_empty() {
                self.merge_draft.new_folder.trim().to_owned()
            } else if self.merge_draft.folder.is_empty() {
                "Roles".into()
            } else {
                self.merge_draft.folder.clone()
            };
            self.ensure_active_folder(&folder);
            let links: Vec<String> = self
                .merge_draft
                .links_text
                .lines()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned())
                .collect();
            let mut roles: Vec<String> = Vec::with_capacity(self.multi_selected.len());
            for &i in &self.multi_selected {
                let r = self.dataset.rol_completo(&self.dataset.props[i as usize]);
                if !roles.contains(&r) {
                    roles.push(r);
                }
            }
            let name = if self.merge_draft.name.trim().is_empty() {
                format!("Fusión ({} roles)", roles.len())
            } else {
                self.merge_draft.name.trim().to_owned()
            };
            self.edits
                .create_group(name, folder, self.merge_draft.desc.trim().to_owned(), links, roles);
            self.rebuild_render_index();
            self.save_edits();
            self.merge_draft = MergeDraft {
                folder: "Conocidos".into(),
                ..Default::default()
            };
            self.multi_selected.clear();
            self.mode = ToolMode::Browse;
        } else if do_cancel {
            self.merge_draft.open = false;
        }
    }

    fn draw_map_tiles(&mut self, painter: &Painter, rect: Rect) {
        let z = (self.camera.zoom.round() as i32)
            .clamp(2, self.base_map.max_zoom() as i32) as u8;
        let max_tile = (1i64 << z) - 1;

        // Acotar estrictamente el rango de tiles a Chile (cero descargas fuera del país)
        let (ch_min_x, ch_min_y, ch_max_x, ch_max_y) = chile_mercator_bounds();
        let (ch_tx0, ch_ty0) = world_abs_to_tile_xy(z, ch_min_x, ch_max_y);
        let (ch_tx1, ch_ty1) = world_abs_to_tile_xy(z, ch_max_x, ch_min_y);
        let x_lo = ch_tx0.clamp(0, max_tile);
        let x_hi = ch_tx1.clamp(0, max_tile);
        let y_lo = ch_ty0.clamp(0, max_tile);
        let y_hi = ch_ty1.clamp(0, max_tile);

        let (v_min_x, v_min_y, v_max_x, v_max_y) = self.camera.visible_bounds(rect);
        let (tx0, ty0) = world_abs_to_tile_xy(
            z,
            v_min_x + self.dataset.origin_mx,
            v_max_y + self.dataset.origin_my,
        );
        let (tx1, ty1) = world_abs_to_tile_xy(
            z,
            v_max_x + self.dataset.origin_mx,
            v_min_y + self.dataset.origin_my,
        );

        let x_start_i = tx0.max(x_lo);
        let x_end_i = tx1.min(x_hi);
        let y_start_i = ty0.max(y_lo);
        let y_end_i = ty1.min(y_hi);
        if x_start_i > x_end_i || y_start_i > y_end_i {
            return;
        }
        let x_start = x_start_i as u32;
        let x_end = x_end_i as u32;
        let y_start = y_start_i as u32;
        let y_end = y_end_i as u32;

        let cx = 0.5 * (x_start as f32 + x_end as f32);
        let cy = 0.5 * (y_start as f32 + y_end as f32);
        let mut tiles_list: Vec<(u32, u32, f32)> =
            Vec::with_capacity(((x_end - x_start + 1) * (y_end - y_start + 1)) as usize);
        for ty in y_start..=y_end {
            for tx in x_start..=x_end {
                let d2 = (tx as f32 - cx).powi(2) + (ty as f32 - cy).powi(2);
                tiles_list.push((tx, ty, d2));
            }
        }
        tiles_list.sort_unstable_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));

        for (tx, ty, _) in tiles_list {
            let key = TileKey {
                map: self.base_map,
                z,
                x: tx,
                y: ty,
            };
            let (mx0, my0, mx1, my1) =
                tile_bounds_rel(z, tx, ty, self.dataset.origin_mx, self.dataset.origin_my);
            let p_tl = self.camera.world_to_screen(mx0, my1, rect);
            let p_br = self.camera.world_to_screen(mx1, my0, rect);
            let tile_rect = Rect::from_min_max(p_tl, p_br).expand(0.5);

            if let Some(tex_id) = self.tiles.get_or_request(key) {
                painter.image(
                    tex_id,
                    tile_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else {
                if let Some((pk, p_tex_id)) = self.tiles.find_parent(key) {
                    let dz = (z - pk.z) as u32;
                    let scale = (1u32 << dz) as f32;
                    let sub_x = (tx % (1u32 << dz)) as f32;
                    let sub_y = (ty % (1u32 << dz)) as f32;
                    let uv = Rect::from_min_max(
                        Pos2::new(sub_x / scale, sub_y / scale),
                        Pos2::new((sub_x + 1.0) / scale, (sub_y + 1.0) / scale),
                    );
                    painter.image(p_tex_id, tile_rect, uv, Color32::WHITE);
                }
                if self.tiles.is_unavailable(key) && z > 1 {
                    let mut pz = z - 1;
                    let mut px = tx / 2;
                    let mut py = ty / 2;
                    loop {
                        let pkey = TileKey {
                            map: self.base_map,
                            z: pz,
                            x: px,
                            y: py,
                        };
                        if !self.tiles.is_unavailable(pkey) {
                            self.tiles.request_only(pkey);
                            break;
                        }
                        if pz <= 1 {
                            break;
                        }
                        pz -= 1;
                        px /= 2;
                        py /= 2;
                    }
                }
            }
        }
    }

    /// Reconstruye la capa base retenida con margen de overscan (22% por lado)
    /// usando Hilbert BVH 3-tier scale-aware + tablas planas O(1) + buffers scratch + galleys pre-shaping.
    fn rebuild_scene_cache(&mut self, painter: &Painter, rect: Rect, style_gen: u64) {
        let overscan_x = (rect.width() * 0.22).clamp(96.0, 320.0);
        let overscan_y = (rect.height() * 0.22).clamp(96.0, 260.0);
        let expanded_rect = Rect::from_min_max(
            Pos2::new(rect.min.x - overscan_x, rect.min.y - overscan_y),
            Pos2::new(rect.max.x + overscan_x, rect.max.y + overscan_y),
        );
        let clip_rect = expanded_rect.expand(4.0);
        let (v_min_x, v_min_y, v_max_x, v_max_y) = self.camera.visible_bounds(expanded_rect);

        let ppm = self.camera.px_per_meter() as f32;
        let cam_x = self.camera.mx as f32;
        let cam_y = self.camera.my as f32;
        let scr_cx = rect.center().x;
        let scr_cy = rect.center().y;
        let qfilter = self.current_query_filter();

        // 1. Consulta Scale-Aware Hilbert BVH 3-tier (poda comunas, destino, área, avalúo, clasificados y subárboles sub-píxel en O(1)!)
        self.dataset.bvh.query_render(
            v_min_x as f32,
            v_min_y as f32,
            v_max_x as f32,
            v_max_y as f32,
            ppm,
            qfilter,
            4.5,
            &mut self.scratch.bvh_stack,
            &mut self.scratch.query_out,
        );

        // Incluir geometrías editadas si se desplazaron dentro del rect visible
        if !self.custom_geom_list.is_empty() {
            for &pid in &self.custom_geom_list {
                if let Some(rol_c) = self.custom_geom_by_idx.get(&pid) {
                    if let Some(ge) = self.edits.geoms.get(rol_c) {
                        if ge.bbox.2 >= v_min_x as f32
                            && ge.bbox.0 <= v_max_x as f32
                            && ge.bbox.3 >= v_min_y as f32
                            && ge.bbox.1 <= v_max_y as f32
                            && !self.scratch.query_out.prop_ids.contains(&pid)
                        {
                            self.scratch.query_out.prop_ids.push(pid);
                        }
                    }
                }
            }
        }

        // 2. Particionar en 2 Vec reutilizables (no clasificados vs clasificados) — CERO sort de Strings!
        self.scratch.unclassified_ids.clear();
        self.scratch.classified_ids.clear();
        let bypassed = self.filters_bypassed;
        let check_area = !bypassed && (qfilter.min_area > 0.0 || qfilter.max_area.is_finite());
        let check_avaluo = !bypassed && (qfilter.min_avaluo > 0 || qfilter.max_avaluo < u64::MAX);
        let check_catastro = !bypassed && self.catastro_filter_active();
        let check_entorno = !bypassed && self.entorno_filter_active();
        let check_terreno = !bypassed && self.terreno_filter_active();
        let check_hidro = !bypassed && self.hidro_filter_active();
        let check_rut = !bypassed && self.filter_by_rut.is_some();
        for &idx in &self.scratch.query_out.prop_ids {
            let p = &self.dataset.props[idx as usize];
            if !bypassed
                && !self
                    .comuna_enabled
                    .get(p.comuna_idx as usize)
                    .copied()
                    .unwrap_or(true)
            {
                continue;
            }
            if !bypassed
                && qfilter.destino_mask != u32::MAX
                && (destino_bit_u16(p.destino) & qfilter.destino_mask) == 0
            {
                continue;
            }
            if check_avaluo && (p.avaluo < qfilter.min_avaluo || p.avaluo > qfilter.max_avaluo) {
                continue;
            }
            let rm = self.render_meta[idx as usize];
            if check_area {
                let area = if (rm.flags & FLAG_CUSTOM_GEOM) != 0 {
                    self.custom_geom_by_idx
                        .get(&idx)
                        .and_then(|r| self.edits.geoms.get(r))
                        .map_or(p.area_m2, |ge| ge.area_m2)
                } else {
                    p.area_m2
                };
                if area < qfilter.min_area || area > qfilter.max_area {
                    continue;
                }
            }
            if check_catastro {
                if let Some(cm) = self.catastro_filter_idx.get(idx) {
                    if !self.catastro_filter.matches(cm) {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            if check_entorno {
                if let Some(em) = self.entorno.prop(idx) {
                    if !self.entorno_filter.matches(em) {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            if check_terreno {
                if let Some(st) = self.terreno.prop(idx) {
                    if !self.terreno_filter.matches_terreno(st) {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            if check_hidro {
                if let Some(dm) = self.terreno.dist_rio(idx) {
                    if !self.terreno_filter.matches_hidro(dm) {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            if check_rut && !self.filter_by_rut_set.contains(&idx) {
                continue;
            }
            if rm.folder_id == UNCLASSIFIED_FOLDER_ID {
                if bypassed || self.show_unclassified_roles {
                    self.scratch.unclassified_ids.push(idx);
                }
            } else if bypassed
                || self
                    .folder_palette
                    .get(rm.folder_id as usize)
                    .map_or(true, |s| s.enabled)
            {
                self.scratch.classified_ids.push(idx);
            }
        }

        let visible_count =
            self.scratch.unclassified_ids.len() + self.scratch.classified_ids.len();

        let mut fill_batch = MeshBatch::with_capacity(16384, 32768);
        let mut base_outline_batch = MeshBatch::with_capacity(32768, 49152);
        let mut top_outline_batch = MeshBatch::with_capacity(8192, 12288);
        let mut dot_batch = MeshBatch::with_capacity(4096, 6144);

        self.scratch.dot_grid.reset(expanded_rect, 3.0);
        self.scratch.label_placer.clear();
        self.scene_cache.labels.clear();
        self.scene_cache.meshes.clear();

        if self.tri_cache.len() > MAX_TRI_CACHE {
            self.tri_cache.clear();
        }

        let (uncls_stroke, uncls_fill) = self.unclassified_colors();
        let allow_fill = self.show_fill && self.fill_opacity > 0.01;
        let allow_uncls_fill = allow_fill;
        let uncls_micro_col = if self.show_outline {
            Some(uncls_stroke)
        } else if allow_uncls_fill && uncls_fill.a() > 0 {
            Some(uncls_fill)
        } else {
            None
        };
        let base_half_w = (self.outline_width * 0.48).max(0.45);
        let cls_half_w = (self.outline_width * 0.95).max(0.85);
        let editing_idx = self.editing_prop_idx;
        let label_font = FontId::proportional(11.0);

        let mut drawn_polys = 0usize;
        let mut drawn_dots = 0usize;
        // Diferir etiquetas no clasificadas para que nombres/fusiones SIEMPRE ganen prioridad en pantalla
        let mut deferred_uncls_labels: Vec<(Pos2, u32, u32)> = Vec::new();

        // 3. Dibujar puntos proxy de subárboles enteros colapsados por el BVH (O(1) por clúster de 16..4096 predios!)
        if (bypassed || self.show_unclassified_roles) && uncls_micro_col.is_some() {
            let mcol = uncls_micro_col.unwrap();
            for &[wx, wy] in &self.scratch.query_out.cluster_dots {
                let pos = Pos2::new(scr_cx + (wx - cam_x) * ppm, scr_cy - (wy - cam_y) * ppm);
                if self.scratch.dot_grid.try_occupy(pos) {
                    dot_batch.add_dot(pos, 1.35, mcol);
                    drawn_dots += 1;
                }
            }
        }

        // 4. Procesar predios no clasificados (acceso 100% O(1) en arrays planos, CERO String allocs)
        for i in 0..self.scratch.unclassified_ids.len() {
            let idx = self.scratch.unclassified_ids[i];
            if editing_idx == Some(idx) {
                continue;
            }
            let rm = self.render_meta[idx as usize];
            let custom_geom = if (rm.flags & FLAG_CUSTOM_GEOM) != 0 {
                self.custom_geom_by_idx
                    .get(&idx)
                    .and_then(|r| self.edits.geoms.get(r))
            } else {
                None
            };
            let (min_x, min_y, max_x, max_y) = match custom_geom {
                Some(ge) => ge.bbox,
                None => {
                    let b = self.dataset.bboxes[idx as usize];
                    (b[0], b[1], b[2], b[3])
                }
            };
            let bw = (max_x - min_x) * ppm;
            let bh = (max_y - min_y) * ppm;

            if bw < 3.0 && bh < 3.0 {
                if let Some(mcol) = uncls_micro_col {
                    let pos = Pos2::new(
                        scr_cx + (0.5 * (min_x + max_x) - cam_x) * ppm,
                        scr_cy - (0.5 * (min_y + max_y) - cam_y) * ppm,
                    );
                    if self.scratch.dot_grid.try_occupy(pos) {
                        dot_batch.add_dot(pos, 1.0, mcol);
                        drawn_dots += 1;
                    }
                }
                continue;
            }

            // LOD micro-polígono (3..5.5 px sin clasificar): 1 quad exacto de 4 vértices en vez de 24-48 vértices de bordes
            if bw < 5.5 && bh < 5.5 {
                if let Some(mcol) = uncls_micro_col {
                    let sx0 = scr_cx + (min_x - cam_x) * ppm;
                    let sx1 = scr_cx + (max_x - cam_x) * ppm;
                    let sy0 = scr_cy - (max_y - cam_y) * ppm;
                    let sy1 = scr_cy - (min_y - cam_y) * ppm;
                    let pos = Pos2::new(0.5 * (sx0 + sx1), 0.5 * (sy0 + sy1));
                    if self.scratch.dot_grid.try_occupy(pos) {
                        dot_batch.add_rect_bounds(sx0, sy0, sx1.max(sx0 + 1.2), sy1.max(sy0 + 1.2), mcol);
                        drawn_dots += 1;
                    }
                }
                continue;
            }

            drawn_polys += 1;
            let p = &self.dataset.props[idx as usize];

            if allow_uncls_fill && uncls_fill.a() > 0 && bw >= 4.0 && bh >= 4.0 {
                emit_fill(
                    &self.dataset,
                    p,
                    custom_geom,
                    uncls_fill,
                    cam_x,
                    cam_y,
                    ppm,
                    scr_cx,
                    scr_cy,
                    &mut self.tri_cache,
                    &mut self.scratch.tri_coords,
                    &mut self.scratch.tri_holes,
                    &mut fill_batch,
                );
            }

            if self.show_outline {
                emit_outline(
                    &self.dataset,
                    p,
                    custom_geom,
                    uncls_stroke,
                    base_half_w,
                    clip_rect,
                    cam_x,
                    cam_y,
                    ppm,
                    scr_cx,
                    scr_cy,
                    &mut self.scratch.screen_pts,
                    &mut base_outline_batch,
                );
            }

            if self.show_labels
                && deferred_uncls_labels.len() < MAX_LABELS_PER_FRAME * 2
                && (rm.name_idx != NO_NAME || (bw >= 54.0 && bh >= 22.0))
                && bw >= 24.0
                && bh >= 14.0
            {
                let center = Pos2::new(
                    scr_cx + (0.5 * (min_x + max_x) - cam_x) * ppm,
                    scr_cy - (0.5 * (min_y + max_y) - cam_y) * ppm,
                );
                if expanded_rect.contains(center) {
                    if rm.name_idx != NO_NAME && self.scene_cache.labels.len() < MAX_LABELS_PER_FRAME {
                        let nm = &self.resolved_names[rm.name_idx as usize];
                        let txt = if nm.len() > 24 {
                            format!(
                                "{}…\n{}-{}",
                                &nm[..nm.floor_char_boundary(22)],
                                p.manzana,
                                p.predio
                            )
                        } else {
                            format!("{nm}\n{}-{}", p.manzana, p.predio)
                        };
                        let est_w = (txt.lines().map(|l| l.len()).max().unwrap_or(5) as f32) * 6.5;
                        if self.scratch.label_placer.try_place(center, est_w, 26.0) {
                            let galley = painter.layout_no_wrap(txt, label_font.clone(), Color32::WHITE);
                            let sz = galley.size();
                            self.scene_cache.labels.push(CachedLabel {
                                center,
                                top_left: Pos2::new(center.x - 0.5 * sz.x, center.y - 0.5 * sz.y),
                                galley,
                                is_classified: true,
                            });
                        }
                    } else if bw >= 54.0 && bh >= 22.0 {
                        deferred_uncls_labels.push((center, p.manzana, p.predio));
                    }
                }
            }
        }

        // 5. Procesar predios clasificados / editados / fusionados (siempre arriba y nunca colapsados)
        for i in 0..self.scratch.classified_ids.len() {
            let idx = self.scratch.classified_ids[i];
            if editing_idx == Some(idx) {
                continue;
            }
            let rm = self.render_meta[idx as usize];
            let slot = self.folder_palette[rm.folder_id as usize];
            let custom_geom = if (rm.flags & FLAG_CUSTOM_GEOM) != 0 {
                self.custom_geom_by_idx
                    .get(&idx)
                    .and_then(|r| self.edits.geoms.get(r))
            } else {
                None
            };
            let (min_x, min_y, max_x, max_y) = match custom_geom {
                Some(ge) => ge.bbox,
                None => {
                    let b = self.dataset.bboxes[idx as usize];
                    (b[0], b[1], b[2], b[3])
                }
            };
            let bw = (max_x - min_x) * ppm;
            let bh = (max_y - min_y) * ppm;

            if bw < 3.0 && bh < 3.0 {
                let pos = Pos2::new(
                    scr_cx + (0.5 * (min_x + max_x) - cam_x) * ppm,
                    scr_cy - (0.5 * (min_y + max_y) - cam_y) * ppm,
                );
                dot_batch.add_dot(pos, 2.1, slot.stroke);
                drawn_dots += 1;
                continue;
            }

            drawn_polys += 1;
            let p = &self.dataset.props[idx as usize];

            if allow_fill && slot.fill.a() > 0 {
                emit_fill(
                    &self.dataset,
                    p,
                    custom_geom,
                    slot.fill,
                    cam_x,
                    cam_y,
                    ppm,
                    scr_cx,
                    scr_cy,
                    &mut self.tri_cache,
                    &mut self.scratch.tri_coords,
                    &mut self.scratch.tri_holes,
                    &mut fill_batch,
                );
            }

            emit_outline(
                &self.dataset,
                p,
                custom_geom,
                slot.stroke,
                cls_half_w,
                clip_rect,
                cam_x,
                cam_y,
                ppm,
                scr_cx,
                scr_cy,
                &mut self.scratch.screen_pts,
                &mut top_outline_batch,
            );

            let (min_lbl_w, min_lbl_h) = if rm.name_idx != NO_NAME {
                (24.0, 14.0)
            } else {
                (36.0, 18.0)
            };
            if self.show_labels
                && self.scene_cache.labels.len() < MAX_LABELS_PER_FRAME
                && bw >= min_lbl_w
                && bh >= min_lbl_h
            {
                let center = Pos2::new(
                    scr_cx + (0.5 * (min_x + max_x) - cam_x) * ppm,
                    scr_cy - (0.5 * (min_y + max_y) - cam_y) * ppm,
                );
                if expanded_rect.contains(center) {
                    let txt = if rm.name_idx != NO_NAME {
                        let nm = &self.resolved_names[rm.name_idx as usize];
                        if nm.len() > 24 {
                            format!(
                                "{}…\n{}-{}",
                                &nm[..nm.floor_char_boundary(22)],
                                p.manzana,
                                p.predio
                            )
                        } else {
                            format!("{nm}\n{}-{}", p.manzana, p.predio)
                        }
                    } else {
                        format!("{}-{}", p.manzana, p.predio)
                    };
                    let est_w = (txt.lines().map(|l| l.len()).max().unwrap_or(5) as f32) * 6.5;
                    let est_h = if txt.contains('\n') { 26.0 } else { 14.0 };
                    if self.scratch.label_placer.try_place(center, est_w, est_h) {
                        let galley = painter.layout_no_wrap(txt, label_font.clone(), Color32::WHITE);
                        let sz = galley.size();
                        self.scene_cache.labels.push(CachedLabel {
                            center,
                            top_left: Pos2::new(center.x - 0.5 * sz.x, center.y - 0.5 * sz.y),
                            galley,
                            is_classified: true,
                        });
                    }
                }
            }
        }

        // 5b. Colocar etiquetas no clasificadas solo en el espacio libre que no choque con nombres/fusiones
        if self.show_labels {
            for (center, manzana, predio) in deferred_uncls_labels {
                if self.scene_cache.labels.len() >= MAX_LABELS_PER_FRAME {
                    break;
                }
                let txt = format!("{manzana}-{predio}");
                let est_w = (txt.len() as f32) * 6.5;
                if self.scratch.label_placer.try_place(center, est_w, 14.0) {
                    let galley = painter.layout_no_wrap(txt, label_font.clone(), Color32::WHITE);
                    let sz = galley.size();
                    self.scene_cache.labels.push(CachedLabel {
                        center,
                        top_left: Pos2::new(center.x - 0.5 * sz.x, center.y - 0.5 * sz.y),
                        galley,
                        is_classified: false,
                    });
                }
            }
        }

        // 6. Empaquetar mallas en orden de capas dentro de la caché retenida
        fill_batch.into_arc_meshes(&mut self.scene_cache.meshes);
        base_outline_batch.into_arc_meshes(&mut self.scene_cache.meshes);
        dot_batch.into_arc_meshes(&mut self.scene_cache.meshes);
        top_outline_batch.into_arc_meshes(&mut self.scene_cache.meshes);

        self.scene_cache.valid = true;
        self.scene_cache.style_gen = style_gen;
        self.scene_cache.cam_mx = self.camera.mx;
        self.scene_cache.cam_my = self.camera.my;
        self.scene_cache.cam_zoom = self.camera.zoom;
        self.scene_cache.rect = rect;
        self.scene_cache.overscan_x = overscan_x;
        self.scene_cache.overscan_y = overscan_y;
        self.scene_cache.visible_count = visible_count;
        self.scene_cache.drawn_polys = drawn_polys;
        self.scene_cache.drawn_dots = drawn_dots;
        self.scene_cache.nodes_visited = self.scratch.query_out.nodes_visited;
        self.scene_cache.subtrees_collapsed = self.scratch.query_out.subtrees_collapsed;
    }

    /// Dibuja la escena completa:
    /// - Capa base desde `RetainedSceneCache` (0.02 ms en reposo/hover, 0.15 ms al panear).
    /// - Capa dinámica (hover, seleccionado, multi-selección) en < 0.03 ms encima.
    fn draw_polygons(&mut self, painter: &Painter, rect: Rect) {
        let style_gen = self.compute_style_gen();
        let ppm_f64 = self.camera.px_per_meter();

        let (dx, dy) = if let Some(offset) = self.scene_cache.reusable_pan_offset(
            self.camera.mx,
            self.camera.my,
            self.camera.zoom,
            ppm_f64,
            rect,
            style_gen,
        ) {
            self.cache_hit = true;
            offset
        } else {
            self.cache_hit = false;
            self.rebuild_scene_cache(painter, rect, style_gen);
            (0.0, 0.0)
        };

        // 1. Pintar capa base cacheada (0 llamadas a BVH/triangulación/recorte!)
        self.scene_cache.paint(painter, dx, dy);

        // 2. Pintar capa dinámica encima (solo hover + selected + multi_selected -> < 0.03 ms!)
        self.draw_dynamic_highlights(painter, rect);

        // 3. Pintar etiquetas cacheadas con `Arc<Galley>` pre-shaping (CERO llamadas a ab_glyph por cuadro!)
        if self.show_labels {
            self.scene_cache.paint_labels(painter, rect, dx, dy);
        }

        self.visible_count = self.scene_cache.visible_count;
        self.drawn_polys = self.scene_cache.drawn_polys;
        self.drawn_dots = self.scene_cache.drawn_dots;
    }

    fn draw_dynamic_highlights(&mut self, painter: &Painter, rect: Rect) {
        let has_remates = self.show_remates && !self.entorno.remate_prop_idxs.is_empty();
        let has_soil_ov = self.show_soil_overlay && self.suelos.loaded;
        if self.hovered.is_none()
            && self.selected.is_none()
            && self.multi_selected.is_empty()
            && !has_remates
            && !has_soil_ov
        {
            return;
        }
        let clip_rect = rect.expand(4.0);
        let ppm = self.camera.px_per_meter() as f32;
        let cam_x = self.camera.mx as f32;
        let cam_y = self.camera.my as f32;
        let scr_cx = rect.center().x;
        let scr_cy = rect.center().y;
        let editing_idx = self.editing_prop_idx;

        let mut hi_fill = MeshBatch::new();
        let mut hi_out = MeshBatch::new();
        let allow_fill = self.show_fill && self.fill_opacity > 0.01;

        // Overlay Clases de Suelo CIREN (I–VIII) sobre predios visibles en el viewport
        if has_soil_ov {
            let (vx0, vy0, vx1, vy1) = self.camera.visible_bounds(clip_rect);
            let qfilter = self.current_query_filter();
            let mut soil_qout = QueryOutput::with_capacity(4096);
            let mut soil_stack = Vec::with_capacity(256);
            self.dataset.bvh.query_render(
                vx0 as f32,
                vy0 as f32,
                vx1 as f32,
                vy1 as f32,
                ppm,
                qfilter,
                3.0,
                &mut soil_stack,
                &mut soil_qout,
            );
            let alpha = (self.fill_opacity * 115.0).clamp(35.0, 145.0) as u8;
            for idx in soil_qout.prop_ids.iter().copied().take(4500) {
                if editing_idx == Some(idx) {
                    continue;
                }
                let sc = self.suelos.get(idx);
                if sc.class == 0 || !self.prop_is_visible_fast(idx) {
                    continue;
                }
                let p = &self.dataset.props[idx as usize];
                let col = soil_color(sc.class, alpha);
                emit_fill(
                    &self.dataset,
                    p,
                    None,
                    col,
                    cam_x,
                    cam_y,
                    ppm,
                    scr_cx,
                    scr_cy,
                    &mut self.tri_cache,
                    &mut self.scratch.tri_coords,
                    &mut self.scratch.tri_holes,
                    &mut hi_fill,
                );
            }
        }

        // Remates TGR (magenta brillante)
        if has_remates {
            let (vx0, vy0, vx1, vy1) = self.camera.visible_bounds(clip_rect);
            let remate_col = Color32::from_rgb(236, 72, 153);
            let remate_fill = Color32::from_rgba_unmultiplied(236, 72, 153, 75);
            for ri in 0..self.entorno.remate_prop_idxs.len() {
                let idx = self.entorno.remate_prop_idxs[ri];
                if editing_idx == Some(idx) || !self.prop_is_visible_fast(idx) {
                    continue;
                }
                let b = self.dataset.bboxes[idx as usize];
                if (b[2] as f64) < vx0
                    || (b[0] as f64) > vx1
                    || (b[3] as f64) < vy0
                    || (b[1] as f64) > vy1
                {
                    continue;
                }
                let custom_geom = if (self.render_meta[idx as usize].flags & FLAG_CUSTOM_GEOM) != 0 {
                    self.custom_geom_by_idx
                        .get(&idx)
                        .and_then(|r| self.edits.geoms.get(r))
                } else {
                    None
                };
                let p = &self.dataset.props[idx as usize];
                if allow_fill {
                    emit_fill(
                        &self.dataset,
                        p,
                        custom_geom,
                        remate_fill,
                        cam_x,
                        cam_y,
                        ppm,
                        scr_cx,
                        scr_cy,
                        &mut self.tri_cache,
                        &mut self.scratch.tri_coords,
                        &mut self.scratch.tri_holes,
                        &mut hi_fill,
                    );
                }
                emit_outline(
                    &self.dataset,
                    p,
                    custom_geom,
                    remate_col,
                    (self.outline_width * 1.4).max(1.5),
                    clip_rect,
                    cam_x,
                    cam_y,
                    ppm,
                    scr_cx,
                    scr_cy,
                    &mut self.scratch.screen_pts,
                    &mut hi_out,
                );
            }
        }

        // Multi-selección (cian)
        for i in 0..self.multi_selected.len() {
            let idx = self.multi_selected[i];
            if editing_idx == Some(idx) {
                continue;
            }
            let custom_geom = if (self.render_meta[idx as usize].flags & FLAG_CUSTOM_GEOM) != 0 {
                self.custom_geom_by_idx
                    .get(&idx)
                    .and_then(|r| self.edits.geoms.get(r))
            } else {
                None
            };
            let p = &self.dataset.props[idx as usize];
            if allow_fill {
                emit_fill(
                    &self.dataset,
                    p,
                    custom_geom,
                    Color32::from_rgba_unmultiplied(56, 189, 248, 105),
                    cam_x,
                    cam_y,
                    ppm,
                    scr_cx,
                    scr_cy,
                    &mut self.tri_cache,
                    &mut self.scratch.tri_coords,
                    &mut self.scratch.tri_holes,
                    &mut hi_fill,
                );
            }
            emit_outline(
                &self.dataset,
                p,
                custom_geom,
                Color32::from_rgb(56, 189, 248),
                (self.outline_width * 1.35).max(1.4),
                clip_rect,
                cam_x,
                cam_y,
                ppm,
                scr_cx,
                scr_cy,
                &mut self.scratch.screen_pts,
                &mut hi_out,
            );
        }

        // Hover (blanco)
        if let Some(idx) = self.hovered {
            if editing_idx != Some(idx) && self.selected != Some(idx) {
                let custom_geom = if (self.render_meta[idx as usize].flags & FLAG_CUSTOM_GEOM) != 0 {
                    self.custom_geom_by_idx
                        .get(&idx)
                        .and_then(|r| self.edits.geoms.get(r))
                } else {
                    None
                };
                let p = &self.dataset.props[idx as usize];
                if allow_fill {
                    emit_fill(
                        &self.dataset,
                        p,
                        custom_geom,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 70),
                        cam_x,
                        cam_y,
                        ppm,
                        scr_cx,
                        scr_cy,
                        &mut self.tri_cache,
                        &mut self.scratch.tri_coords,
                        &mut self.scratch.tri_holes,
                        &mut hi_fill,
                    );
                }
                emit_outline(
                    &self.dataset,
                    p,
                    custom_geom,
                    Color32::WHITE,
                    (self.outline_width * 1.2).max(1.2),
                    clip_rect,
                    cam_x,
                    cam_y,
                    ppm,
                    scr_cx,
                    scr_cy,
                    &mut self.scratch.screen_pts,
                    &mut hi_out,
                );
            }
        }

        // Seleccionado (amarillo brillante)
        if let Some(idx) = self.selected {
            if editing_idx != Some(idx) {
                let custom_geom = if (self.render_meta[idx as usize].flags & FLAG_CUSTOM_GEOM) != 0 {
                    self.custom_geom_by_idx
                        .get(&idx)
                        .and_then(|r| self.edits.geoms.get(r))
                } else {
                    None
                };
                let p = &self.dataset.props[idx as usize];
                if allow_fill {
                    emit_fill(
                        &self.dataset,
                        p,
                        custom_geom,
                        Color32::from_rgba_unmultiplied(250, 204, 21, 110),
                        cam_x,
                        cam_y,
                        ppm,
                        scr_cx,
                        scr_cy,
                        &mut self.tri_cache,
                        &mut self.scratch.tri_coords,
                        &mut self.scratch.tri_holes,
                        &mut hi_fill,
                    );
                }
                emit_outline(
                    &self.dataset,
                    p,
                    custom_geom,
                    Color32::from_rgb(250, 204, 21),
                    (self.outline_width * 1.45).max(1.5),
                    clip_rect,
                    cam_x,
                    cam_y,
                    ppm,
                    scr_cx,
                    scr_cy,
                    &mut self.scratch.screen_pts,
                    &mut hi_out,
                );
            }
        }

        hi_fill.flush(painter);
        hi_out.flush(painter);
    }

    fn draw_edit_shape_overlay(&mut self, ui: &mut egui::Ui, painter: &Painter, rect: Rect) {
        if self.editing_ring.len() < 3 {
            return;
        }
        let n = self.editing_ring.len();
        let screen_pts: Vec<Pos2> = self
            .editing_ring
            .iter()
            .map(|v| self.camera.world_to_screen(v[0] as f64, v[1] as f64, rect))
            .collect();

        let mut batch = MeshBatch::new();
        batch.add_clipped_ring(&screen_pts, rect.expand(4.0), 1.8, Color32::from_rgb(56, 189, 248));
        batch.flush(painter);

        let pointer_pos = ui.input(|i| i.pointer.interact_pos());
        let primary_down = ui.input(|i| i.pointer.primary_down());
        let primary_pressed = ui.input(|i| i.pointer.primary_pressed());
        let secondary_clicked = ui.input(|i| i.pointer.secondary_clicked());

        let mut vertex_committed = false;

        if !primary_down && self.dragging_vertex.is_some() {
            self.dragging_vertex = None;
            vertex_committed = true;
        }

        if let (Some(vi), Some(pos)) = (self.dragging_vertex, pointer_pos) {
            if primary_down && rect.contains(pos) {
                let (wx, wy) = self.camera.screen_to_world(pos, rect);
                if let Some(v) = self.editing_ring.get_mut(vi) {
                    *v = [wx as f32, wy as f32];
                }
            }
        }

        let mut delete_idx: Option<usize> = None;
        let mut insert_at: Option<(usize, [f32; 2])> = None;

        if self.dragging_vertex.is_none() {
            if let Some(pos) = pointer_pos {
                if primary_pressed || secondary_clicked {
                    for (i, &sp) in screen_pts.iter().enumerate() {
                        if sp.distance(pos) <= 9.0 {
                            if secondary_clicked && n > 3 {
                                delete_idx = Some(i);
                            } else if primary_pressed {
                                self.push_undo();
                                self.dragging_vertex = Some(i);
                            }
                            break;
                        }
                    }
                    if self.dragging_vertex.is_none() && delete_idx.is_none() && primary_pressed {
                        for i in 0..n {
                            let j = (i + 1) % n;
                            let mid_s = Pos2::new(
                                0.5 * (screen_pts[i].x + screen_pts[j].x),
                                0.5 * (screen_pts[i].y + screen_pts[j].y),
                            );
                            if screen_pts[i].distance(screen_pts[j]) >= 28.0
                                && mid_s.distance(pos) <= 7.5
                            {
                                let mid_w = [
                                    0.5 * (self.editing_ring[i][0] + self.editing_ring[j][0]),
                                    0.5 * (self.editing_ring[i][1] + self.editing_ring[j][1]),
                                ];
                                insert_at = Some((j, mid_w));
                                break;
                            }
                        }
                    }
                }
            }
        }

        if let Some(di) = delete_idx {
            self.push_undo();
            self.editing_ring.remove(di);
            vertex_committed = true;
        } else if let Some((ins_idx, pt)) = insert_at {
            self.push_undo();
            self.editing_ring.insert(ins_idx, pt);
            self.dragging_vertex = Some(ins_idx);
            vertex_committed = true;
        }

        if vertex_committed {
            if let Some(rol) = self.editing_rol.clone() {
                if self.editing_ring.len() >= 3 {
                    let ge = build_geom_edit_from_merc(
                        self.editing_ring.clone(),
                        self.dataset.origin_mx,
                        self.dataset.origin_my,
                    );
                    self.edits.geoms.insert(rol, ge);
                    self.rebuild_render_index();
                    self.mark_dirty();
                }
            }
        }

        for i in 0..screen_pts.len() {
            let j = (i + 1) % screen_pts.len();
            if screen_pts[i].distance(screen_pts[j]) >= 28.0 {
                let mid = Pos2::new(
                    0.5 * (screen_pts[i].x + screen_pts[j].x),
                    0.5 * (screen_pts[i].y + screen_pts[j].y),
                );
                painter.circle_filled(mid, 4.5, Color32::from_rgba_unmultiplied(56, 189, 248, 220));
            }
        }
        for (i, &sp) in screen_pts.iter().enumerate() {
            let fill = if self.dragging_vertex == Some(i) {
                Color32::from_rgb(250, 204, 21)
            } else {
                Color32::WHITE
            };
            painter.circle(sp, 6.0, fill, Stroke::new(1.5_f32, Color32::BLACK));
        }
    }

    fn draw_ruler_pill(
        painter: &Painter,
        center: Pos2,
        text: &str,
        font_size: f32,
        text_color: Color32,
        border_color: Color32,
        bg_alpha: u8,
        pad_x: f32,
        pad_y: f32,
    ) {
        let galley = painter.layout_no_wrap(
            text.to_owned(),
            FontId::proportional(font_size),
            text_color,
        );
        let size = galley.size();
        let bg_rect = Rect::from_center_size(
            center,
            egui::Vec2::new(size.x + pad_x * 2.0, size.y + pad_y * 2.0),
        );
        painter.rect_filled(
            bg_rect,
            egui::CornerRadius::same(6),
            Color32::from_rgba_unmultiplied(15, 23, 42, bg_alpha),
        );
        painter.rect_stroke(
            bg_rect,
            egui::CornerRadius::same(6),
            Stroke::new(1.2_f32, border_color),
            egui::StrokeKind::Outside,
        );
        painter.galley(
            Pos2::new(center.x - size.x * 0.5, center.y - size.y * 0.5),
            galley,
            text_color,
        );
    }

    fn draw_ruler_overlay(&mut self, painter: &Painter, rect: Rect) {
        if self.ruler_pts.is_empty() {
            return;
        }
        let spts: Vec<Pos2> = self
            .ruler_pts
            .iter()
            .map(|v| self.camera.world_to_screen(v[0] as f64, v[1] as f64, rect))
            .collect();

        // Relleno suave para resaltar el área medida sobre el mapa satelital
        if spts.len() >= 3 {
            let poly_fill = Color32::from_rgba_unmultiplied(250, 204, 21, 38);
            painter.add(egui::Shape::convex_polygon(
                spts.clone(),
                poly_fill,
                Stroke::NONE,
            ));
        }

        // Contorno oscuro de alto contraste + línea amarilla encima
        let mut shadow_batch = MeshBatch::new();
        let mut batch = MeshBatch::new();
        for i in 0..spts.len().saturating_sub(1) {
            shadow_batch.add_clipped_segment(
                spts[i],
                spts[i + 1],
                rect.expand(4.0),
                4.2,
                Color32::from_rgba_unmultiplied(15, 23, 42, 210),
            );
            batch.add_clipped_segment(
                spts[i],
                spts[i + 1],
                rect.expand(4.0),
                2.2,
                Color32::from_rgb(250, 204, 21),
            );
        }
        if spts.len() >= 3 {
            shadow_batch.add_clipped_segment(
                *spts.last().unwrap(),
                spts[0],
                rect.expand(4.0),
                3.2,
                Color32::from_rgba_unmultiplied(15, 23, 42, 160),
            );
            batch.add_clipped_segment(
                *spts.last().unwrap(),
                spts[0],
                rect.expand(4.0),
                1.6,
                Color32::from_rgba_unmultiplied(250, 204, 21, 190),
            );
        }
        shadow_batch.flush(painter);
        batch.flush(painter);

        // Etiquetas de distancia por segmento con fondo oscuro de alto contraste
        let mut dist_m = 0.0_f64;
        for i in 0..self.ruler_pts.len().saturating_sub(1) {
            let a = self.ruler_pts[i];
            let b = self.ruler_pts[i + 1];
            let avg_my = 0.5 * (a[1] as f64 + b[1] as f64) + self.dataset.origin_my;
            let lat_r = 2.0 * (avg_my / MERCATOR_R).exp().atan() - std::f64::consts::FRAC_PI_2;
            let dm = ((b[0] - a[0]) as f64).hypot((b[1] - a[1]) as f64) * lat_r.cos();
            dist_m += dm;

            let sa = spts[i];
            let sb = spts[i + 1];
            if sa.distance(sb) >= 48.0 {
                let mid = Pos2::new(0.5 * (sa.x + sb.x), 0.5 * (sa.y + sb.y));
                let seg_txt = if dm >= 1000.0 {
                    format!("{:.2} km", dm / 1000.0)
                } else {
                    format!("{:.1} m", dm)
                };
                Self::draw_ruler_pill(
                    painter,
                    mid,
                    &seg_txt,
                    11.5,
                    Color32::from_rgb(254, 240, 138),
                    Color32::from_rgba_unmultiplied(250, 204, 21, 180),
                    232,
                    5.0,
                    2.5,
                );
            }
        }

        // Etiqueta de área en el centroide del polígono
        let area_m2 = if self.ruler_pts.len() >= 3 {
            compute_area_m2_from_merc(&self.ruler_pts, self.dataset.origin_my)
        } else {
            0.0
        };
        if area_m2 > 0.0 && spts.len() >= 3 {
            let mut min_x = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            let mut cx = 0.0_f32;
            let mut cy = 0.0_f32;
            for &sp in &spts {
                min_x = min_x.min(sp.x);
                max_x = max_x.max(sp.x);
                min_y = min_y.min(sp.y);
                max_y = max_y.max(sp.y);
                cx += sp.x;
                cy += sp.y;
            }
            let n = spts.len() as f32;
            if (max_x - min_x) >= 60.0 && (max_y - min_y) >= 40.0 {
                let centroid = Pos2::new(cx / n, cy / n);
                let area_txt = formatear_area(area_m2);
                Self::draw_ruler_pill(
                    painter,
                    centroid,
                    &area_txt,
                    13.5,
                    Color32::WHITE,
                    Color32::from_rgb(250, 204, 21),
                    238,
                    8.0,
                    4.0,
                );
            }
        }

        // Puntos arrastrables de la regla (resaltados al pasar el mouse o arrastrar)
        let hover_pos = painter.ctx().input(|i| i.pointer.hover_pos());
        for (i, &sp) in spts.iter().enumerate() {
            let is_drag = self.ruler_dragging == Some(i);
            let is_hover = !is_drag && hover_pos.map_or(false, |hp| hp.distance(sp) <= 10.5);
            let radius = if is_drag || is_hover { 7.5 } else { 5.5 };
            let fill = if is_drag {
                Color32::WHITE
            } else if is_hover {
                Color32::from_rgb(254, 240, 138)
            } else {
                Color32::from_rgb(250, 204, 21)
            };
            painter.circle(sp, radius, fill, Stroke::new(1.8_f32, Color32::BLACK));
        }

        // Resumen superior en cápsula oscura (despejada de los botones flotantes superiores)
        let dist_txt = if dist_m >= 1000.0 {
            format!("{:.2} km", dist_m / 1000.0)
        } else {
            format!("{:.1} m", dist_m)
        };
        let txt = if area_m2 > 0.0 {
            format!(
                "📏 {}  ·  Área: {}   (arrastra puntos · clic der. borra)",
                dist_txt,
                formatear_area(area_m2)
            )
        } else {
            format!(
                "📏 {}   (arrastra puntos · clic der. borra)",
                dist_txt
            )
        };
        Self::draw_ruler_pill(
            painter,
            Pos2::new(rect.center().x, rect.top() + 54.0),
            &txt,
            14.0,
            Color32::from_rgb(254, 240, 138),
            Color32::from_rgb(250, 204, 21),
            240,
            12.0,
            5.5,
        );
    }

    fn draw_color_settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_color_settings {
            return;
        }
        let mut open = self.show_color_settings;
        let mut do_reset_all = false;
        let mut do_clear_all_fill = false;
        let mut reset_one: Option<String> = None;
        let mut color_changed_tag: Option<String> = None;
        let mut pending_folder_color: Option<(String, [u8; 3], [u8; 4])> = None;

        let folder_names = self.folder_names_sorted();
        let vp_id = egui::ViewportId::from_hash_of("vp_color_settings");
        let builder = egui::ViewportBuilder::default()
            .with_title("Colores por carpeta")
            .with_inner_size([480.0, 480.0])
            .with_min_inner_size([320.0, 260.0])
            .with_resizable(true)
            .with_always_on_top();

        ctx.show_viewport_immediate(vp_id, builder, |vp_ctx, _class| {
            if vp_ctx.input(|i| i.viewport().close_requested()) {
                open = false;
                return;
            }
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::central_panel(&vp_ctx.style())
                        .inner_margin(egui::Margin::same(10)),
                )
                .show(vp_ctx, |ui| {
                    ui.label(
                        RichText::new("Elige borde y relleno de cada carpeta. Desmarca la casilla de relleno para dejarla sin color. Se aplica y guarda automáticamente.")
                            .small()
                            .weak(),
                    );
                    ui.add_space(6.0);

                    egui::ScrollArea::vertical()
                        .id_salt("color_settings_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("color_settings_grid")
                                .num_columns(4)
                                .spacing([12.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    ui.label(RichText::new("Carpeta").strong());
                                    ui.label(RichText::new("Borde").strong());
                                    ui.label(RichText::new("Relleno").strong());
                                    ui.label("");
                                    ui.end_row();

                                    ui.label("Roles (SII sin clasificar)");
                                    let mut ch = ui
                                        .color_edit_button_srgb(&mut self.unclassified_stroke)
                                        .changed();
                                    ui.horizontal(|ui| {
                                        let mut has_fill = self.unclassified_fill[3] > 0;
                                        if ui
                                            .checkbox(&mut has_fill, "")
                                            .on_hover_text("Activar o quitar color de relleno")
                                            .changed()
                                        {
                                            if has_fill {
                                                let (_, df) = default_folder_colors("Roles");
                                                if self.unclassified_fill[0] == 0
                                                    && self.unclassified_fill[1] == 0
                                                    && self.unclassified_fill[2] == 0
                                                {
                                                    self.unclassified_fill[0] = df.0;
                                                    self.unclassified_fill[1] = df.1;
                                                    self.unclassified_fill[2] = df.2;
                                                }
                                                self.unclassified_fill[3] =
                                                    ((df.3 as f32 * 0.42) as u8).max(40);
                                            } else {
                                                self.unclassified_fill[3] = 0;
                                            }
                                            ch = true;
                                        }
                                        if self.unclassified_fill[3] > 0 {
                                            ch |= ui
                                                .color_edit_button_srgba_unmultiplied(
                                                    &mut self.unclassified_fill,
                                                )
                                                .changed();
                                        } else {
                                            ui.label(RichText::new("Sin color").small().weak());
                                        }
                                    });
                                    if ch {
                                        color_changed_tag =
                                            Some(format!("color:{UNCLASSIFIED_COLOR_KEY}"));
                                    }
                                    if ui.small_button("↺").on_hover_text("Restablecer").clicked()
                                    {
                                        reset_one = Some(UNCLASSIFIED_COLOR_KEY.into());
                                    }
                                    ui.end_row();

                                    for fname in &folder_names {
                                        let (cur_s, cur_f) = self.notes.folder_colors_by_name(fname);
                                        let mut s_rgb = [cur_s.r(), cur_s.g(), cur_s.b()];
                                        let mut f_rgba = [cur_f.0, cur_f.1, cur_f.2, cur_f.3];

                                        let disp = if fname == "Roles" {
                                            "Roles (marcados)"
                                        } else {
                                            fname.as_str()
                                        };
                                        ui.label(disp);
                                        let mut ch_f =
                                            ui.color_edit_button_srgb(&mut s_rgb).changed();
                                        ui.horizontal(|ui| {
                                            let mut has_fill = f_rgba[3] > 0;
                                            if ui
                                                .checkbox(&mut has_fill, "")
                                                .on_hover_text("Activar o quitar color de relleno")
                                                .changed()
                                            {
                                                if has_fill {
                                                    let (_, df) = default_folder_colors(fname);
                                                    if f_rgba[0] == 0
                                                        && f_rgba[1] == 0
                                                        && f_rgba[2] == 0
                                                    {
                                                        f_rgba[0] = df.0;
                                                        f_rgba[1] = df.1;
                                                        f_rgba[2] = df.2;
                                                    }
                                                    f_rgba[3] = df.3.max(60);
                                                } else {
                                                    f_rgba[3] = 0;
                                                }
                                                ch_f = true;
                                            }
                                            if f_rgba[3] > 0 {
                                                ch_f |= ui
                                                    .color_edit_button_srgba_unmultiplied(
                                                        &mut f_rgba,
                                                    )
                                                    .changed();
                                            } else {
                                                ui.label(RichText::new("Sin color").small().weak());
                                            }
                                        });
                                        if ch_f {
                                            color_changed_tag = Some(format!("color:{fname}"));
                                            pending_folder_color =
                                                Some((fname.clone(), s_rgb, f_rgba));
                                        }
                                        if ui
                                            .small_button("↺")
                                            .on_hover_text("Restablecer")
                                            .clicked()
                                        {
                                            reset_one = Some(fname.clone());
                                        }
                                        ui.end_row();
                                    }
                                });

                            ui.separator();
                            ui.horizontal(|ui| {
                                if ui.button("Restablecer todos").clicked() {
                                    do_reset_all = true;
                                }
                                if ui
                                    .button("Sin relleno a todos")
                                    .on_hover_text("Quitar el color de relleno en todas las carpetas")
                                    .clicked()
                                {
                                    do_clear_all_fill = true;
                                }
                                let status = if self.edits_dirty {
                                    "● guardando…"
                                } else {
                                    "✓ auto-guardado"
                                };
                                ui.label(RichText::new(status).small().weak());
                            });
                        });
                });
        });

        self.show_color_settings = open;

        if let Some(tag) = color_changed_tag {
            self.push_undo_grouped(&tag);
            if let Some((fname, s_rgb, f_rgba)) = pending_folder_color {
                self.notes.set_folder_colors(
                    &fname,
                    Color32::from_rgb(s_rgb[0], s_rgb[1], s_rgb[2]),
                    (f_rgba[0], f_rgba[1], f_rgba[2], f_rgba[3]),
                );
                self.edits.folder_colors.insert(
                    fname,
                    (
                        (s_rgb[0], s_rgb[1], s_rgb[2]),
                        (f_rgba[0], f_rgba[1], f_rgba[2], f_rgba[3]),
                    ),
                );
            } else if tag == format!("color:{UNCLASSIFIED_COLOR_KEY}") {
                let s = self.unclassified_stroke;
                let f = self.unclassified_fill;
                self.edits.folder_colors.insert(
                    UNCLASSIFIED_COLOR_KEY.into(),
                    ((s[0], s[1], s[2]), (f[0], f[1], f[2], f[3])),
                );
            }
            self.sync_palette_and_masks();
            self.colors_dirty = true;
            self.mark_dirty();
        }

        if let Some(key) = reset_one {
            self.push_undo();
            self.edits.folder_colors.remove(&key);
            self.sync_folder_colors_from_edits();
            self.save_edits();
        } else if do_clear_all_fill {
            self.push_undo();
            self.unclassified_fill[3] = 0;
            let us = self.unclassified_stroke;
            let uf = self.unclassified_fill;
            self.edits.folder_colors.insert(
                UNCLASSIFIED_COLOR_KEY.into(),
                ((us[0], us[1], us[2]), (uf[0], uf[1], uf[2], uf[3])),
            );
            for fname in &folder_names {
                let (cur_s, cur_f) = self.notes.folder_colors_by_name(fname);
                let new_fill = (cur_f.0, cur_f.1, cur_f.2, 0);
                self.notes.set_folder_colors(fname, cur_s, new_fill);
                self.edits.folder_colors.insert(
                    fname.clone(),
                    ((cur_s.r(), cur_s.g(), cur_s.b()), new_fill),
                );
            }
            self.sync_palette_and_masks();
            self.colors_dirty = true;
            self.mark_dirty();
        } else if do_reset_all {
            self.push_undo();
            self.edits.folder_colors.clear();
            self.sync_folder_colors_from_edits();
            self.save_edits();
        }
    }

    fn draw_manage_folders_window(&mut self, ctx: &egui::Context) {
        if !self.show_manage_folders {
            return;
        }
        enum FolderAction {
            Create(String),
            Move(String, isize),
            Rename(String, String),
            Delete(String),
            ResetOrder,
        }

        let mut open = self.show_manage_folders;
        let mut action: Option<FolderAction> = None;
        let mut start_rename: Option<String> = None;
        let mut cancel_rename = false;
        let mut start_delete: Option<String> = None;
        let mut cancel_delete = false;

        let all_names = self.folder_names_sorted();
        let other_names: Vec<String> = all_names
            .iter()
            .filter(|n| !n.starts_with("En venta"))
            .cloned()
            .collect();
        let venta_names: Vec<String> = all_names
            .iter()
            .filter(|n| n.starts_with("En venta"))
            .cloned()
            .collect();

        let vp_id = egui::ViewportId::from_hash_of("vp_manage_folders");
        let builder = egui::ViewportBuilder::default()
            .with_title("Gestionar carpetas")
            .with_inner_size([540.0, 520.0])
            .with_min_inner_size([380.0, 300.0])
            .with_resizable(true)
            .with_always_on_top();

        ctx.show_viewport_immediate(vp_id, builder, |vp_ctx, _class| {
            if vp_ctx.input(|i| i.viewport().close_requested()) {
                open = false;
                return;
            }
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::central_panel(&vp_ctx.style())
                        .inner_margin(egui::Margin::same(12)),
                )
                .show(vp_ctx, |ui| {
                    ui.label(
                        RichText::new("Reordena con ↑/↓, renombra con ✏ o elimina con 🗑. Los cambios se aplican en todo el visor y se guardan automáticamente (Ctrl+Z deshace).")
                            .small()
                            .weak(),
                    );
                    ui.add_space(6.0);

                    if let Some(err) = &self.manage_folder_error {
                        ui.label(RichText::new(err).small().color(Color32::from_rgb(248, 113, 113)));
                        ui.add_space(4.0);
                    }

                    egui::ScrollArea::vertical()
                        .id_salt("manage_folders_scroll")
                        .max_height((ui.available_height() - 88.0).max(120.0))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let draw_section = |ui: &mut egui::Ui,
                                                title: &str,
                                                items: &[String],
                                                strip_prefix: Option<&str>,
                                                notes: &NotesStore,
                                                renaming: &mut Option<(String, String)>,
                                                confirm_del: &Option<String>,
                                                action: &mut Option<FolderAction>,
                                                start_rename: &mut Option<String>,
                                                cancel_rename: &mut bool,
                                                start_delete: &mut Option<String>,
                                                cancel_delete: &mut bool| {
                                ui.label(
                                    RichText::new(title)
                                        .small()
                                        .strong()
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                                ui.add_space(2.0);
                                let len = items.len();
                                for (i, fname) in items.iter().enumerate() {
                                    let (stroke, _) = notes.folder_colors_by_name(fname);
                                    let count = notes
                                        .folders
                                        .iter()
                                        .find(|f| &f.name == fname)
                                        .map(|f| f.prop_count)
                                        .unwrap_or(0);
                                    let is_system = fname == "Roles";
                                    let is_renaming = renaming
                                        .as_ref()
                                        .map_or(false, |(old, _)| old == fname);
                                    let is_confirm_del = confirm_del
                                        .as_deref()
                                        .map_or(false, |d| d == fname);

                                    egui::Frame::NONE
                                        .fill(if i % 2 == 0 {
                                            Color32::from_rgb(24, 33, 47)
                                        } else {
                                            Color32::from_rgb(19, 27, 40)
                                        })
                                        .corner_radius(4.0)
                                        .inner_margin(egui::Margin::symmetric(8, 5))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                let (swatch, _) = ui.allocate_exact_size(
                                                    egui::vec2(12.0, 12.0),
                                                    Sense::hover(),
                                                );
                                                ui.painter().rect_filled(swatch, 2.0, stroke);

                                                if is_renaming {
                                                    let buf = &mut renaming.as_mut().unwrap().1;
                                                    let resp = ui.add(
                                                        egui::TextEdit::singleline(buf)
                                                            .desired_width(210.0)
                                                            .hint_text("Nuevo nombre…"),
                                                    );
                                                    let submit_enter = resp.lost_focus()
                                                        && ui.input(|inp| {
                                                            inp.key_pressed(Key::Enter)
                                                        });
                                                    let esc = ui.input(|inp| {
                                                        inp.key_pressed(Key::Escape)
                                                    });
                                                    let cur_val = buf.clone();
                                                    if ui.small_button("✓").on_hover_text("Guardar nombre").clicked()
                                                        || submit_enter
                                                    {
                                                        *action = Some(FolderAction::Rename(
                                                            fname.clone(),
                                                            cur_val,
                                                        ));
                                                    }
                                                    if ui.small_button("✕").on_hover_text("Cancelar").clicked()
                                                        || esc
                                                    {
                                                        *cancel_rename = true;
                                                    }
                                                } else {
                                                    let disp = if is_system {
                                                        "Roles (marcados)".to_owned()
                                                    } else if let Some(pfx) = strip_prefix {
                                                        fname
                                                            .strip_prefix(pfx)
                                                            .unwrap_or(fname)
                                                            .to_owned()
                                                    } else {
                                                        fname.clone()
                                                    };
                                                    ui.label(RichText::new(disp).strong());
                                                    ui.label(
                                                        RichText::new(format!("({count})"))
                                                            .small()
                                                            .weak(),
                                                    );
                                                    if is_system {
                                                        ui.label(
                                                            RichText::new("base")
                                                                .small()
                                                                .color(Color32::from_rgb(100, 116, 139)),
                                                        );
                                                    }
                                                }

                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        if is_confirm_del {
                                                            if ui.small_button("No").clicked() {
                                                                *cancel_delete = true;
                                                            }
                                                            if ui
                                                                .small_button(
                                                                    RichText::new("Sí, eliminar")
                                                                        .color(Color32::from_rgb(
                                                                            252, 165, 165,
                                                                        )),
                                                                )
                                                                .clicked()
                                                            {
                                                                *action = Some(
                                                                    FolderAction::Delete(
                                                                        fname.clone(),
                                                                    ),
                                                                );
                                                            }
                                                        } else {
                                                            if ui
                                                                .add_enabled(
                                                                    !is_system,
                                                                    egui::Button::new("🗑").small(),
                                                                )
                                                                .on_hover_text(if is_system {
                                                                    "Carpeta base del sistema (no se puede eliminar)"
                                                                } else {
                                                                    "Eliminar carpeta"
                                                                })
                                                                .clicked()
                                                            {
                                                                *start_delete =
                                                                    Some(fname.clone());
                                                            }
                                                            if ui
                                                                .add_enabled(
                                                                    !is_system && !is_renaming,
                                                                    egui::Button::new("✏").small(),
                                                                )
                                                                .on_hover_text(if is_system {
                                                                    "Carpeta base del sistema (no se puede renombrar)"
                                                                } else {
                                                                    "Cambiar nombre"
                                                                })
                                                                .clicked()
                                                            {
                                                                *start_rename =
                                                                    Some(fname.clone());
                                                            }
                                                            if ui
                                                                .add_enabled(
                                                                    i + 1 < len,
                                                                    egui::Button::new("↓").small(),
                                                                )
                                                                .on_hover_text("Mover hacia abajo")
                                                                .clicked()
                                                            {
                                                                *action = Some(FolderAction::Move(
                                                                    fname.clone(),
                                                                    1,
                                                                ));
                                                            }
                                                            if ui
                                                                .add_enabled(
                                                                    i > 0,
                                                                    egui::Button::new("↑").small(),
                                                                )
                                                                .on_hover_text("Mover hacia arriba")
                                                                .clicked()
                                                            {
                                                                *action = Some(FolderAction::Move(
                                                                    fname.clone(),
                                                                    -1,
                                                                ));
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                            if is_confirm_del && count > 0 {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "Los {count} rol(es) sin notas pasarán a sin clasificar; los que tengan nombre o comentarios se conservarán en 'Roles'."
                                                    ))
                                                    .small()
                                                    .color(Color32::from_rgb(253, 224, 71)),
                                                );
                                            }
                                        });
                                    ui.add_space(2.0);
                                }
                            };

                            draw_section(
                                ui,
                                "Carpetas principales",
                                &other_names,
                                None,
                                &self.notes,
                                &mut self.renaming_folder,
                                &self.confirm_delete_folder,
                                &mut action,
                                &mut start_rename,
                                &mut cancel_rename,
                                &mut start_delete,
                                &mut cancel_delete,
                            );

                            if !venta_names.is_empty() {
                                ui.add_space(8.0);
                                draw_section(
                                    ui,
                                    "Subcarpetas de \"En venta/\"",
                                    &venta_names,
                                    Some("En venta/"),
                                    &self.notes,
                                    &mut self.renaming_folder,
                                    &self.confirm_delete_folder,
                                    &mut action,
                                    &mut start_rename,
                                    &mut cancel_rename,
                                    &mut start_delete,
                                    &mut cancel_delete,
                                );
                            }
                        });

                    ui.separator();
                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.manage_new_folder)
                                .desired_width((ui.available_width() - 95.0).max(150.0))
                                .hint_text("Nueva carpeta (ej. Arándanos o En venta/Parcelas)"),
                        );
                        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if ui.button("+ Crear").clicked() || enter {
                            action = Some(FolderAction::Create(self.manage_new_folder.clone()));
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !self.edits.folder_order.is_empty(),
                                egui::Button::new("Orden alfabético"),
                            )
                            .on_hover_text("Quita el orden manual y vuelve a ordenar A–Z")
                            .clicked()
                        {
                            action = Some(FolderAction::ResetOrder);
                        }
                        let status = if self.edits_dirty {
                            "● guardando…"
                        } else {
                            "✓ auto-guardado"
                        };
                        ui.label(RichText::new(status).small().weak());
                    });
                });
        });

        self.show_manage_folders = open;

        if let Some(name) = start_rename {
            self.renaming_folder = Some((name.clone(), name));
            self.confirm_delete_folder = None;
            self.manage_folder_error = None;
        }
        if cancel_rename {
            self.renaming_folder = None;
            self.manage_folder_error = None;
        }
        if let Some(name) = start_delete {
            self.confirm_delete_folder = Some(name);
            self.renaming_folder = None;
            self.manage_folder_error = None;
        }
        if cancel_delete {
            self.confirm_delete_folder = None;
        }

        if let Some(act) = action {
            match act {
                FolderAction::Create(raw) => match self.create_folder(&raw) {
                    Ok(()) => {
                        self.manage_new_folder.clear();
                        self.manage_folder_error = None;
                    }
                    Err(e) => self.manage_folder_error = Some(e),
                },
                FolderAction::Move(name, delta) => {
                    self.move_folder(&name, delta);
                    self.manage_folder_error = None;
                }
                FolderAction::Rename(old_name, new_name) => {
                    match self.rename_folder(&old_name, &new_name) {
                        Ok(()) => {
                            self.renaming_folder = None;
                            self.manage_folder_error = None;
                        }
                        Err(e) => self.manage_folder_error = Some(e),
                    }
                }
                FolderAction::Delete(name) => match self.delete_folder(&name) {
                    Ok(_) => {
                        self.confirm_delete_folder = None;
                        self.manage_folder_error = None;
                    }
                    Err(e) => self.manage_folder_error = Some(e),
                },
                FolderAction::ResetOrder => {
                    self.reset_folder_order();
                    self.manage_folder_error = None;
                }
            }
        }
    }

    fn draw_compass_and_scale(&self, painter: &Painter, rect: Rect) {
        let r = 34.0_f32;
        let center = Pos2::new(rect.right() - r - 18.0, rect.bottom() - r - 18.0);
        let bg = Color32::from_rgba_unmultiplied(15, 23, 42, 205);
        let gold = Color32::from_rgba_unmultiplied(212, 175, 55, 220);
        let slate = Color32::from_rgba_unmultiplied(203, 213, 225, 190);
        let red_l = Color32::from_rgb(239, 68, 68);
        let red_d = Color32::from_rgb(153, 27, 27);
        let white = Color32::from_rgb(248, 250, 252);
        let grey = Color32::from_rgb(148, 163, 184);

        painter.circle(center, r, bg, Stroke::new(1.5_f32, gold));
        painter.circle_stroke(
            center,
            r - 5.0,
            Stroke::new(0.8_f32, Color32::from_rgba_unmultiplied(148, 163, 184, 90)),
        );

        let n_tip = Pos2::new(center.x, center.y - 22.0);
        let s_tip = Pos2::new(center.x, center.y + 22.0);
        let e_pt = Pos2::new(center.x + 6.5, center.y);
        let w_pt = Pos2::new(center.x - 6.5, center.y);

        painter.add(egui::Shape::convex_polygon(vec![center, w_pt, n_tip], red_l, Stroke::NONE));
        painter.add(egui::Shape::convex_polygon(vec![center, n_tip, e_pt], red_d, Stroke::NONE));
        painter.add(egui::Shape::convex_polygon(vec![center, e_pt, s_tip], white, Stroke::NONE));
        painter.add(egui::Shape::convex_polygon(vec![center, s_tip, w_pt], grey, Stroke::NONE));
        painter.circle(
            center,
            3.0,
            Color32::from_rgb(250, 204, 21),
            Stroke::new(0.8_f32, Color32::BLACK),
        );

        let f_n = FontId::proportional(10.5);
        let f_s = FontId::proportional(9.0);
        painter.text(Pos2::new(center.x, center.y - r + 7.5), Align2::CENTER_CENTER, "N", f_n, red_l);
        painter.text(Pos2::new(center.x, center.y + r - 7.5), Align2::CENTER_CENTER, "S", f_s.clone(), slate);
        painter.text(Pos2::new(center.x + r - 7.5, center.y), Align2::CENTER_CENTER, "E", f_s.clone(), slate);
        painter.text(Pos2::new(center.x - r + 7.5, center.y), Align2::CENTER_CENTER, "O", f_s, slate);

        let abs_my = self.camera.my + self.dataset.origin_my;
        let lat_rad = 2.0 * (abs_my / MERCATOR_R).exp().atan() - std::f64::consts::FRAC_PI_2;
        let ground_m_per_px = self.camera.meters_per_px() * lat_rad.cos();
        let target_m = ground_m_per_px * 110.0;
        let steps = [
            10.0, 20.0, 25.0, 50.0, 100.0, 200.0, 250.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0,
            20000.0, 50000.0, 100000.0,
        ];
        let mut bar_m = steps[0];
        for &st in &steps {
            if st <= target_m {
                bar_m = st;
            }
        }
        let bar_px = (bar_m / ground_m_per_px).clamp(32.0, 160.0) as f32;
        let bar_label = if bar_m >= 1000.0 {
            format!("{:.0} km", bar_m / 1000.0)
        } else {
            format!("{:.0} m", bar_m)
        };

        let right_x = center.x - r - 14.0;
        let left_x = right_x - bar_px;
        let bar_y = rect.bottom() - 26.0;
        let pill = Rect::from_min_max(
            Pos2::new(left_x - 8.0, bar_y - 18.0),
            Pos2::new(right_x + 8.0, bar_y + 8.0),
        );
        painter.rect_filled(pill, 4.0, Color32::from_rgba_unmultiplied(15, 23, 42, 185));
        painter.line_segment(
            [Pos2::new(left_x, bar_y), Pos2::new(right_x, bar_y)],
            Stroke::new(2.0_f32, white),
        );
        painter.line_segment(
            [Pos2::new(left_x, bar_y - 4.0), Pos2::new(left_x, bar_y + 2.0)],
            Stroke::new(1.8_f32, white),
        );
        painter.line_segment(
            [Pos2::new(right_x, bar_y - 4.0), Pos2::new(right_x, bar_y + 2.0)],
            Stroke::new(1.8_f32, white),
        );
        painter.text(
            Pos2::new(0.5 * (left_x + right_x), bar_y - 9.0),
            Align2::CENTER_CENTER,
            bar_label,
            FontId::proportional(10.5),
            white,
        );
    }

    /// Ventanas independientes del sistema operativo (se pueden mover a otro monitor).
    /// Al cerrar cualquiera con la `×`, vuelve automáticamente a su posición original en el panel izquierdo.
    fn draw_popout_filter_windows(&mut self, ctx: &egui::Context) {
        if self.popout_folders {
            let mut open = self.popout_folders;
            let vp_id = egui::ViewportId::from_hash_of("vp_popout_folders");
            let builder = egui::ViewportBuilder::default()
                .with_title("Carpetas")
                .with_inner_size([300.0, 420.0])
                .with_min_inner_size([200.0, 140.0])
                .with_resizable(true)
                .with_always_on_top();
            ctx.show_viewport_immediate(vp_id, builder, |vp_ctx, _class| {
                if vp_ctx.input(|i| i.viewport().close_requested()) {
                    open = false;
                    return;
                }
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::central_panel(&vp_ctx.style())
                            .inner_margin(egui::Margin::same(10)),
                    )
                    .show(vp_ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("popout_folders_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                self.draw_folder_tree(ui, false);
                            });
                    });
            });
            self.popout_folders = open;
        }

        if self.popout_comunas {
            let mut open = self.popout_comunas;
            let vp_id = egui::ViewportId::from_hash_of("vp_popout_comunas");
            let builder = egui::ViewportBuilder::default()
                .with_title("Comunas")
                .with_inner_size([270.0, 320.0])
                .with_min_inner_size([190.0, 130.0])
                .with_resizable(true)
                .with_always_on_top();
            ctx.show_viewport_immediate(vp_id, builder, |vp_ctx, _class| {
                if vp_ctx.input(|i| i.viewport().close_requested()) {
                    open = false;
                    return;
                }
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::central_panel(&vp_ctx.style())
                            .inner_margin(egui::Margin::same(10)),
                    )
                    .show(vp_ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("popout_comunas_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                self.draw_comunas_panel(ui, false);
                            });
                    });
            });
            self.popout_comunas = open;
        }

        if self.popout_filters {
            let mut open = self.popout_filters;
            let vp_id = egui::ViewportId::from_hash_of("vp_popout_filters");
            let builder = egui::ViewportBuilder::default()
                .with_title("Filtros avanzados")
                .with_inner_size([365.0, 620.0])
                .with_min_inner_size([250.0, 200.0])
                .with_resizable(true)
                .with_always_on_top();
            ctx.show_viewport_immediate(vp_id, builder, |vp_ctx, _class| {
                if vp_ctx.input(|i| i.viewport().close_requested()) {
                    open = false;
                    return;
                }
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::central_panel(&vp_ctx.style())
                            .inner_margin(egui::Margin::same(10)),
                    )
                    .show(vp_ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("popout_filters_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                self.draw_filters_panel(ui, false);
                            });
                    });
            });
            self.popout_filters = open;
        }
    }

    /// Dibuja la ventana flotante redimensionable superior derecha (`RIGHT_TOP`):
    /// - En modo fusión / selección múltiple: Ventana de Fusiones arriba + Resumen Acumulado (Avalúo, Superficie y Destino SII apilados en vivo) debajo.
    /// - Al seleccionar 1 rol: Ficha editable larga y redimensionable con Nombre/Dueño, Carpeta, Comentarios y Links completos.
    fn draw_right_top_inspector(&mut self, ctx: &egui::Context, rect: Rect) {
        let show_stack = self.mode == ToolMode::MergeSelect || self.multi_selected.len() > 1;
        let show_single = !show_stack && self.selected.is_some();
        if !show_stack && !show_single {
            return;
        }
        let default_w = 415.0_f32.min((rect.width() - 32.0).max(300.0));
        let default_h = (rect.height() - 18.0).max(520.0);
        let default_pos = Pos2::new(
            (rect.right() - default_w - 10.0).max(rect.left() + 8.0),
            rect.top() + 8.0,
        );
        let win_title = if show_stack {
            format!("🔗 Fusiones y Acumulado ({} roles)", self.multi_selected.len())
        } else if let Some(idx) = self.selected {
            let p = &self.dataset.props[idx as usize];
            format!("Ficha del Rol · {}-{}", p.manzana, p.predio)
        } else {
            "Ficha del Rol".to_owned()
        };

        let win_frame = egui::Frame::new()
            .fill(Color32::from_rgba_unmultiplied(15, 23, 36, 246))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(56, 72, 98)))
            .corner_radius(egui::CornerRadius::same(9))
            .inner_margin(egui::Margin::same(10));
        let card_frame = egui::Frame::new()
            .fill(Color32::from_rgba_unmultiplied(20, 30, 46, 238))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(51, 65, 85)))
            .corner_radius(egui::CornerRadius::same(7))
            .inner_margin(egui::Margin::same(9));

        let mut win_open = true;
        egui::Window::new(win_title)
            .id(egui::Id::new("right_top_inspector_win"))
            .order(egui::Order::Foreground)
            .resizable(true)
            .movable(true)
            .collapsible(true)
            .open(&mut win_open)
            .default_pos(default_pos)
            .default_size(egui::vec2(default_w, default_h))
            .min_size(egui::vec2(300.0, 220.0))
            .max_size(egui::vec2(
                (rect.width() - 28.0).max(340.0),
                (rect.height() - 12.0).max(300.0),
            ))
            .constrain_to(rect)
            .frame(win_frame)
            .show(ctx, |ui| {
                let avail_w = ui.available_width();
                let avail_h = ui.available_height();
                let content_w = (avail_w - 18.0).max(220.0);
                egui::ScrollArea::vertical()
                    .id_salt("right_top_inspector_scroll")
                    .max_width(avail_w)
                    .max_height(avail_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_max_width(content_w);
                        if show_stack {
                            self.draw_merge_stack_cards(ui, &card_frame, rect);
                        } else if let Some(idx) = self.selected {
                            self.draw_selected_panel(ui, idx, rect);
                        }
                    });
            });

        if !win_open {
            if self.edits_dirty {
                self.save_edits();
            }
            if show_stack {
                self.multi_selected.clear();
                self.merge_draft.open = false;
                self.bulk_draft.open = false;
                self.mode = ToolMode::Browse;
            } else {
                self.selected = None;
                if self.mode == ToolMode::EditShape {
                    self.stop_edit_shape();
                }
            }
        }
    }

    fn draw_stacked_summary_widget(&self, ui: &mut egui::Ui, idxs: &[u32], title: &str) {
        let mut seen_roles: HashSet<String> = HashSet::new();
        let mut sum_area_m2 = 0.0_f32;
        let mut sum_avaluo = 0_u64;
        let mut sum_contrib = 0_u64;
        let mut sum_terreno_sii = 0.0_f64;
        let mut sum_const_m2 = 0.0_f64;
        // dest_char -> (roles_unicos, area_m2, avaluo)
        let mut by_dest: std::collections::BTreeMap<char, (usize, f32, u64)> =
            std::collections::BTreeMap::new();

        for &idx in idxs {
            let p = &self.dataset.props[idx as usize];
            let rol_c = self.dataset.rol_completo(p);
            let area = self.prop_bbox_and_area(idx).1;
            let dest_ch = self.dataset.destino_char(p);
            sum_area_m2 += area;
            let is_new = seen_roles.insert(rol_c);
            let e = by_dest.entry(dest_ch).or_insert((0, 0.0, 0));
            e.1 += area;
            if is_new {
                sum_avaluo = sum_avaluo.saturating_add(p.avaluo);
                e.0 += 1;
                e.2 = e.2.saturating_add(p.avaluo);
                if self.catastro_filter_idx.loaded {
                    if let Some(cm) = self.catastro_filter_idx.get(idx) {
                        sum_contrib = sum_contrib.saturating_add(cm.contrib_semestral);
                        sum_terreno_sii += cm.terreno_sii_m2 as f64;
                        sum_const_m2 += cm.const_m2 as f64;
                    }
                }
            }
        }

        ui.label(
            RichText::new(format!("{title} ({} roles únicos · {} polígonos)", seen_roles.len(), idxs.len()))
                .small()
                .strong()
                .color(Color32::from_rgb(52, 211, 153)),
        );
        ui.add_space(4.0);

        // KPI Cards side-by-side
        ui.columns(2, |cols| {
            egui::Frame::new()
                .fill(Color32::from_rgb(24, 34, 52))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(&mut cols[0], |ui| {
                    ui.label(RichText::new("Avalúo Total").small().weak());
                    ui.label(
                        RichText::new(formatear_clp(sum_avaluo))
                            .size(15.0)
                            .strong()
                            .color(Color32::from_rgb(250, 204, 21)),
                    );
                    if sum_contrib > 0 {
                        ui.label(
                            RichText::new(format!("Contrib.: {}/sem", formatear_clp(sum_contrib)))
                                .small()
                                .weak(),
                        );
                    }
                });
            egui::Frame::new()
                .fill(Color32::from_rgb(24, 34, 52))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(&mut cols[1], |ui| {
                    ui.label(RichText::new("Superficie Total").small().weak());
                    ui.label(
                        RichText::new(formatear_area(sum_area_m2))
                            .size(15.0)
                            .strong()
                            .color(Color32::from_rgb(56, 189, 248)),
                    );
                    if sum_const_m2 > 0.0 || sum_terreno_sii > 0.0 {
                        ui.label(
                            RichText::new(format!("Constr.: {:.0} m²", sum_const_m2))
                                .small()
                                .weak(),
                        );
                    }
                });
        });

        // Desglose apilado por Destino SII con barra proporcional
        if !by_dest.is_empty() {
            ui.add_space(6.0);
            ui.label(RichText::new("Desglose por Destino SII").small().strong());
            let mut dest_rows: Vec<(char, usize, f32, u64)> = by_dest
                .into_iter()
                .map(|(ch, (cnt, ar, av))| (ch, cnt, ar, av))
                .collect();
            dest_rows.sort_by(|a, b| b.2.total_cmp(&a.2));

            let dest_colors = [
                Color32::from_rgb(34, 197, 94),
                Color32::from_rgb(56, 189, 248),
                Color32::from_rgb(250, 204, 21),
                Color32::from_rgb(168, 85, 247),
                Color32::from_rgb(249, 115, 22),
                Color32::from_rgb(244, 63, 94),
            ];

            let bar_w = (ui.available_width() - 4.0).max(100.0);
            let (bar_rect, _) = ui.allocate_exact_size(egui::vec2(bar_w, 8.0), Sense::hover());
            let total_ar = sum_area_m2.max(1.0);
            let mut cur_x = bar_rect.left();
            for (di, &(_, _, ar, _)) in dest_rows.iter().enumerate() {
                let seg_w = bar_w * (ar / total_ar);
                if seg_w >= 0.5 {
                    let sr = Rect::from_min_max(
                        Pos2::new(cur_x, bar_rect.top()),
                        Pos2::new((cur_x + seg_w).min(bar_rect.right()), bar_rect.bottom()),
                    );
                    ui.painter().rect_filled(sr, 2.0, dest_colors[di % dest_colors.len()]);
                    cur_x += seg_w;
                }
            }
            ui.add_space(3.0);
            for (di, (ch, cnt, ar, av)) in dest_rows.iter().enumerate() {
                let pct = (ar / total_ar) * 100.0;
                ui.horizontal(|ui| {
                    let (sw, _) = ui.allocate_exact_size(egui::vec2(9.0, 9.0), Sense::hover());
                    ui.painter().rect_filled(sw, 2.0, dest_colors[di % dest_colors.len()]);
                    ui.label(
                        RichText::new(format!(
                            "{} ({cnt}) · {:.1}% · {}",
                            destino_nombre(*ch),
                            pct,
                            formatear_clp(*av)
                        ))
                        .small(),
                    );
                });
            }
        }
    }

    fn draw_merge_stack_cards(
        &mut self,
        ui: &mut egui::Ui,
        card_frame: &egui::Frame,
        map_rect: Rect,
    ) {
        // 1. Ventana de Fusiones ARRIBA
        card_frame.show(ui, |ui| {
            ui.label(
                RichText::new(format!(
                    "🔗 Fusión / Selección múltiple ({} roles)",
                    self.multi_selected.len()
                ))
                .size(14.5)
                .strong()
                .color(Color32::from_rgb(56, 189, 248)),
            );
            ui.label(
                RichText::new("Haz clic (o Shift+Clic) en predios del mapa para ir sumándolos.")
                    .small()
                    .weak(),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if !self.multi_selected.is_empty() && ui.button("Fusionar roles").clicked() {
                    self.open_merge_editor();
                }
                if !self.multi_selected.is_empty() && ui.button("Editar en lote").clicked() {
                    self.open_bulk_editor();
                }
                if self.multi_selected.len() > 1
                    && ui
                        .button("Catastro (D)")
                        .on_hover_text("Ver detalle consolidado 2018–2026")
                        .clicked()
                {
                    self.catastro_popup.open = true;
                }
                if !self.multi_selected.is_empty() {
                    let (mut mn_x, mut mn_y, mut mx_x, mut mx_y) =
                        (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
                    for &sidx in &self.multi_selected {
                        let bb = self.prop_bbox_and_area(sidx).0;
                        mn_x = mn_x.min(bb.0);
                        mn_y = mn_y.min(bb.1);
                        mx_x = mx_x.max(bb.2);
                        mx_y = mx_y.max(bb.3);
                    }
                    if mn_x.is_finite() {
                        let (gmap_lon, gmap_lat) = mercator_to_lonlat(
                            0.5 * (mn_x as f64 + mx_x as f64) + self.dataset.origin_mx,
                            0.5 * (mn_y as f64 + mx_y as f64) + self.dataset.origin_my,
                        );
                        if ui
                            .button("📍 Google Maps ↗")
                            .on_hover_text(format!(
                                "Abrir ubicación ({gmap_lat:.6}, {gmap_lon:.6}) en Google Maps"
                            ))
                            .clicked()
                        {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(format!(
                                "https://www.google.com/maps/search/?api=1&query={gmap_lat:.6},{gmap_lon:.6}"
                            )));
                        }
                    }
                }
                if ui.button("Limpiar").clicked() {
                    self.multi_selected.clear();
                    self.merge_draft.open = false;
                    self.bulk_draft.open = false;
                    self.mode = ToolMode::Browse;
                }
            });
            if self.bulk_draft.open && !self.multi_selected.is_empty() {
                ui.add_space(6.0);
                self.draw_bulk_editor(ui);
            }
            if self.merge_draft.open && !self.multi_selected.is_empty() {
                ui.add_space(6.0);
                self.draw_merge_editor(ui);
            }
        });

        // 2. Justo DEBAJO en la misma ventana derecha: Resumen Acumulado (Avalúos y Destinos apilados)
        if !self.multi_selected.is_empty() {
            ui.add_space(8.0);
            let mut remove_idx: Option<u32> = None;
            let mut focus_idx: Option<u32> = None;
            let sel_copy = self.multi_selected.clone();
            card_frame.show(ui, |ui| {
                self.draw_stacked_summary_widget(ui, &sel_copy, "Acumulado en vivo");
                ui.add_space(6.0);
                ui.separator();
                ui.label(RichText::new("Predios incluidos:").small().strong());
                egui::ScrollArea::vertical()
                    .id_salt("merge_items_scroll")
                    .max_height(155.0)
                    .show(ui, |ui| {
                        for &idx in &sel_copy {
                            let p = &self.dataset.props[idx as usize];
                            let area = self.prop_bbox_and_area(idx).1;
                            ui.horizontal(|ui| {
                                if ui.small_button("×").on_hover_text("Quitar de la selección").clicked() {
                                    remove_idx = Some(idx);
                                }
                                let lbl = format!(
                                    "{}-{} · {} · {} · {}",
                                    p.manzana,
                                    p.predio,
                                    destino_nombre(self.dataset.destino_char(p)),
                                    formatear_area(area),
                                    formatear_clp(p.avaluo)
                                );
                                if ui.selectable_label(false, RichText::new(lbl).small()).clicked() {
                                    focus_idx = Some(idx);
                                }
                            });
                        }
                    });
            });
            if let Some(ri) = remove_idx {
                self.multi_selected.retain(|&x| x != ri);
            }
            if let Some(fi) = focus_idx {
                self.focus_property(fi, map_rect);
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context, rect: Rect) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let mut do_undo = false;
        let mut do_escape_edit = false;
        ctx.input(|i| {
            if (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(Key::Z) {
                do_undo = true;
                return;
            }
            if i.key_pressed(Key::Escape) {
                if self.setup.open && !self.setup.is_first_run {
                    self.setup.open = false;
                } else if self.catastro_popup.open {
                    self.catastro_popup.open = false;
                } else if self.calc.open {
                    self.calc.open = false;
                } else if self.mode == ToolMode::EditShape {
                    do_escape_edit = true;
                } else if self.mode == ToolMode::Ruler {
                    self.ruler_pts.clear();
                    self.ruler_dragging = None;
                    self.mode = ToolMode::Browse;
                } else if self.mode == ToolMode::MergeSelect {
                    self.mode = ToolMode::Browse;
                } else {
                    self.selected = None;
                }
            }
            if i.key_pressed(Key::V) {
                self.hide_all_polygons = !self.hide_all_polygons;
            }
            if i.key_pressed(Key::D) {
                if self.selected.is_some() || self.catastro_popup.open {
                    self.catastro_popup.open = !self.catastro_popup.open;
                }
            }
            if i.key_pressed(Key::K) {
                self.calc.open = !self.calc.open;
            }
            if i.key_pressed(Key::F) {
                self.fit_all(rect);
            }
            if i.key_pressed(Key::C) {
                if let Some(idx) = self.selected {
                    self.focus_property(idx, rect);
                }
            }
            if i.key_pressed(Key::H) {
                self.show_sidebar = !self.show_sidebar;
            }
            if i.key_pressed(Key::M) {
                self.mode = if self.mode == ToolMode::Ruler {
                    ToolMode::Browse
                } else {
                    ToolMode::Ruler
                };
            }
            if i.key_pressed(Key::G) {
                if self.mode == ToolMode::MergeSelect {
                    self.mode = ToolMode::Browse;
                } else {
                    self.mode = ToolMode::MergeSelect;
                    if self.multi_selected.is_empty() {
                        if let Some(s) = self.selected {
                            self.multi_selected.push(s);
                        }
                    }
                }
            }
            if i.key_pressed(Key::E) {
                if self.mode == ToolMode::EditShape {
                    do_escape_edit = true;
                } else if let Some(idx) = self.selected {
                    self.start_edit_shape(idx);
                }
            }
        });
        if do_escape_edit {
            self.stop_edit_shape();
        }
        if do_undo {
            self.perform_undo();
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn emit_fill(
    dataset: &Dataset,
    p: &data::Property,
    custom_geom: Option<&edits::GeomEdit>,
    fc: Color32,
    cam_x: f32,
    cam_y: f32,
    ppm: f32,
    scr_cx: f32,
    scr_cy: f32,
    tri_cache: &mut HashMap<u32, TriIndices>,
    tri_coords: &mut Vec<f64>,
    tri_holes: &mut Vec<usize>,
    fill_batch: &mut MeshBatch,
) {
    if let Some(ge) = custom_geom {
        let tris = triangulate_slice(&ge.ring_merc, tri_coords);
        if tris.is_empty() {
            return;
        }
        fill_batch.ensure_capacity(ge.ring_merc.len());
        let mesh = fill_batch.mesh_mut();
        let base_v = mesh.vertices.len() as u32;
        for v in &ge.ring_merc {
            mesh.vertices.push(egui::epaint::Vertex {
                pos: Pos2::new(scr_cx + (v[0] - cam_x) * ppm, scr_cy - (v[1] - cam_y) * ppm),
                uv: Pos2::ZERO,
                color: fc,
            });
        }
        for tri in tris.chunks_exact(3) {
            mesh.indices.extend_from_slice(&[
                base_v + tri[0],
                base_v + tri[1],
                base_v + tri[2],
            ]);
        }
        return;
    }

    let ps = p.poly_start as usize;
    let pe = ps + p.poly_count as usize;
    for part_offset in ps..pe {
        let part = &dataset.polys[part_offset];
        let indices = tri_cache
            .entry(part_offset as u32)
            .or_insert_with(|| triangulate_part(dataset, part, tri_coords, tri_holes));
        if indices.is_empty() {
            continue;
        }
        let rs = part.ring_start as usize;
        let re = rs + part.ring_count as usize;
        let total_v: usize = dataset.rings[rs..re]
            .iter()
            .map(|r| r.vert_count as usize)
            .sum();
        if total_v < 3 {
            continue;
        }
        fill_batch.ensure_capacity(total_v);
        let mesh = fill_batch.mesh_mut();
        let base_v = mesh.vertices.len() as u32;
        for ring in &dataset.rings[rs..re] {
            for v in dataset.ring_verts(ring) {
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: Pos2::new(scr_cx + (v[0] - cam_x) * ppm, scr_cy - (v[1] - cam_y) * ppm),
                    uv: Pos2::ZERO,
                    color: fc,
                });
            }
        }
        let max_idx = total_v as u32;
        match indices {
            TriIndices::U16(v16) => {
                for tri in v16.chunks_exact(3) {
                    let (a, b, c) = (tri[0] as u32, tri[1] as u32, tri[2] as u32);
                    if a < max_idx && b < max_idx && c < max_idx {
                        mesh.indices
                            .extend_from_slice(&[base_v + a, base_v + b, base_v + c]);
                    }
                }
            }
            TriIndices::U32(v32) => {
                for tri in v32.chunks_exact(3) {
                    if tri[0] < max_idx && tri[1] < max_idx && tri[2] < max_idx {
                        mesh.indices.extend_from_slice(&[
                            base_v + tri[0],
                            base_v + tri[1],
                            base_v + tri[2],
                        ]);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn emit_outline(
    dataset: &Dataset,
    p: &data::Property,
    custom_geom: Option<&edits::GeomEdit>,
    col: Color32,
    half_w: f32,
    clip_rect: Rect,
    cam_x: f32,
    cam_y: f32,
    ppm: f32,
    scr_cx: f32,
    scr_cy: f32,
    screen_pts_buf: &mut Vec<Pos2>,
    target: &mut MeshBatch,
) {
    if let Some(ge) = custom_geom {
        decimate_ring(&ge.ring_merc, cam_x, cam_y, ppm, scr_cx, scr_cy, screen_pts_buf);
        target.add_clipped_ring(screen_pts_buf, clip_rect, half_w, col);
        return;
    }
    let ps = p.poly_start as usize;
    let pe = ps + p.poly_count as usize;
    for part in &dataset.polys[ps..pe] {
        let rs = part.ring_start as usize;
        let re = rs + part.ring_count as usize;
        for ring in &dataset.rings[rs..re] {
            let verts = dataset.ring_verts(ring);
            decimate_ring(verts, cam_x, cam_y, ppm, scr_cx, scr_cy, screen_pts_buf);
            target.add_clipped_ring(screen_pts_buf, clip_rect, half_w, col);
        }
    }
}

#[inline(always)]
fn decimate_ring(
    verts: &[[f32; 2]],
    cam_x: f32,
    cam_y: f32,
    ppm: f32,
    scr_cx: f32,
    scr_cy: f32,
    out: &mut Vec<Pos2>,
) {
    out.clear();
    if verts.len() < 3 {
        return;
    }
    // Tolerancia adaptativa por escala: nítido (< 0.45 px) al acercar, ultra-compacto al alejar
    let (step_px, col_eps_sq) = if ppm < 0.06 {
        (1.7_f32, 0.72_f32)
    } else {
        (1.05_f32, 0.2025_f32)
    };
    let mut last_x = f32::NAN;
    let mut last_y = f32::NAN;
    for v in verts {
        let px = scr_cx + (v[0] - cam_x) * ppm;
        let py = scr_cy - (v[1] - cam_y) * ppm;
        if (px - last_x).abs() < step_px && (py - last_y).abs() < step_px {
            continue;
        }
        // Decimación colineal O(1) en espacio de pantalla (sin sqrt ni divisiones)
        let len = out.len();
        if len >= 2 {
            let a = out[len - 2];
            let b = out[len - 1];
            let abx = b.x - a.x;
            let aby = b.y - a.y;
            let bcx = px - b.x;
            let bcy = py - b.y;
            if abx * bcx + aby * bcy > 0.0 {
                let acx = px - a.x;
                let acy = py - a.y;
                let cross = acx * aby - acy * abx;
                if cross * cross <= col_eps_sq * (acx * acx + acy * acy) {
                    out[len - 1] = Pos2::new(px, py);
                    last_x = px;
                    last_y = py;
                    continue;
                }
            }
        }
        out.push(Pos2::new(px, py));
        last_x = px;
        last_y = py;
    }
    if out.len() >= 2 && out[0].distance_sq(out[out.len() - 1]) < 0.25 {
        out.pop();
    }
}

/// Fast-path analítico de triangulación para polígonos simples convexos sin huecos (3..48 vértices).
/// Tolera vértices colineales sobre cercos/calles (muy comunes en SII) y evita construir listas en `earcutr`.
#[inline]
fn try_fast_convex_triangulate(verts: &[[f32; 2]]) -> Option<Vec<u16>> {
    let mut n = verts.len();
    if n > 3
        && (verts[0][0] - verts[n - 1][0]).abs() < 1e-4
        && (verts[0][1] - verts[n - 1][1]).abs() < 1e-4
    {
        n -= 1;
    }
    if n < 3 || n > 48 {
        return None;
    }
    if n == 3 {
        return Some(vec![0, 1, 2]);
    }

    // Verificar signo uniforme de productos cruzados (tolerando vértices colineales en deslindes SII)
    // y monotonicidad en X (descarta estrellas/auto-intersecciones).
    let mut sign = 0i8;
    let mut prev_dx_dir = 0i8;
    let mut x_flips = 0u8;

    for i in 0..n {
        let a = verts[i];
        let b = verts[(i + 1) % n];
        let c = verts[(i + 2) % n];
        let e1x = b[0] - a[0];
        let e1y = b[1] - a[1];
        let e2x = c[0] - b[0];
        let e2y = c[1] - b[1];
        let cross = e1x * e2y - e1y * e2x;
        if !cross.is_finite() {
            return None;
        }
        // Tolerancia colineal relativa al tamaño de las aristas
        let scale = (e1x * e1x + e1y * e1y).max(e2x * e2x + e2y * e2y) * 1e-5;
        if cross.abs() > scale {
            let s = if cross > 0.0 { 1i8 } else { -1i8 };
            if sign == 0 {
                sign = s;
            } else if s != sign {
                return None;
            }
        }
        if n > 4 {
            let dx_dir = if e1x > 1e-4 {
                1i8
            } else if e1x < -1e-4 {
                -1i8
            } else {
                0i8
            };
            if dx_dir != 0 {
                if prev_dx_dir != 0 && dx_dir != prev_dx_dir {
                    x_flips += 1;
                    if x_flips > 2 {
                        return None;
                    }
                }
                prev_dx_dir = dx_dir;
            }
        }
    }
    if sign == 0 {
        return None;
    }

    if n == 4 {
        let d02 = (verts[2][0] - verts[0][0]).powi(2) + (verts[2][1] - verts[0][1]).powi(2);
        let d13 = (verts[3][0] - verts[1][0]).powi(2) + (verts[3][1] - verts[1][1]).powi(2);
        return if d02 <= d13 {
            Some(vec![0, 1, 2, 0, 2, 3])
        } else {
            Some(vec![0, 1, 3, 1, 2, 3])
        };
    }

    let mut first_dx_dir = 0i8;
    for i in 0..n {
        let dx = verts[(i + 1) % n][0] - verts[i][0];
        if dx.abs() > 1e-4 {
            first_dx_dir = if dx > 0.0 { 1 } else { -1 };
            break;
        }
    }
    if prev_dx_dir != 0 && first_dx_dir != 0 && prev_dx_dir != first_dx_dir {
        x_flips += 1;
    }
    if x_flips > 2 {
        return None;
    }

    let mut tris = Vec::with_capacity((n - 2) * 3);
    for i in 1..(n - 1) {
        tris.push(0u16);
        tris.push(i as u16);
        tris.push((i + 1) as u16);
    }
    Some(tris)
}

fn triangulate_part(
    ds: &Dataset,
    part: &PolyPart,
    coords: &mut Vec<f64>,
    holes: &mut Vec<usize>,
) -> TriIndices {
    let rs = part.ring_start as usize;
    let re = rs + part.ring_count as usize;
    if re == rs + 1 {
        let verts = ds.ring_verts(&ds.rings[rs]);
        if let Some(fast) = try_fast_convex_triangulate(verts) {
            return TriIndices::U16(fast);
        }
    }

    coords.clear();
    holes.clear();

    for (r_idx, ring) in ds.rings[rs..re].iter().enumerate() {
        let verts = ds.ring_verts(ring);
        if verts.len() < 3 {
            continue;
        }
        if r_idx > 0 {
            holes.push(coords.len() / 2);
        }
        for v in verts {
            coords.push(v[0] as f64);
            coords.push(v[1] as f64);
        }
    }

    let n_verts = coords.len() / 2;
    if n_verts < 3 {
        return TriIndices::U16(Vec::new());
    }
    match earcutr::earcut(coords, holes, 2) {
        Ok(indices) => {
            if n_verts <= u16::MAX as usize {
                TriIndices::U16(indices.into_iter().map(|i| i as u16).collect())
            } else {
                TriIndices::U32(indices.into_iter().map(|i| i as u32).collect())
            }
        }
        Err(_) => TriIndices::U16(Vec::new()),
    }
}

fn triangulate_slice(verts: &[[f32; 2]], coords: &mut Vec<f64>) -> Vec<u32> {
    if verts.len() < 3 {
        return Vec::new();
    }
    if let Some(fast) = try_fast_convex_triangulate(verts) {
        return fast.into_iter().map(|i| i as u32).collect();
    }
    coords.clear();
    coords.reserve(verts.len() * 2);
    for v in verts {
        coords.push(v[0] as f64);
        coords.push(v[1] as f64);
    }
    earcutr::earcut(coords, &[], 2)
        .map(|indices| indices.into_iter().map(|i| i as u32).collect())
        .unwrap_or_default()
}

impl eframe::App for VisorApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let t0 = Instant::now();
        // Liberar el file handle de catastro.bin antes de que el ETL lo reemplace en Windows
        if self.setup.take_release_catastro_handle() {
            self.catastro = CatastroStore::empty();
            self.catastro_idx_rx = None;
        }
        // Recoger índice de catastro si ya terminó de construirse en segundo plano
        if let Some(ref rx) = self.catastro_idx_rx {
            if let Ok((c_idx, s_idx)) = rx.try_recv() {
                self.catastro_filter_idx = c_idx;
                self.siblings = s_idx;
                self.catastro_idx_rx = None;
                self.recompute_filtered_match_count();
                self.scene_cache.invalidate();
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(80));
            }
        }
        if let Some(ref rx) = self.vicana_rx {
            if let Ok((q_idx, res)) = rx.try_recv() {
                self.vicana_rx = None;
                self.vicana_loading = None;
                match res {
                    Ok(info) => {
                        let cname_opt = info.company_name.clone();
                        let rd_opt = (!info.rut_dv.is_empty()).then(|| info.rut_dv.clone());
                        self.vicana_cache.insert(q_idx, info);
                        self.vicana_msg = None;
                        if let Some(cname) = cname_opt {
                            self.apply_company_name_to_role(q_idx, &cname, rd_opt.as_deref(), false);
                        } else if let Some(rd) = rd_opt.as_deref() {
                            self.assign_conocidos_if_rut_known(q_idx, rd);
                        }
                        self.rebuild_rut_property_index();
                    }
                    Err(e) => {
                        self.vicana_msg = Some(format!("⚠ {e}"));
                    }
                }
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(60));
            }
        }
        let mut batch_items: Vec<(u32, VicanaRolInfo)> = Vec::new();
        if let Some(ref rx) = self.vicana_batch_rx {
            while let Ok(item) = rx.try_recv() {
                batch_items.push(item);
            }
        }
        if !batch_items.is_empty() {
            let conocidos_idx = self.build_conocidos_index();
            let mut pushed_undo = false;
            for (pidx, info) in batch_items {
                let cname_opt = info.company_name.clone();
                let rd_opt = (!info.rut_dv.is_empty()).then(|| info.rut_dv.clone());
                self.index_single_rut_link(&info);
                self.vicana_cache.insert(pidx, info);
                if let Some(cname) = cname_opt {
                    self.apply_company_name_to_role_inner(
                        pidx,
                        &cname,
                        rd_opt.as_deref(),
                        false,
                        Some(&conocidos_idx),
                        &mut pushed_undo,
                        true,
                    );
                } else if let Some(rd) = rd_opt.as_deref() {
                    self.assign_conocidos_if_rut_known_inner(
                        pidx,
                        rd,
                        Some(&conocidos_idx),
                        &mut pushed_undo,
                        true,
                    );
                }
            }
            if pushed_undo {
                self.rebuild_render_index();
                self.mark_dirty();
                self.save_edits();
            }
            ctx.request_repaint();
        }
        if !self.setup.running && self.vicana_batch_rx.is_some() {
            self.vicana_batch_rx = None;
            self.refresh_setup_folder_choices();
        }
        if let Some(ref rx) = self.vicana_pdf_rx {
            if let Ok(res) = rx.try_recv() {
                self.vicana_pdf_rx = None;
                match res {
                    Ok(pdf_path) => {
                        self.vicana_msg = Some(format!("✓ PDF guardado: {}", pdf_path.file_name().unwrap_or_default().to_string_lossy()));
                        AppPaths::open_url(&pdf_path.to_string_lossy());
                    }
                    Err(e) => {
                        self.vicana_msg = Some(format!("⚠ {e}"));
                    }
                }
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(60));
            }
        }
        let setup_reload = self.setup.poll(ctx);
        if self.setup.take_batch_rut_match() {
            self.run_batch_rut_match();
        }
        if let Some(folder_name) = self.setup.take_batch_vicana_folder() {
            self.start_batch_vicana_for_folder(&folder_name);
        }
        if let Some(csv_path) = self.setup.take_csv_rut_import() {
            let emp_db = self.paths.empresas_db_path();
            let emp_opt = emp_db.exists().then_some(emp_db.as_path());
            match sii_vicana::import_rut_csv(&self.paths.vicana_db_path(), emp_opt, &csv_path) {
                Ok((imp, enr)) => {
                    self.rebuild_rut_property_index();
                    let msg = format!("✓ CSV importado: {imp} roles con RUT ({enr} cruzados con razón social de empresa).");
                    self.setup.logs.push(msg.clone());
                    self.status_msg = Some(msg);
                }
                Err(e) => {
                    self.setup.last_error = Some(e);
                }
            }
        }
        if self.setup.take_empresas_reload() {
            self.portal_empresas.reload_if_loaded();
        }
        if self.setup.take_reload_extras() {
            self.suelos = SoilStore::load_sharded(&self.paths.comunas_dir(), &self.dataset);
            self.clima = ClimaStore::load(&self.paths.clima_bin_path());
            self.clima_prop_cache = self.clima.build_prop_filter_cache(&self.dataset, &self.terreno);
            self.sync_palette_and_masks();
        }
        if self.setup.take_download_suelos() && !self.setup.running {
            let active = data::load_active_comunas(&self.paths.active_comunas_json())
                .unwrap_or_else(|| {
                    self.dataset
                        .comunas
                        .iter()
                        .map(|c| data::ActiveComunaEntry {
                            key: format!("{}", c.code),
                            code: c.code,
                            name: c.name.clone(),
                            num_props: 0,
                        })
                        .collect()
                });
            if active.is_empty() {
                self.setup.last_error = Some("No hay comunas cargadas para descargar Suelos CIREN.".into());
            } else {
                self.setup.running = true;
                self.setup.last_error = None;
                self.setup.logs.clear();
                self.setup.progress_frac = 0.03;
                self.setup.progress_label = "Suelos CIREN: iniciando...".into();
                self.setup.cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let cancel = std::sync::Arc::clone(&self.setup.cancel_flag);
                let (tx, rx) = std::sync::mpsc::channel();
                self.setup.rx = Some(rx);
                let com_dir = self.paths.comunas_dir();
                let cache_dir = self.paths.suelos_http_cache_dir();
                let force = self.setup.force_redownload;
                std::thread::spawn(move || {
                    match suelos::build_soil_shards(&com_dir, &cache_dir, &active, force, &cancel, &tx) {
                        Ok(n) => {
                            let _ = tx.send(etl_sii::EtlProgress::Done {
                                ok: true,
                                message: format!("Suelos CIREN listos ({n} comuna(s) actualizada(s))."),
                                roles_updated: false,
                                catastro_updated: false,
                                entorno_updated: true,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(etl_sii::EtlProgress::Done {
                                ok: false,
                                message: format!("No se pudieron actualizar los Suelos CIREN: {e}"),
                                roles_updated: false,
                                catastro_updated: false,
                                entorno_updated: false,
                            });
                        }
                    }
                });
            }
        }
        if self.setup.take_download_clima() && !self.setup.running {
            let active = data::load_active_comunas(&self.paths.active_comunas_json())
                .unwrap_or_else(|| {
                    self.dataset
                        .comunas
                        .iter()
                        .map(|c| data::ActiveComunaEntry {
                            key: format!("{}", c.code),
                            code: c.code,
                            name: c.name.clone(),
                            num_props: 0,
                        })
                        .collect()
                });
            if active.is_empty() {
                self.setup.last_error = Some("No hay comunas cargadas para descargar datos de Clima.".into());
            } else {
                self.setup.running = true;
                self.setup.last_error = None;
                self.setup.logs.clear();
                self.setup.progress_frac = 0.03;
                self.setup.progress_label = "Horas Frío y Heladas: iniciando...".into();
                self.setup.cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let cancel = std::sync::Arc::clone(&self.setup.cancel_flag);
                let (tx, rx) = std::sync::mpsc::channel();
                self.setup.rx = Some(rx);
                let clima_bin = self.paths.clima_bin_path();
                let com_dir = self.paths.comunas_dir();
                let cache_dir = self.paths.clima_tmp_cache_dir();
                let force = self.setup.force_redownload;
                std::thread::spawn(move || {
                    match clima::download_climate_for_comunas(&clima_bin, &com_dir, &cache_dir, &active, force, &cancel, &tx) {
                        Ok((f, s)) => {
                            let _ = tx.send(etl_sii::EtlProgress::Done {
                                ok: true,
                                message: format!("Clima agrícola listo ({f} comuna(s) nueva(s), {s} al día)."),
                                roles_updated: false,
                                catastro_updated: false,
                                entorno_updated: true,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(etl_sii::EtlProgress::Done {
                                ok: false,
                                message: format!("No se pudo descargar el Clima agrícola: {e}"),
                                roles_updated: false,
                                catastro_updated: false,
                                entorno_updated: false,
                            });
                        }
                    }
                });
            }
        }
        if setup_reload && self.setup.pending_reload {
            self.setup.pending_reload = false;
            self.reload_datasets_from_disk(ctx);
        } else if !self.setup.running && !self.catastro.is_loaded() {
            if let Some(active) = data::load_active_comunas(&self.paths.active_comunas_json()) {
                let c = CatastroStore::open_sharded(&self.paths.comunas_dir(), &active);
                if c.is_loaded() {
                    self.catastro = c;
                }
            } else if self.paths.catastro_bin().exists() {
                if let Ok(c) = CatastroStore::open(&self.paths.catastro_bin()) {
                    self.catastro = c;
                }
            }
        }
        if self.setup.open {
            self.setup.draw(ctx, &self.paths);
            return;
        }
        self.tiles.next_frame();

        self.draw_top_toolbar(ctx);
        let last_map_rect = self.last_map_rect;
        if self.show_sidebar {
            self.draw_sidebar(ctx, last_map_rect);
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::from_rgb(18, 24, 32)))
            .show(ctx, |ui| {
                let (rect, response) =
                    ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
                self.last_map_rect = rect;

                if self.needs_initial_fit {
                    self.fit_all(rect);
                    self.needs_initial_fit = false;
                }

                self.handle_shortcuts(ctx, rect);

                let pointer_on_edit_handle = if self.mode == ToolMode::EditShape {
                    if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                        let spts: Vec<Pos2> = self
                            .editing_ring
                            .iter()
                            .map(|v| self.camera.world_to_screen(v[0] as f64, v[1] as f64, rect))
                            .collect();
                        let on_v = spts.iter().any(|sp| sp.distance(pos) <= 10.0);
                        let on_m = (0..spts.len()).any(|i| {
                            let j = (i + 1) % spts.len();
                            let mid = Pos2::new(
                                0.5 * (spts[i].x + spts[j].x),
                                0.5 * (spts[i].y + spts[j].y),
                            );
                            spts[i].distance(spts[j]) >= 28.0 && mid.distance(pos) <= 8.5
                        });
                        on_v || on_m
                    } else {
                        false
                    }
                } else {
                    false
                };

                let ruler_hover_idx = if self.mode == ToolMode::Ruler {
                    if let Some(pos) = ui.input(|i| i.pointer.hover_pos().or(i.pointer.interact_pos())) {
                        self.ruler_pts.iter().position(|v| {
                            self.camera
                                .world_to_screen(v[0] as f64, v[1] as f64, rect)
                                .distance(pos)
                                <= 10.5
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                if self.mode == ToolMode::Ruler {
                    if self.ruler_dragging.is_some() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    } else if ruler_hover_idx.is_some() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                    }
                }

                let mut camera_moved = false;
                if response.drag_started() {
                    self.drag_distance = 0.0;
                }
                if response.dragged()
                    && self.dragging_vertex.is_none()
                    && self.ruler_dragging.is_none()
                    && !pointer_on_edit_handle
                    && ruler_hover_idx.is_none()
                {
                    let delta = response.drag_delta();
                    if delta.x != 0.0 || delta.y != 0.0 {
                        self.drag_distance += delta.length();
                        let mpp = self.camera.meters_per_px();
                        self.camera.mx -= delta.x as f64 * mpp;
                        self.camera.my += delta.y as f64 * mpp;
                        self.camera.clamp_to_chile(self.dataset.origin_mx, self.dataset.origin_my);
                        camera_moved = true;
                    }
                }

                let pointer_over_overlay = ctx.is_pointer_over_area()
                    && !ctx
                        .layer_id_at(
                            ui.input(|i| i.pointer.hover_pos().unwrap_or(Pos2::new(-9999.0, -9999.0))),
                        )
                        .map_or(true, |l| l.order == egui::Order::Background);

                if response.hovered() && !pointer_over_overlay {
                    let scroll = ui.input(|i| i.smooth_scroll_delta.y);
                    if scroll.abs() > 0.01 {
                        if let Some(pointer) = ui.input(|i| i.pointer.hover_pos()) {
                            let (wx, wy) = self.camera.screen_to_world(pointer, rect);
                            self.camera.zoom =
                                (self.camera.zoom + scroll as f64 * 0.0045).clamp(5.0, 20.5);
                            let (wx2, wy2) = self.camera.screen_to_world(pointer, rect);
                            self.camera.mx += wx - wx2;
                            self.camera.my += wy - wy2;
                            self.camera.clamp_to_chile(self.dataset.origin_mx, self.dataset.origin_my);
                            camera_moved = true;
                        }
                    }
                }

                // Solo ejecutar pick_visible_property cuando el cursor o la cámara realmente se movieron
                if let Some(pointer) = response.hover_pos() {
                    let pos_changed =
                        camera_moved || self.last_hover_pos.map_or(true, |lp| lp.distance_sq(pointer) > 0.25);
                    if pos_changed {
                        self.last_hover_pos = Some(pointer);
                        let (wx, wy) = self.camera.screen_to_world(pointer, rect);
                        let (lon, lat) = mercator_to_lonlat(
                            wx + self.dataset.origin_mx,
                            wy + self.dataset.origin_my,
                        );
                        self.cursor_latlon = Some((lat, lon));
                        self.hovered = if self.mode == ToolMode::Browse
                            || self.mode == ToolMode::MergeSelect
                        {
                            self.pick_visible_property(wx as f32, wy as f32)
                        } else {
                            None
                        };
                    }
                } else {
                    self.hovered = None;
                    self.last_hover_pos = None;
                }

                // Detección confiable de 1 clic (<= 6 px) SIN zoom automático y SIN bloquear el paneo.
                let (prim_pressed, prim_released, interact_pos, multi_mod_held) = ui.input(|i| {
                    (
                        i.pointer.primary_pressed(),
                        i.pointer.primary_released(),
                        i.pointer.interact_pos(),
                        i.modifiers.shift || i.modifiers.ctrl || i.modifiers.command,
                    )
                });

                if prim_pressed && !pointer_over_overlay {
                    if let Some(pos) = interact_pos {
                        if rect.contains(pos)
                            && (response.hovered() || response.is_pointer_button_down_on())
                        {
                            if self.mode == ToolMode::Ruler {
                                if let Some(hit_i) = ruler_hover_idx {
                                    self.ruler_dragging = Some(hit_i);
                                    self.press_pos = None;
                                    self.press_in_map = false;
                                } else {
                                    self.press_pos = Some(pos);
                                    self.press_in_map = true;
                                }
                            } else {
                                self.press_pos = Some(pos);
                                self.press_in_map = true;
                            }
                        } else {
                            self.press_pos = None;
                            self.press_in_map = false;
                        }
                    }
                }

                if let Some(di) = self.ruler_dragging {
                    if self.mode != ToolMode::Ruler || di >= self.ruler_pts.len() {
                        self.ruler_dragging = None;
                    } else if prim_released {
                        self.ruler_dragging = None;
                    } else if let Some(pos) = ui.input(|i| i.pointer.interact_pos().or(i.pointer.hover_pos())) {
                        if ui.input(|i| i.pointer.primary_down()) {
                            let (wx, wy) = self.camera.screen_to_world(pos, rect);
                            self.ruler_pts[di] = [wx as f32, wy as f32];
                        } else {
                            self.ruler_dragging = None;
                        }
                    }
                }

                if prim_released {
                    if self.press_in_map {
                        if let (Some(p0), Some(p1)) = (self.press_pos, interact_pos) {
                            if p0.distance(p1) <= 6.0 && rect.contains(p1) {
                                let (wx, wy) = self.camera.screen_to_world(p1, rect);
                                match self.mode {
                                    ToolMode::Ruler => {
                                        self.ruler_pts.push([wx as f32, wy as f32]);
                                    }
                                    ToolMode::MergeSelect => {
                                        if let Some(idx) =
                                            self.pick_visible_property(wx as f32, wy as f32)
                                        {
                                            self.toggle_multi_select(idx);
                                        }
                                    }
                                    ToolMode::Browse => {
                                        let picked =
                                            self.pick_visible_property(wx as f32, wy as f32);
                                        if let Some(idx) = picked {
                                            if multi_mod_held {
                                                self.toggle_multi_select(idx);
                                            } else {
                                                self.select_property_no_zoom(idx);
                                            }
                                        } else if !multi_mod_held {
                                            if self.edits_dirty {
                                                self.save_edits();
                                            }
                                            self.selected = None;
                                        }
                                    }
                                    ToolMode::EditShape => {}
                                }
                            }
                        }
                    }
                    self.press_pos = None;
                    self.press_in_map = false;
                }

                if response.secondary_clicked() && self.mode == ToolMode::Ruler {
                    if let Some(hit_i) = ruler_hover_idx {
                        self.ruler_pts.remove(hit_i);
                        self.ruler_dragging = None;
                    } else {
                        self.ruler_pts.clear();
                        self.ruler_dragging = None;
                    }
                }

                let painter = ui.painter_at(rect);
                self.draw_map_tiles(&painter, rect);
                if !self.hide_all_polygons
                    && (self.show_terrain_relief || self.show_terrain_slope)
                    && self.terreno.loaded_terreno
                {
                    let cam = self.camera;
                    self.terreno.draw_overlays(
                        ctx,
                        &painter,
                        rect,
                        self.dataset.origin_mx,
                        self.dataset.origin_my,
                        |rx, ry| cam.world_to_screen(rx, ry, rect),
                        self.show_terrain_relief,
                        self.show_terrain_slope,
                        self.terrain_alpha,
                    );
                }
                if !self.hide_all_polygons {
                    self.draw_polygons(&painter, rect);
                }
                if !self.hide_all_polygons && self.show_rios_dga && self.terreno.loaded_hidro {
                    let cam_x = self.camera.mx as f32;
                    let cam_y = self.camera.my as f32;
                    let ppm = self.camera.px_per_meter() as f32;
                    self.terreno.draw_rios(
                        &painter,
                        rect,
                        cam_x,
                        cam_y,
                        ppm,
                        rect.center().x,
                        rect.center().y,
                    );
                }

                if !self.hide_all_polygons
                    && self.entorno.loaded
                    && (self.show_urban_limit || self.show_wetlands || self.show_prc_risk)
                {
                    let active_comuna_codes: Vec<u32> = self
                        .dataset
                        .comunas
                        .iter()
                        .zip(self.comuna_enabled.iter())
                        .filter_map(|(c, &on)| if on { Some(c.code) } else { None })
                        .collect();
                    if !active_comuna_codes.is_empty() {
                        let (vx0, vy0, vx1, vy1) = self.camera.visible_bounds(rect.expand(8.0));
                        let v_bounds = (vx0 as f32, vy0 as f32, vx1 as f32, vy1 as f32);
                        let cam_x = self.camera.mx as f32;
                        let cam_y = self.camera.my as f32;
                        let ppm = self.camera.px_per_meter() as f32;
                        let scr_cx = rect.center().x;
                        let scr_cy = rect.center().y;
                        let clip = rect.expand(4.0);
                        if self.show_prc_risk {
                            self.entorno.draw_overlay(
                                &self.entorno.riesgo_polys,
                                Color32::from_rgb(249, 115, 22),
                                1.3,
                                Color32::from_rgb(253, 186, 116),
                                true,
                                clip,
                                v_bounds,
                                cam_x,
                                cam_y,
                                ppm,
                                scr_cx,
                                scr_cy,
                                &active_comuna_codes,
                                &painter,
                            );
                        }
                        if self.show_wetlands {
                            self.entorno.draw_overlay(
                                &self.entorno.wetland_polys,
                                Color32::from_rgb(20, 184, 166),
                                1.3,
                                Color32::from_rgb(94, 234, 212),
                                true,
                                clip,
                                v_bounds,
                                cam_x,
                                cam_y,
                                ppm,
                                scr_cx,
                                scr_cy,
                                &active_comuna_codes,
                                &painter,
                            );
                        }
                        if self.show_urban_limit {
                            self.entorno.draw_overlay(
                                &self.entorno.urban_polys,
                                Color32::from_rgb(34, 211, 238),
                                1.6,
                                Color32::from_rgb(165, 243, 252),
                                true,
                                clip,
                                v_bounds,
                                cam_x,
                                cam_y,
                                ppm,
                                scr_cx,
                                scr_cy,
                                &active_comuna_codes,
                                &painter,
                            );
                        }
                    }
                }

                if self.mode == ToolMode::EditShape {
                    self.draw_edit_shape_overlay(ui, &painter, rect);
                }

                self.draw_compass_and_scale(&painter, rect);
                if self.mode == ToolMode::Ruler {
                    self.draw_ruler_overlay(&painter, rect);
                }
                self.draw_right_top_inspector(ctx, rect);
            });

        // Monitoreo liviano en segundo plano del portapapeles del sistema
        self.clipboard.poll(ctx);
        if let Some(ref mut cap) = self.pending_nrf_capture {
            if cap.opened_at.elapsed() >= std::time::Duration::from_secs(180) {
                self.pending_nrf_capture = None;
            } else if let Some((new_seq, text)) = self.clipboard.latest_text_since(cap.last_seq) {
                cap.last_seq = new_seq;
                if let Some(name) = clipboard::extract_person_name_from_clipboard(text, cap.rut_num) {
                    cap.candidate_name = Some(name);
                    ctx.request_repaint();
                }
            }
        }

        // Ventanas independientes del SO (pueden moverse libremente a otros monitores)
        let prev_gen = self.compute_style_gen();
        self.draw_popout_filter_windows(ctx);
        self.draw_color_settings_window(ctx);
        self.draw_manage_folders_window(ctx);
        self.draw_assign_filtered_folder_window(ctx);

        let calc_ctx_info = if self.multi_selected.len() > 1 {
            let mut sum_area = 0.0_f32;
            let mut sum_av = 0_u64;
            for &i in &self.multi_selected {
                sum_area += self.prop_bbox_and_area(i).1;
                sum_av += self.dataset.props[i as usize].avaluo;
            }
            Some((sum_area, sum_av, "selección múltiple"))
        } else if let Some(idx) = self.selected {
            let area = self.prop_bbox_and_area(idx).1;
            let av = self.dataset.props[idx as usize].avaluo;
            Some((area, av, "rol seleccionado"))
        } else {
            None
        };
        self.calc.show_window(ctx, calc_ctx_info);
        self.clipboard.show_window(ctx);
        let portal_act = {
            let ds = &self.dataset;
            let ed = &self.edits;
            let rtp = &self.rut_to_props;
            let ron = &self.rut_owner_names;
            let build_pf = |ruts: &[u32], group_label: &str| -> Option<portal_empresas::detail_hud::OwnerPortfolio> {
                let mut all_idxs: Vec<u32> = Vec::new();
                for &rn in ruts {
                    if let Some(v) = rtp.get(&rn) {
                        all_idxs.extend(v.iter().copied());
                    }
                }
                if all_idxs.is_empty() {
                    return None;
                }
                all_idxs.sort_unstable();
                all_idxs.dedup();
                let mut seen_rol = HashSet::with_capacity(all_idxs.len());
                let mut comunas_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
                let mut total_av = 0u64;
                let mut total_area = 0.0_f32;
                let mut props_out = Vec::with_capacity(all_idxs.len());
                for pidx in all_idxs {
                    let p = &ds.props[pidx as usize];
                    let com = &ds.comunas[p.comuna_idx as usize];
                    let rol_c = ds.rol_completo(p);
                    let area = ed.geoms.get(&rol_c).map_or(p.area_m2, |ge| ge.area_m2);
                    total_area += area;
                    comunas_set.insert(com.name.clone());
                    if seen_rol.insert(rol_c.clone()) {
                        total_av += p.avaluo;
                    }
                    props_out.push(portal_empresas::detail_hud::OwnerPropertySummary {
                        prop_idx: pidx,
                        rol_completo: rol_c,
                        comuna: com.name.clone(),
                        destino: destino_nombre(ds.destino_char(p)),
                        avaluo: p.avaluo,
                        area_m2: area,
                    });
                }
                props_out.sort_unstable_by(|a, b| b.avaluo.cmp(&a.avaluo));
                let total_roles = seen_rol.len();
                let comunas_summary = comunas_set.into_iter().take(6).collect::<Vec<_>>().join(", ");
                Some(portal_empresas::detail_hud::OwnerPortfolio {
                    rut_num: ruts.first().copied().unwrap_or(0),
                    group_ruts: ruts.to_vec(),
                    group_label: group_label.to_owned(),
                    total_roles,
                    total_avaluo: total_av,
                    total_area_m2: total_area,
                    comunas_summary,
                    props: props_out,
                })
            };
            let portfolio_fn = |rut_num: u32| build_pf(&[rut_num], "");
            let group_portfolio_fn = |ruts: &[u32], lbl: &str| build_pf(ruts, lbl);
            let owner_name_fn = |rut_num: u32| -> Option<String> {
                ron.get(&rut_num).cloned()
            };
            self.portal_empresas.show(ctx, &portfolio_fn, &group_portfolio_fn, &owner_name_fn)
        };
        if portal_act.custom_data_changed {
            self.rebuild_rut_property_index();
        }
        if let Some(pidx) = portal_act.focus_property_idx {
            self.select_property_no_zoom(pidx);
            self.focus_property(pidx, last_map_rect);
        }
        if let Some((lbl, ruts)) = portal_act.filter_map_by_ruts {
            self.focus_and_filter_by_ruts(lbl, &ruts, last_map_rect);
        } else if let Some(rn) = portal_act.filter_map_by_rut {
            self.focus_and_filter_by_rut(rn, last_map_rect);
        }

        if self.catastro_popup.open {
            let (target_idxs, primary_idx, group_title): (Vec<u32>, usize, Option<String>) =
                if self.multi_selected.len() > 1 {
                    let idxs = self.multi_selected.clone();
                    let prim = self
                        .selected
                        .and_then(|s| idxs.iter().position(|&x| x == s))
                        .unwrap_or(0);
                    let mut uniq = HashSet::new();
                    for &i in &idxs {
                        let p = &self.dataset.props[i as usize];
                        let com = &self.dataset.comunas[p.comuna_idx as usize];
                        uniq.insert((com.code, p.manzana, p.predio));
                    }
                    (
                        idxs,
                        prim,
                        Some(format!("Selección múltiple ({} roles)", uniq.len())),
                    )
                } else if let Some(sel) = self.selected {
                    let p = &self.dataset.props[sel as usize];
                    let rol_c = self.dataset.rol_completo(p);
                    if let Some(g) = self.edits.group_for_role(&rol_c) {
                        let mut idxs: Vec<u32> = Vec::new();
                        for r in &g.roles {
                            idxs.extend(self.dataset.indices_by_rol_completo(r));
                        }
                        if idxs.is_empty() {
                            idxs.push(sel);
                        }
                        let prim = idxs.iter().position(|&x| x == sel).unwrap_or(0);
                        (
                            idxs,
                            prim,
                            Some(format!("Fusión: {} ({} roles)", g.name, g.roles.len())),
                        )
                    } else {
                        (vec![sel], 0, None)
                    }
                } else {
                    (Vec::new(), 0, None)
                };

            let areas: Vec<f32> = target_idxs
                .iter()
                .map(|&idx| self.prop_bbox_and_area(idx).1)
                .collect();
            let role_ctxs: Vec<SelectedRoleContext<'_>> = target_idxs
                .iter()
                .zip(areas.iter())
                .map(|(&idx, &area_poly_m2)| {
                    let p = &self.dataset.props[idx as usize];
                    let com = &self.dataset.comunas[p.comuna_idx as usize];
                    SelectedRoleContext {
                        comuna_code: com.code,
                        manzana: p.manzana,
                        predio: p.predio,
                        comuna_name: com.name.as_str(),
                        direccion_sii: self.dataset.direccion(p),
                        area_poly_m2,
                        avaluo_roles_bin: p.avaluo,
                        destino_roles_bin: self.dataset.destino_char(p),
                        sem_roles_bin: p.semestre,
                        anio_roles_bin: p.agno,
                        bc_roles_bin: self.dataset.bien_comun(p),
                        frutales_text: self.entorno.frut_text(idx),
                        remate: self.entorno.remate_for_prop(idx).map(|r| CatastroRemateRef {
                            tasacion: r.tasacion,
                            fecha: r.fecha.as_str(),
                            expediente: r.expediente.as_str(),
                            tribunal: r.tribunal.as_str(),
                            deudor: r.deudor.as_str(),
                            ubicacion: r.ubicacion.as_str(),
                            url_pdf: r.url_pdf.as_str(),
                        }),
                    }
                })
                .collect();
            self.catastro_popup.show_window(
                ctx,
                &mut self.catastro,
                &role_ctxs,
                primary_idx,
                group_title.as_deref(),
            );
        }

        // Si un cambio vino desde otra ventana del SO, repintar inmediatamente la ventana principal
        if self.compute_style_gen() != prev_gen {
            ctx.request_repaint();
        }

        self.maybe_autosave();
        if self.edits_dirty {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }
        self.frame_ms = t0.elapsed().as_secs_f32() * 1000.0;
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.edits_dirty {
            self.save_edits();
        }
    }
}

#[inline]
fn folder_display(f: &str) -> &str {
    if f.is_empty() || f == "Roles" {
        "Roles (marcados)"
    } else {
        f
    }
}

/// Parsea montos en CLP: soporta `"50000000"`, `"50.000.000"`, `"$50.000.000"`, `"50M"`, `"1,5M"`, `"500k"`, `"1.2B"`.
fn parse_clp_input(raw: &str) -> Option<u64> {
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
        // Sin sufijo: puntos y espacios se interpretan como separadores de miles chilenos ("50.000.000")
        let digits: String = up
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect();
        return digits.parse::<u64>().ok();
    };

    let clean = num_part.replace(' ', "").replace(',', ".");
    let val = clean.parse::<f64>().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    Some((val * mult).round() as u64)
}

/// Parsea superficie en hectáreas (`in_hectares = true`) o m² (`false`), aceptando coma o punto decimal.
fn parse_area_input(raw: &str, in_hectares: bool) -> Option<f32> {
    let s = raw.trim().replace(' ', "");
    if s.is_empty() {
        return None;
    }
    let normalized = if s.contains(',') {
        // Coma decimal chilena: los puntos son separadores de miles ("1.200,5" -> "1200.5")
        s.replace('.', "").replace(',', ".")
    } else if !in_hectares {
        // En m², si escribe "5.000" o "10.000" (punto + 3 dígitos), tratar como separador de miles
        let dot_count = s.matches('.').count();
        if dot_count > 1
            || (dot_count == 1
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
    let v = normalized.parse::<f32>().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some(if in_hectares { v * 10_000.0 } else { v })
}

fn format_area_input(area_m2: f32, in_hectares: bool) -> String {
    if in_hectares {
        let ha = area_m2 / 10_000.0;
        let mut s = format!("{ha:.3}");
        if s.contains('.') {
            while s.ends_with('0') {
                s.pop();
            }
            if s.ends_with('.') {
                s.pop();
            }
        }
        s
    } else {
        format!("{:.0}", area_m2.round())
    }
}

fn extract_empresa_sii_name(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("Empresa SII:")?.trim();
    let name = rest
        .split_once(" (RUT ")
        .map(|(a, _)| a)
        .unwrap_or(rest)
        .trim();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod perf_tests {
    use super::*;

    #[test]
    fn filter_parsers_handle_chilean_formats() {
        assert_eq!(parse_clp_input("50.000.000"), Some(50_000_000));
        assert_eq!(parse_clp_input("$120.500.000"), Some(120_500_000));
        assert_eq!(parse_clp_input("50M"), Some(50_000_000));
        assert_eq!(parse_clp_input("1,5m"), Some(1_500_000));
        assert_eq!(parse_clp_input("500k"), Some(500_000));
        assert_eq!(parse_clp_input(""), None);

        assert!((parse_area_input("0,5", true).unwrap() - 5_000.0).abs() < 0.1);
        assert!((parse_area_input("12.5", true).unwrap() - 125_000.0).abs() < 0.1);
        assert!((parse_area_input("5.000", false).unwrap() - 5_000.0).abs() < 0.1);
        assert!((parse_area_input("750", false).unwrap() - 750.0).abs() < 0.1);
    }

    #[test]
    fn merge_deduplicates_roles_and_clears_stale_meta() {
        let mut edits = UserEdits {
            next_group_id: 1,
            ..Default::default()
        };
        edits.meta.insert(
            "7301-540-356".into(),
            MetaEdit {
                name: "".into(),
                folder: "Roles".into(),
                desc: "viejo".into(),
                links: Vec::new(),
            },
        );
        edits.create_group(
            "PROPIETARIO EJEMPLO".into(),
            "Conocidos".into(),
            "nota".into(),
            Vec::new(),
            vec![
                "7301-540-356".into(),
                "7301-540-356".into(),
                "7301-574-468".into(),
            ],
        );
        // META obsoleta eliminada y roles duplicados deduplicados
        assert!(!edits.meta.contains_key("7301-540-356"));
        let g = edits.group_for_role("7301-540-356").unwrap();
        assert_eq!(g.name, "PROPIETARIO EJEMPLO");
        assert_eq!(g.folder, "Conocidos");
        assert_eq!(g.roles, vec!["7301-540-356", "7301-574-468"]);
    }

    #[test]
    fn duplicate_rol_returns_all_polygon_indices_on_real_data() {
        let p = PathBuf::from("data/roles.bin");
        if !p.exists() {
            return;
        }
        let ds = Dataset::load(&p).expect("load roles.bin");
        let idxs = ds.indices_by_rol_completo("7301-540-356");
        if !idxs.is_empty() {
            assert!(
                idxs.len() >= 2,
                "Se esperaban >=2 polígonos para 7301-540-356, encontrados: {}",
                idxs.len()
            );
        }
    }

    #[test]
    fn convex_fast_path_accepts_convex_rejects_concave_and_star() {
        // Cuadrado convexo -> aceptado (2 triángulos = 6 índices)
        let quad = [[0.0, 0.0], [10.0, 0.0], [10.0, 5.0], [0.0, 5.0]];
        assert_eq!(try_fast_convex_triangulate(&quad).unwrap().len(), 6);

        // Hexágono regular convexo -> aceptado (4 triángulos = 12 índices)
        let hex: Vec<[f32; 2]> = (0..6)
            .map(|i| {
                let a = (i as f32) * std::f32::consts::TAU / 6.0;
                [a.cos() * 20.0, a.sin() * 20.0]
            })
            .collect();
        assert_eq!(try_fast_convex_triangulate(&hex).unwrap().len(), 12);

        // Polígono en "L" cóncavo -> rechazado (usa earcutr)
        let l_shape = [
            [0.0, 0.0],
            [10.0, 0.0],
            [10.0, 3.0],
            [3.0, 3.0],
            [3.0, 10.0],
            [0.0, 10.0],
        ];
        assert!(try_fast_convex_triangulate(&l_shape).is_none());

        // Pentagrama auto-intersectado (todos los cross > 0 pero 5 vueltas en X) -> rechazado!
        let star: Vec<[f32; 2]> = (0..5)
            .map(|k| {
                let a = ((k * 2) as f32) * std::f32::consts::TAU / 5.0;
                [a.cos() * 10.0, a.sin() * 10.0]
            })
            .collect();
        assert!(try_fast_convex_triangulate(&star).is_none());
    }

    #[test]
    fn bench_real_roles_bin() {
        let p = PathBuf::from("data/roles.bin");
        if !p.exists() {
            return;
        }
        let t0 = Instant::now();
        let mut ds = Dataset::load(&p).expect("load roles.bin");
        let load_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let mut stack = Vec::with_capacity(256);
        let mut out = QueryOutput::with_capacity(8192);
        let (gx0, gy0, gx1, gy1) = ds.global_bounds;
        let cx = 0.5 * (gx0 + gx1);
        let cy = 0.5 * (gy0 + gy1);

        // 1. Zoom lejano (todo el dataset en pantalla: ~167k propiedades)
        let ppm_far = 1100.0 / (gx1 - gx0).max(gy1 - gy0);
        let t1 = Instant::now();
        ds.bvh.query_render(
            gx0,
            gy0,
            gx1,
            gy1,
            ppm_far,
            QueryFilter::ALL,
            4.5,
            &mut stack,
            &mut out,
        );
        let far_us = t1.elapsed().as_secs_f64() * 1_000_000.0;
        let far_nodes = out.nodes_visited;
        let far_collapsed = out.subtrees_collapsed;
        let far_props = out.prop_ids.len();
        let far_dots = out.cluster_dots.len();

        // 1b. Consulta combinada BVH con filtros (Agrícola + >= 20 ha + Avalúo >= $100M)
        let filt_agro = QueryFilter {
            comuna_mask: u64::MAX,
            comuna_fold_collision: false,
            destino_mask: destino_bit_char('A'),
            min_area: 200_000.0,
            max_area: f32::INFINITY,
            min_avaluo: 100_000_000,
            max_avaluo: u64::MAX,
            only_classified: false,
            disable_collapse: false,
        };
        let t1f = Instant::now();
        ds.bvh.query_render(
            gx0,
            gy0,
            gx1,
            gy1,
            ppm_far,
            filt_agro,
            4.5,
            &mut stack,
            &mut out,
        );
        let filt_us = t1f.elapsed().as_secs_f64() * 1_000_000.0;
        let filt_nodes = out.nodes_visited;
        let filt_cands = out.prop_ids.len();

        // 2. Construcción COMPLETA de mallas GPU en zoom lejano (cold frame: BVH + decimación + Liang-Barsky + dots)
        let rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let clip_rect = rect.expand(4.0);
        let mut dot_grid = ScreenDotGrid::new(rect, 3.0);
        let mut screen_pts = Vec::with_capacity(128);
        let mut fill_batch = MeshBatch::with_capacity(16384, 32768);
        let mut out_batch = MeshBatch::with_capacity(32768, 49152);
        let mut dot_batch = MeshBatch::with_capacity(4096, 6144);
        let mut tri_cache: HashMap<u32, TriIndices> = HashMap::with_capacity(4096);
        let mut tri_coords = Vec::with_capacity(256);
        let mut tri_holes = Vec::with_capacity(8);

        let t_cold_far = Instant::now();
        ds.bvh.query_render(
            gx0,
            gy0,
            gx1,
            gy1,
            ppm_far,
            QueryFilter::ALL,
            4.5,
            &mut stack,
            &mut out,
        );
        for &[wx, wy] in &out.cluster_dots {
            let pos = Pos2::new(640.0 + (wx - cx) * ppm_far, 400.0 - (wy - cy) * ppm_far);
            if dot_grid.try_occupy(pos) {
                dot_batch.add_dot(pos, 1.35, Color32::RED);
            }
        }
        let mut far_polys_drawn = 0usize;
        for &idx in &out.prop_ids {
            let b = ds.bboxes[idx as usize];
            let bw = (b[2] - b[0]) * ppm_far;
            let bh = (b[3] - b[1]) * ppm_far;
            if bw < 3.0 && bh < 3.0 {
                let pos = Pos2::new(
                    640.0 + (0.5 * (b[0] + b[2]) - cx) * ppm_far,
                    400.0 - (0.5 * (b[1] + b[3]) - cy) * ppm_far,
                );
                if dot_grid.try_occupy(pos) {
                    dot_batch.add_dot(pos, 1.0, Color32::RED);
                }
            } else if bw < 5.5 && bh < 5.5 {
                let sx0 = 640.0 + (b[0] - cx) * ppm_far;
                let sx1 = 640.0 + (b[2] - cx) * ppm_far;
                let sy0 = 400.0 - (b[3] - cy) * ppm_far;
                let sy1 = 400.0 - (b[1] - cy) * ppm_far;
                let pos = Pos2::new(0.5 * (sx0 + sx1), 0.5 * (sy0 + sy1));
                if dot_grid.try_occupy(pos) {
                    dot_batch.add_rect_bounds(sx0, sy0, sx1.max(sx0 + 1.2), sy1.max(sy0 + 1.2), Color32::RED);
                }
            } else {
                far_polys_drawn += 1;
                emit_outline(
                    &ds,
                    &ds.props[idx as usize],
                    None,
                    Color32::RED,
                    0.6,
                    clip_rect,
                    cx,
                    cy,
                    ppm_far,
                    640.0,
                    400.0,
                    &mut screen_pts,
                    &mut out_batch,
                );
            }
        }
        let mut far_meshes = Vec::new();
        out_batch.into_arc_meshes(&mut far_meshes);
        dot_batch.into_arc_meshes(&mut far_meshes);
        let cold_far_ms = t_cold_far.elapsed().as_secs_f64() * 1000.0;
        let far_verts: usize = far_meshes.iter().map(|m| m.vertices.len()).sum();

        // 3. Cuadro cacheado con paneo (vertex shift) promedio sobre 10 cuadros reales
        let t_pan = Instant::now();
        let mut shifted_total = 0usize;
        for _ in 0..10 {
            shifted_total = 0;
            for m in &far_meshes {
                let mut sh = (**m).clone();
                for v in &mut sh.vertices {
                    v.pos.x += 12.5;
                    v.pos.y -= 7.25;
                }
                shifted_total += sh.vertices.len();
            }
        }
        let pan_ms = (t_pan.elapsed().as_secs_f64() * 1000.0) / 10.0;
        assert_eq!(shifted_total, far_verts);

        // 4. Zoom cercano urbano/barrio (1.2 km x 0.8 km con relleno + triangulación + contornos)
        let ppm_near = 1.0_f32;
        let mut out_batch_n = MeshBatch::with_capacity(16384, 24576);
        let t2 = Instant::now();
        ds.bvh.query_render(
            cx - 640.0,
            cy - 400.0,
            cx + 640.0,
            cy + 400.0,
            ppm_near,
            QueryFilter::ALL,
            4.5,
            &mut stack,
            &mut out,
        );
        let near_q_us = t2.elapsed().as_secs_f64() * 1_000_000.0;
        let near_props = out.prop_ids.len();
        let mut convex_fast = 0usize;
        for &idx in &out.prop_ids {
            let pr = &ds.props[idx as usize];
            let part = &ds.polys[pr.poly_start as usize];
            if part.ring_count == 1
                && try_fast_convex_triangulate(ds.ring_verts(&ds.rings[part.ring_start as usize]))
                    .is_some()
            {
                convex_fast += 1;
            }
            emit_fill(
                &ds,
                pr,
                None,
                Color32::from_rgba_unmultiplied(200, 60, 60, 80),
                cx,
                cy,
                ppm_near,
                640.0,
                400.0,
                &mut tri_cache,
                &mut tri_coords,
                &mut tri_holes,
                &mut fill_batch,
            );
            emit_outline(
                &ds,
                pr,
                None,
                Color32::RED,
                0.75,
                clip_rect,
                cx,
                cy,
                ppm_near,
                640.0,
                400.0,
                &mut screen_pts,
                &mut out_batch_n,
            );
        }
        let cold_near_ms = t2.elapsed().as_secs_f64() * 1000.0;

        // 4b. Zoom cercano con tri_cache TIBIO (steady-state al hacer zoom incremental)
        let mut fill_batch_w = MeshBatch::with_capacity(16384, 32768);
        let mut out_batch_w = MeshBatch::with_capacity(16384, 24576);
        let t2w = Instant::now();
        for &idx in &out.prop_ids {
            let pr = &ds.props[idx as usize];
            emit_fill(
                &ds,
                pr,
                None,
                Color32::from_rgba_unmultiplied(200, 60, 60, 80),
                cx,
                cy,
                ppm_near,
                640.0,
                400.0,
                &mut tri_cache,
                &mut tri_coords,
                &mut tri_holes,
                &mut fill_batch_w,
            );
            emit_outline(
                &ds,
                pr,
                None,
                Color32::RED,
                0.75,
                clip_rect,
                cx,
                cy,
                ppm_near,
                640.0,
                400.0,
                &mut screen_pts,
                &mut out_batch_w,
            );
        }
        let warm_near_ms = t2w.elapsed().as_secs_f64() * 1000.0;

        // 5. Búsqueda de ROL, texto, hit-test y edición incremental O(log N)
        let t3 = Instant::now();
        let r_rol = ds.search("218-36", 10);
        let rol_us = t3.elapsed().as_secs_f64() * 1_000_000.0;

        let t4 = Instant::now();
        let r_txt = ds.search("OHIGGINS", 20);
        let txt_us = t4.elapsed().as_secs_f64() * 1_000_000.0;

        let t5 = Instant::now();
        let mut hits = 0usize;
        for _ in 0..1000 {
            ds.bvh.query_point(cx, cy, QueryFilter::ALL, &mut stack, |_| hits += 1);
        }
        let pick_us = (t5.elapsed().as_secs_f64() * 1_000_000.0) / 1000.0;

        let t6 = Instant::now();
        for pid in 0..1000u32 {
            ds.bvh.update_classified_single(pid, |id| id == pid);
        }
        let single_edit_us = (t6.elapsed().as_secs_f64() * 1_000_000.0) / 1000.0;

        eprintln!(
            "\n=== BENCHMARK REAL ({} propiedades, {} vértices, {:.1} MB RAM) ===",
            ds.props.len(),
            ds.verts.len(),
            ds.approx_memory_mb()
        );
        eprintln!(
            "  Carga + Hilbert BVH 3-tier:  {load_ms:.2} ms (nodos={}, tiers=[{},{},{}])",
            ds.bvh.total_nodes(),
            ds.bvh.tiers[0].leaf_ids.len(),
            ds.bvh.tiers[1].leaf_ids.len(),
            ds.bvh.tiers[2].leaf_ids.len()
        );
        eprintln!(
            "  Query zoom lejano (todo):    {far_us:.0} us ({:.2} ms) | nodos={far_nodes} | podados={far_collapsed} | props={far_props} | dots={far_dots}",
            far_us / 1000.0
        );
        eprintln!(
            "  Query filtro (Agr>=20ha/$100M): {filt_us:.0} us ({:.2} ms) | nodos={filt_nodes} | cands={filt_cands}",
            filt_us / 1000.0
        );
        eprintln!(
            "  Render FRIO zoom lejano:     {cold_far_ms:.2} ms | pol={far_polys_drawn} | verts_GPU={far_verts}"
        );
        eprintln!(
            "  Render CACHÉ paneo (shift):  {pan_ms:.3} ms ({:.0} FPS teóricos)",
            1000.0 / pan_ms.max(0.001)
        );
        eprintln!(
            "  Query + Render zoom cercano: query={near_q_us:.0} us | frío={cold_near_ms:.2} ms | tibio={warm_near_ms:.2} ms | props={near_props} | fast_convex={convex_fast}"
        );
        eprintln!("  Búsqueda ROL exacto:         {rol_us:.1} us (hits={})", r_rol.len());
        eprintln!("  Búsqueda texto dirección:    {txt_us:.0} us (hits={})", r_txt.len());
        eprintln!("  Hit-test punto (avg):        {pick_us:.2} us (cands={})", hits / 1000);
        eprintln!("  Edición 1 rol O(log N):      {single_edit_us:.3} us");
        assert!(far_us < 25_000.0, "Zoom lejano demasiado lento: {far_us} us");
        assert!(rol_us < 500.0, "Búsqueda ROL demasiado lenta: {rol_us} us");
    }

    #[test]
    fn extract_empresa_sii_name_parses_comment_line() {
        assert_eq!(
            extract_empresa_sii_name("Empresa SII: AGRICOLA EL ROBLE SPA (RUT 76.123.456-7)"),
            Some("AGRICOLA EL ROBLE SPA")
        );
        assert_eq!(
            extract_empresa_sii_name("  Empresa SII: INVERSIONES SUR LTDA  "),
            Some("INVERSIONES SUR LTDA")
        );
        assert_eq!(extract_empresa_sii_name("UF 12.000"), None);
    }
}
