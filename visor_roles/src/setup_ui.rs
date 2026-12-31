//! Ventana Inicial / Gestor de Datos y Configuración (100% gráfica y sencilla).
//!
//! Permite elegir cualquier Región, Comuna o Todo Chile, seguir la guía paso a paso
//! para incorporar el Detalle Catastral del SII con ClaveÚnica, activar capas públicas
//! nacionales (MINVU, CIREN, CONAF, Humedales, Relieve y Ríos), importar Remates TGR
//! y actualizar todo con barra de progreso en vivo.

use crate::chile::{ComunaMeta, COMUNAS, REGIONS};
use crate::data::load_active_comunas;
use crate::etl_catastro::{
    build_catastro_bin_from_raw, build_catastro_comuna_shards, count_raw_catastro_files,
};
use crate::etl_entorno::{build_entorno_comuna_shards, build_entorno_national};
use crate::etl_sii::{build_comuna_roles_shards, EtlProgress};
use crate::paths::AppPaths;
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SII_PORTAL_URL: &str = "https://www4.sii.cl/sismunInternet6/?caller=DETALLE_CAT_Y_ROL_COBRO";
const TGR_REMATES_URL: &str = "https://remates.tgr.cl/remates/inicio";

#[derive(Default)]
struct SetupDiskStats {
    last_refresh: Option<Instant>,
    n_cat_files: usize,
    active_len: usize,
    terreno_count: usize,
    hidro_count: usize,
    soil_count: usize,
    clima_count: usize,
    rut_links: usize,
    unique_ruts: usize,
    empresas_db_mb: Option<f64>,
    empresas_bin_mb: Option<f64>,
    empresas_cache_fresh: bool,
}

impl SetupDiskStats {
    fn refresh(&mut self, paths: &AppPaths) {
        self.n_cat_files = count_raw_catastro_files(&paths.catastros_dir);
        if let Some(active) = load_active_comunas(&paths.active_comunas_json()) {
            self.active_len = active.len();
            let com_dir = paths.comunas_dir();
            let (nt, nh) = crate::terreno::count_existing_shards(&com_dir, &active);
            self.terreno_count = nt;
            self.hidro_count = nh;
            self.soil_count = crate::suelos::count_existing_soil_shards(&com_dir, &active);
            self.clima_count =
                crate::clima::count_cached_climate_comunas(&paths.clima_bin_path(), &active);
        } else {
            self.active_len = 0;
            self.terreno_count = 0;
            self.hidro_count = 0;
            self.soil_count = 0;
            self.clima_count = 0;
        }
        let (nl, nr) = crate::sii_vicana::count_rut_links(&paths.vicana_db_path());
        self.rut_links = nl;
        self.unique_ruts = nr;

        let db_p = paths.empresas_db_path();
        let bin_p = paths.empresas_graph_cache_path();
        self.empresas_db_mb = fs::metadata(&db_p)
            .ok()
            .map(|m| m.len() as f64 / (1024.0 * 1024.0));
        self.empresas_bin_mb = fs::metadata(&bin_p)
            .ok()
            .map(|m| m.len() as f64 / (1024.0 * 1024.0));
        self.empresas_cache_fresh =
            crate::portal_empresas::graph_index::GraphIndex::is_binary_cache_fresh(&bin_p, &db_p);
        self.last_refresh = Some(Instant::now());
    }
}

pub struct SetupState {
    pub open: bool,
    pub is_first_run: bool,
    pub selected: Vec<bool>, // paralelo a chile::COMUNAS
    pub loaded_norms: HashSet<String>,
    pub search_comuna: String,
    pub download_minvu: bool,
    pub download_ciren: bool,
    pub download_conaf: bool,
    pub download_empresas_sii: bool,
    pub download_terreno_dem: bool,
    pub download_hidro_dga: bool,
    pub force_redownload: bool,
    pub running: bool,
    pub cancel_flag: Arc<AtomicBool>,
    pub progress_label: String,
    pub progress_frac: f32,
    pub logs: Vec<String>,
    pub last_error: Option<String>,
    pub rx: Option<Receiver<EtlProgress>>,
    pub pending_reload: bool,
    pub pending_empresas_reload: bool,
    pub pending_batch_rut_match: bool,
    pub pending_csv_rut_import: Option<std::path::PathBuf>,
    pub batch_vicana_folder: String,
    pub pending_batch_vicana_folder: Option<String>,
    pub folder_choices_cache: Vec<(String, usize)>,
    pub pending_download_suelos: bool,
    pub pending_download_clima: bool,
    pub pending_reload_extras: bool,
    empresas_done_flag: Arc<AtomicBool>,
    pub release_catastro_handle: bool,
    disk_stats: SetupDiskStats,
    pub disk_stats_dirty: bool,
    region_norms: Vec<String>,
}

impl SetupState {
    pub fn new(is_first_run: bool, _preselected_codes: &[u32]) -> Self {
        let region_norms = REGIONS
            .iter()
            .map(|r| crate::chile::normalize_name(r.name))
            .collect();
        Self {
            open: is_first_run,
            is_first_run,
            selected: vec![false; COMUNAS.len()],
            loaded_norms: HashSet::new(),
            search_comuna: String::new(),
            download_minvu: true,
            download_ciren: true,
            download_conaf: true,
            download_empresas_sii: false,
            download_terreno_dem: false,
            download_hidro_dga: false,
            force_redownload: false,
            running: false,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            progress_label: String::new(),
            progress_frac: 0.0,
            logs: Vec::new(),
            last_error: None,
            rx: None,
            pending_reload: false,
            pending_empresas_reload: false,
            pending_batch_rut_match: false,
            pending_csv_rut_import: None,
            batch_vicana_folder: String::new(),
            pending_batch_vicana_folder: None,
            folder_choices_cache: Vec::new(),
            pending_download_suelos: false,
            pending_download_clima: false,
            pending_reload_extras: false,
            empresas_done_flag: Arc::new(AtomicBool::new(false)),
            release_catastro_handle: false,
            disk_stats: SetupDiskStats::default(),
            disk_stats_dirty: true,
            region_norms,
        }
    }

    pub fn take_download_suelos(&mut self) -> bool {
        let v = self.pending_download_suelos;
        self.pending_download_suelos = false;
        v
    }

    pub fn take_download_clima(&mut self) -> bool {
        let v = self.pending_download_clima;
        self.pending_download_clima = false;
        v
    }

    pub fn take_reload_extras(&mut self) -> bool {
        let v = self.pending_reload_extras;
        self.pending_reload_extras = false;
        v
    }

    pub fn take_empresas_reload(&mut self) -> bool {
        let v = self.pending_empresas_reload;
        self.pending_empresas_reload = false;
        v
    }

    pub fn take_batch_rut_match(&mut self) -> bool {
        let v = self.pending_batch_rut_match;
        self.pending_batch_rut_match = false;
        v
    }

    pub fn take_csv_rut_import(&mut self) -> Option<std::path::PathBuf> {
        self.pending_csv_rut_import.take()
    }

    pub fn take_batch_vicana_folder(&mut self) -> Option<String> {
        self.pending_batch_vicana_folder.take()
    }

    pub fn take_release_catastro_handle(&mut self) -> bool {
        let v = self.release_catastro_handle;
        self.release_catastro_handle = false;
        v
    }

    pub fn preselect_by_names(&mut self, names: &[String]) {
        self.loaded_norms = names.iter().map(|n| crate::chile::normalize_name(n)).collect();
        for (i, cm) in COMUNAS.iter().enumerate() {
            self.selected[i] = self.loaded_norms.contains(cm.norm);
        }
    }

    pub fn sync_loaded_names(&mut self, names: &[String]) {
        self.loaded_norms = names.iter().map(|n| crate::chile::normalize_name(n)).collect();
    }

    pub fn selected_count(&self) -> usize {
        self.selected.iter().filter(|&&v| v).count()
    }

    pub fn new_selected_count(&self) -> usize {
        COMUNAS
            .iter()
            .zip(self.selected.iter())
            .filter(|(cm, &on)| on && !self.loaded_norms.contains(cm.norm))
            .count()
    }

    pub fn selection_differs_from_loaded(&self) -> bool {
        COMUNAS
            .iter()
            .zip(self.selected.iter())
            .any(|(cm, &on)| on != self.loaded_norms.contains(cm.norm))
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        let mut should_reload = false;
        if let Some(rx) = &self.rx {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    EtlProgress::Stage { label, frac } => {
                        self.progress_label = label;
                        self.progress_frac = frac;
                    }
                    EtlProgress::Log(msg) => {
                        self.logs.push(msg);
                        if self.logs.len() > 400 {
                            self.logs.drain(0..200);
                        }
                    }
                    EtlProgress::Done {
                        ok,
                        message,
                        roles_updated,
                        catastro_updated,
                        entorno_updated,
                    } => {
                        self.running = false;
                        self.disk_stats_dirty = true;
                        self.progress_frac = if ok { 1.0 } else { self.progress_frac };
                        self.progress_label = message.clone();
                        if ok {
                            self.last_error = None;
                            if self.empresas_done_flag.swap(false, Ordering::AcqRel) {
                                self.pending_empresas_reload = true;
                            }
                            if roles_updated || catastro_updated || entorno_updated {
                                should_reload = true;
                            }
                        } else {
                            self.empresas_done_flag.store(false, Ordering::Release);
                            self.last_error = Some(message);
                        }
                        self.logs.push(self.progress_label.clone());
                    }
                }
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(80));
        }
        if !self.running {
            self.rx = None;
        }
        if should_reload {
            self.pending_reload = true;
        }
        should_reload
    }

    fn start_pipeline(
        &mut self,
        paths: AppPaths,
        build_roles: bool,
        build_catastro: bool,
        build_entorno: bool,
        build_empresas: bool,
        empresas_download: bool,
        build_terreno: bool,
    ) {
        let chosen: Vec<&'static ComunaMeta> = COMUNAS
            .iter()
            .zip(self.selected.iter())
            .filter_map(|(cm, &on)| if on { Some(cm) } else { None })
            .collect();

        if build_roles && chosen.is_empty() {
            self.last_error = Some("Selecciona al menos una comuna (o una región / Todo Chile) antes de descargar.".into());
            return;
        }

        self.running = true;
        self.last_error = None;
        self.logs.clear();
        self.progress_frac = 0.02;
        self.progress_label = "Preparando actualización de datos...".into();
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&self.cancel_flag);
        self.empresas_done_flag.store(false, Ordering::Release);
        let emp_done = Arc::clone(&self.empresas_done_flag);

        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let force = self.force_redownload;
        let use_minvu = self.download_minvu;
        let use_ciren = self.download_ciren;
        let use_conaf = self.download_conaf;
        let use_dem = self.download_terreno_dem;
        let use_hidro = self.download_hidro_dga;
        if build_catastro {
            self.release_catastro_handle = true;
        }

        let tx_panic = tx.clone();
        std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Dar tiempo al hilo UI para liberar el file handle de catastro.bin en Windows
                if build_catastro {
                    std::thread::sleep(std::time::Duration::from_millis(80));
                }
                paths.ensure_dirs();
                let mut roles_updated = false;
                let mut catastro_updated = false;
                let mut entorno_updated = false;
                let mut terreno_updated = false;

                let active_entries = if build_roles {
                    match build_comuna_roles_shards(
                        &chosen,
                        &paths.sii_zips_dir,
                        &paths.comunas_dir(),
                        &paths.active_comunas_json(),
                        force,
                        &cancel,
                        &tx,
                    ) {
                        Ok((list, ch)) => {
                            roles_updated = ch;
                            Some(list)
                        }
                        Err(e) => {
                            let _ = tx.send(EtlProgress::Done {
                                ok: false,
                                message: format!("No se pudieron preparar los mapas del SII: {e}"),
                                roles_updated: false,
                                catastro_updated: false,
                                entorno_updated: false,
                            });
                            return;
                        }
                    }
                } else {
                    load_active_comunas(&paths.active_comunas_json())
                };

                if let Some(ref active) = active_entries {
                    // === MODO SHARDED POR COMUNA (0 ms para comunas ya procesadas) ===
                    if build_catastro {
                        if count_raw_catastro_files(&paths.catastros_dir) > 0 {
                            match build_catastro_comuna_shards(
                                &paths.catastros_dir,
                                &paths.comunas_dir(),
                                active,
                                &paths.catastro_slices_v2_dir(),
                                force,
                                &cancel,
                                &tx,
                            ) {
                                Ok(ch) => catastro_updated = ch,
                                Err(e) => {
                                    let _ = tx.send(EtlProgress::Log(format!("Aviso en Catastro: {e}")));
                                }
                            }
                        } else {
                            let _ = tx.send(EtlProgress::Log("No hay archivos de Detalle Catastral agregados todavía (paso omitido).".into()));
                        }
                    }

                    if build_entorno && (use_minvu || use_ciren || use_conaf) {
                        match build_entorno_comuna_shards(
                            &paths.comunas_dir(),
                            active,
                            &paths.entorno_dir,
                            &paths.entorno_http_cache_dir(),
                            use_minvu,
                            use_ciren,
                            use_conaf,
                            force,
                            &cancel,
                            &tx,
                        ) {
                            Ok(ch) => entorno_updated = ch,
                            Err(e) => {
                                let _ = tx.send(EtlProgress::Log(format!("Aviso en capas de entorno: {e}")));
                            }
                        }
                    }

                    if build_terreno && (use_dem || use_hidro) {
                        match crate::terreno::build_terreno_hidro_comuna_shards(
                            &paths.comunas_dir(),
                            active,
                            &paths.dem_cache_dir(),
                            use_dem,
                            use_hidro,
                            force,
                            &cancel,
                            &tx,
                        ) {
                            Ok(ch) => terreno_updated = ch,
                            Err(e) => {
                                let _ = tx.send(EtlProgress::Log(format!("Aviso en Relieve y Ríos: {e}")));
                            }
                        }
                    }
                } else if paths.roles_bin().exists() {
                    // === FALLBACK LEGADO (roles.bin monolítico) ===
                    if build_catastro {
                        if count_raw_catastro_files(&paths.catastros_dir) > 0 {
                            match build_catastro_bin_from_raw(
                                &paths.catastros_dir,
                                &paths.roles_bin(),
                                &paths.catastro_bin(),
                                &paths.catastro_slices_cache_dir(),
                                force,
                                &cancel,
                                &tx,
                            ) {
                                Ok(ch) => catastro_updated = ch,
                                Err(e) => {
                                    let _ = tx.send(EtlProgress::Log(format!("Aviso en Catastro: {e}")));
                                }
                            }
                        } else {
                            let _ = tx.send(EtlProgress::Log("No hay archivos de Detalle Catastral agregados todavía (paso omitido).".into()));
                        }
                    }

                    if build_entorno && (use_minvu || use_ciren || use_conaf) {
                        match build_entorno_national(
                            &paths.roles_bin(),
                            &paths.entorno_dir,
                            &paths.entorno_http_cache_dir(),
                            &paths.entorno_bin(),
                            use_minvu,
                            use_ciren,
                            use_conaf,
                            force,
                            &cancel,
                            &tx,
                        ) {
                            Ok(ch) => entorno_updated = ch,
                            Err(e) => {
                                let _ = tx.send(EtlProgress::Log(format!("Aviso en capas de entorno: {e}")));
                            }
                        }
                    }
                }

                if build_empresas {
                    let (etx, erx) = mpsc::channel::<crate::portal_empresas::sii_downloader::IngestMessage>();
                    let tx_fwd = tx.clone();
                    let fwd = std::thread::spawn(move || {
                        while let Ok(msg) = erx.recv() {
                            match msg {
                                crate::portal_empresas::sii_downloader::IngestMessage::Progress { step, fraction } => {
                                    let _ = tx_fwd.send(EtlProgress::Stage {
                                        label: format!("Empresas SII: {step}"),
                                        frac: fraction,
                                    });
                                }
                                crate::portal_empresas::sii_downloader::IngestMessage::Finished { message } => {
                                    let _ = tx_fwd.send(EtlProgress::Log(format!("Empresas SII: {message}")));
                                }
                                crate::portal_empresas::sii_downloader::IngestMessage::Error { error } => {
                                    let _ = tx_fwd.send(EtlProgress::Log(format!("AVISO Empresas SII: {error}")));
                                }
                            }
                        }
                    });
                    let emp_res = if empresas_download {
                        crate::portal_empresas::sii_downloader::download_and_ingest(
                            &paths.empresas_db_path(),
                            &paths.empresas_graph_cache_path(),
                            &paths.empresas_sii_raw_dir(),
                            force,
                            Some(etx),
                            Arc::clone(&cancel),
                        )
                    } else {
                        crate::portal_empresas::sii_downloader::ingest_local_dir(
                            &paths.empresas_db_path(),
                            &paths.empresas_graph_cache_path(),
                            &paths.empresas_sii_raw_dir(),
                            Some(etx),
                            Arc::clone(&cancel),
                        )
                    };
                    let _ = fwd.join();
                    match emp_res {
                        Ok(()) => {
                            emp_done.store(true, Ordering::Release);
                        }
                        Err(e) => {
                            let _ = tx.send(EtlProgress::Log(format!("AVISO Empresas SII: {e}")));
                            if !build_roles && !build_catastro && !build_entorno {
                                let _ = tx.send(EtlProgress::Done {
                                    ok: false,
                                    message: format!("Error en Empresas SII: {e}"),
                                    roles_updated: false,
                                    catastro_updated: false,
                                    entorno_updated: false,
                                });
                                return;
                            }
                        }
                    }
                }

                let _ = tx.send(EtlProgress::Done {
                    ok: true,
                    message: "¡Listo! Datos actualizados correctamente.".into(),
                    roles_updated: roles_updated || build_roles,
                    catastro_updated,
                    entorno_updated: entorno_updated || terreno_updated,
                });
            }));
            if let Err(payload) = res {
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_owned()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "error inesperado".to_owned()
                };
                let _ = tx_panic.send(EtlProgress::Done {
                    ok: false,
                    message: format!("Ocurrió un inconveniente inesperado (el programa sigue estable): {msg}"),
                    roles_updated: false,
                    catastro_updated: false,
                    entorno_updated: false,
                });
            }
        });
    }

    fn spawn_file_copy_job(&mut self, files: Vec<PathBuf>, paths: AppPaths) {
        if files.is_empty() || self.running {
            return;
        }
        self.running = true;
        self.last_error = None;
        self.progress_frac = 0.05;
        self.progress_label = "Copiando archivos seleccionados...".into();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let total = files.len();
            let mut cat_copied = 0usize;
            let mut rem_copied = 0usize;
            for (idx, src) in files.into_iter().enumerate() {
                let fname = src.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let low = fname.to_ascii_lowercase();
                let _ = tx.send(EtlProgress::Stage {
                    label: format!("Copiando archivo ({}/{total}): {fname}", idx + 1),
                    frac: (idx as f32 + 0.5) / (total.max(1) as f32),
                });
                if low.ends_with(".zip") || low.ends_with(".gz") || low.ends_with(".txt") || low.ends_with(".dat") {
                    let _ = fs::create_dir_all(&paths.catastros_dir);
                    if fs::copy(&src, paths.catastros_dir.join(&fname)).is_ok() {
                        cat_copied += 1;
                    }
                } else if low.ends_with(".csv") || low.ends_with(".tsv") || low.ends_with(".json") {
                    let _ = fs::create_dir_all(&paths.entorno_dir);
                    let dst_name = if low.ends_with(".json") {
                        "remates_tgr.json"
                    } else if low.ends_with(".tsv") {
                        "remates_tgr.tsv"
                    } else {
                        "remates_tgr.csv"
                    };
                    // Limpiar variantes anteriores para que siempre prevalezca el archivo recién importado
                    for old in ["remates_tgr.csv", "remates_tgr.tsv", "remates_tgr.json"] {
                        if old != dst_name {
                            let _ = fs::remove_file(paths.entorno_dir.join(old));
                        }
                    }
                    if fs::copy(&src, paths.entorno_dir.join(dst_name)).is_ok() {
                        rem_copied += 1;
                        let _ = tx.send(EtlProgress::Log(format!(
                            "Tabla de remates TGR importada: {fname}"
                        )));
                    }
                }
            }
            let summary = match (cat_copied, rem_copied) {
                (c, r) if c > 0 && r > 0 => format!("Archivos listos: {c} de Catastro SII y {r} de Remates TGR."),
                (c, _) if c > 0 => format!("Se agregaron {c} archivo(s) de Detalle Catastral SII."),
                (_, r) if r > 0 => "Tabla de Remates TGR importada correctamente.".to_owned(),
                _ => "No se encontraron archivos compatibles para importar.".to_owned(),
            };
            let _ = tx.send(EtlProgress::Done {
                ok: true,
                message: summary,
                roles_updated: false,
                catastro_updated: false,
                entorno_updated: false,
            });
        });
    }

    pub fn draw(&mut self, ctx: &egui::Context, paths: &AppPaths) {
        let needs_stats_refresh = self.disk_stats_dirty
            || self
                .disk_stats
                .last_refresh
                .map_or(true, |t| t.elapsed() >= Duration::from_secs(3));
        if needs_stats_refresh {
            self.disk_stats.refresh(paths);
            self.disk_stats_dirty = false;
        }

        // Soporte de arrastrar y soltar archivos sin bloquear la interfaz gráfica
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped.is_empty() && !self.running {
            let files: Vec<PathBuf> = dropped.into_iter().filter_map(|f| f.path).collect();
            self.spawn_file_copy_job(files, paths.clone());
        }

        let card_frame = egui::Frame::new()
            .fill(Color32::from_rgb(20, 27, 38))
            .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(51, 65, 85)))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(14));

        let sel_count = self.selected_count();
        let new_count = self.new_selected_count();
        let has_diff = self.selection_differs_from_loaded();
        let primary_label = if sel_count == COMUNAS.len() {
            format!("🚀 Descargar Todo Chile ({sel_count} comunas)")
        } else if sel_count == 0 {
            "🚀 Descargar, Procesar y Abrir Mapa".to_owned()
        } else if new_count > 0 && !self.loaded_norms.is_empty() {
            format!("🚀 Descargar y Cargar {sel_count} comunas (+{new_count} nuevas)")
        } else {
            format!("🚀 Descargar y Cargar {sel_count} comuna(s) al mapa")
        };

        // === BARRA SUPERIOR FIJA ===
        egui::TopBottomPanel::top("setup_header_bar")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(13, 18, 28))
                    .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(38, 50, 68)))
                    .inner_margin(Margin::symmetric(18, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.heading(
                            RichText::new("Visor de Roles Prediales — Datos y Comunas (Versión 4)")
                                .size(20.0)
                                .color(Color32::from_rgb(241, 245, 249)),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Todo Chile · 16 regiones · {} cargada(s) en mapa · {} seleccionada(s)",
                                self.loaded_norms.len(),
                                sel_count
                            ))
                            .small()
                            .color(Color32::from_rgb(148, 163, 184)),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !self.is_first_run && !self.running && ui.button("✖ Volver al mapa").clicked() {
                            self.open = false;
                        }
                        if !self.running && sel_count > 0 {
                            let top_go = egui::Button::new(
                                RichText::new(format!("🚀 Descargar y Cargar ({sel_count})"))
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(37, 99, 235));
                            if ui.add(top_go).clicked() {
                                self.start_pipeline(paths.clone(), true, true, true, self.download_empresas_sii, true, self.download_terreno_dem || self.download_hidro_dga);
                            }
                        }
                    });
                });
            });

        // === BARRA INFERIOR FIJA (SIEMPRE visible, nunca queda oculta) ===
        egui::TopBottomPanel::bottom("setup_action_bar")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(16, 23, 34))
                    .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(51, 65, 85)))
                    .inner_margin(Margin::symmetric(18, 10)),
            )
            .show(ctx, |ui| {
                if let Some(ref err) = self.last_error {
                    ui.label(
                        RichText::new(format!("⚠ {err}"))
                            .color(Color32::from_rgb(248, 113, 113))
                            .strong(),
                    );
                    ui.add_space(4.0);
                } else if !self.running && has_diff && sel_count > 0 {
                    let hint = if new_count > 0 {
                        format!("Seleccionaste {sel_count} comuna(s) ({new_count} nueva(s) sin descargar). Haz clic en el botón azul para descargar y cargarlas en el mapa.")
                    } else {
                        format!("La selección ({sel_count}) cambió respecto al mapa actual ({}). Haz clic en el botón azul para actualizar.", self.loaded_norms.len())
                    };
                    ui.label(
                        RichText::new(format!("● {hint}"))
                            .small()
                            .strong()
                            .color(Color32::from_rgb(56, 189, 248)),
                    );
                    ui.add_space(4.0);
                }

                if self.running || !self.progress_label.is_empty() {
                    ui.add(
                        egui::ProgressBar::new(self.progress_frac)
                            .show_percentage()
                            .text(&self.progress_label),
                    );
                    ui.add_space(6.0);
                }

                ui.horizontal_wrapped(|ui| {
                    let go_btn = egui::Button::new(
                        RichText::new(&primary_label)
                            .size(14.5)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(37, 99, 235));
                    if ui.add_enabled(!self.running, go_btn).clicked() {
                        self.start_pipeline(paths.clone(), true, true, true, self.download_empresas_sii, true, self.download_terreno_dem || self.download_hidro_dga);
                    }
                    if self.running {
                        let cancel_btn = egui::Button::new(
                            RichText::new("⏹ Cancelar").strong().color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(185, 28, 28));
                        if ui.add(cancel_btn).clicked() {
                            self.cancel_flag.store(true, Ordering::Relaxed);
                            self.progress_label = "Cancelando operación...".into();
                        }
                    } else if !self.is_first_run && paths.has_any_data() {
                        if ui.button("Solo procesar Catastro").clicked() {
                            self.start_pipeline(paths.clone(), false, true, false, false, false, false);
                        }
                        if ui.button("Solo actualizar Entorno / Remates").clicked() {
                            self.start_pipeline(paths.clone(), false, false, true, false, false, false);
                        }
                    }
                });

                if !self.logs.is_empty() {
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical()
                        .id_salt("setup_logs")
                        .max_height(84.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for ln in &self.logs {
                                ui.label(
                                    RichText::new(ln)
                                        .small()
                                        .color(Color32::from_rgb(186, 230, 253)),
                                );
                            }
                        });
                }
            });

        // === PANEL CENTRAL (ocupa únicamente el espacio libre entre header y barra inferior) ===
        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(&ctx.style())
                    .fill(Color32::from_rgb(13, 18, 28))
                    .inner_margin(Margin::symmetric(18, 12)),
            )
            .show(ctx, |ui| {
                // Dos columnas espaciosas
                ui.columns(2, |cols| {
                    // === COLUMNA IZQUIERDA: 1. Regiones y Comunas de Chile ===
                    card_frame.show(&mut cols[0], |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("1. Elige tus Regiones y Comunas")
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(56, 189, 248)),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!("{sel_count} / {} comunas", COMUNAS.len()))
                                        .small()
                                        .strong()
                                        .color(Color32::from_rgb(34, 211, 238)),
                                );
                            });
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.search_comuna)
                                    .hint_text("Buscar comuna (ej. Linares, Puerto Varas, Santiago)...")
                                    .desired_width((ui.available_width() - 170.0).max(120.0)),
                            );
                            if ui.button("Todo Chile").clicked() {
                                self.selected.fill(true);
                                self.last_error = None;
                            }
                            if ui.button("Limpiar").clicked() {
                                self.selected.fill(false);
                            }
                        });
                        ui.add_space(6.0);

                        let q_norm = crate::chile::normalize_name(&self.search_comuna);
                        let total_loaded = COMUNAS
                            .iter()
                            .filter(|c| self.loaded_norms.contains(c.norm))
                            .count();
                        let total_pending = COMUNAS.len().saturating_sub(total_loaded);
                        let inner_h = (ui.available_height() - 56.0).max(200.0);
                        let top_h = if total_loaded == 0 {
                            inner_h
                        } else {
                            (inner_h * 0.56).max(115.0)
                        };
                        let bot_h = (inner_h - top_h).max(95.0);

                        let reg_norms = &self.region_norms;
                        let draw_bucket = |ui: &mut egui::Ui,
                                           selected: &mut [bool],
                                           loaded_norms: &HashSet<String>,
                                           show_loaded: bool,
                                           salt: &str,
                                           max_h: f32,
                                           q_norm: &str| {
                            egui::ScrollArea::vertical()
                                .id_salt(salt)
                                .max_height(max_h)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    let mut any_drawn = false;
                                    for (ri, reg) in REGIONS.iter().enumerate() {
                                        let all_bucket_indices: Vec<usize> = COMUNAS
                                            .iter()
                                            .enumerate()
                                            .filter_map(|(i, c)| {
                                                if c.region_idx as usize != ri {
                                                    return None;
                                                }
                                                let is_l = loaded_norms.contains(c.norm);
                                                if is_l != show_loaded {
                                                    return None;
                                                }
                                                Some(i)
                                            })
                                            .collect();
                                        if all_bucket_indices.is_empty() {
                                            continue;
                                        }
                                        let reg_norm_match = !q_norm.is_empty()
                                            && reg_norms
                                                .get(ri)
                                                .map_or(false, |rn| rn.contains(q_norm));
                                        let vis_indices: Vec<usize> = all_bucket_indices
                                            .iter()
                                            .copied()
                                            .filter(|&i| {
                                                q_norm.is_empty()
                                                    || reg_norm_match
                                                    || COMUNAS[i].norm.contains(q_norm)
                                            })
                                            .collect();
                                        if vis_indices.is_empty() {
                                            continue;
                                        }
                                        any_drawn = true;
                                        let sel_in_bucket = all_bucket_indices
                                            .iter()
                                            .filter(|&&i| selected[i])
                                            .count();
                                        let mut master = sel_in_bucket == all_bucket_indices.len();

                                        ui.horizontal(|ui| {
                                            if ui.checkbox(&mut master, "").changed() {
                                                for &i in &all_bucket_indices {
                                                    selected[i] = master;
                                                }
                                            }
                                            let hdr = if show_loaded {
                                                format!("[{}] {} ({}/{}) ✓", reg.roman, reg.name, sel_in_bucket, all_bucket_indices.len())
                                            } else {
                                                format!("[{}] {} ({}/{})", reg.roman, reg.name, sel_in_bucket, all_bucket_indices.len())
                                            };
                                            egui::CollapsingHeader::new(RichText::new(hdr).strong())
                                                .id_salt(format!("{salt}_reg_{}", reg.roman))
                                                .default_open(!q_norm.is_empty())
                                                .show(ui, |ui| {
                                                    ui.horizontal_wrapped(|ui| {
                                                        for i in vis_indices {
                                                            let cm = &COMUNAS[i];
                                                            let label = if show_loaded {
                                                                format!("{} ✓", cm.name)
                                                            } else {
                                                                cm.name.to_owned()
                                                            };
                                                            ui.checkbox(&mut selected[i], label);
                                                        }
                                                    });
                                                });
                                        });
                                    }
                                    if !any_drawn {
                                        let empty_msg = if show_loaded {
                                            "Todavía no hay comunas descargadas."
                                        } else {
                                            "¡Todas las comunas ya están descargadas!"
                                        };
                                        ui.label(RichText::new(empty_msg).small().weak());
                                    }
                                });
                        };

                        // === CUADRO SUPERIOR: Por descargar / No descargadas ===
                        ui.label(
                            RichText::new(format!("⬇ Por descargar ({total_pending} comunas)"))
                                .small()
                                .strong()
                                .color(Color32::from_rgb(251, 191, 36)),
                        );
                        egui::Frame::new()
                            .fill(Color32::from_rgb(15, 22, 33))
                            .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(45, 58, 78)))
                            .corner_radius(CornerRadius::same(7))
                            .inner_margin(Margin::same(7))
                            .show(ui, |ui| {
                                draw_bucket(
                                    ui,
                                    &mut self.selected,
                                    &self.loaded_norms,
                                    false,
                                    "setup_pending_scroll",
                                    top_h,
                                    &q_norm,
                                );
                            });

                        if total_loaded > 0 {
                            ui.add_space(6.0);
                            // === CUADRO INFERIOR: Ya descargadas / Cargadas en el mapa ===
                            ui.label(
                                RichText::new(format!("✓ Ya descargadas en el mapa ({total_loaded} comunas)"))
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(52, 211, 153)),
                            );
                            egui::Frame::new()
                                .fill(Color32::from_rgb(14, 26, 28))
                                .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(35, 86, 75)))
                                .corner_radius(CornerRadius::same(7))
                                .inner_margin(Margin::same(7))
                                .show(ui, |ui| {
                                    draw_bucket(
                                        ui,
                                        &mut self.selected,
                                        &self.loaded_norms,
                                        true,
                                        "setup_loaded_scroll",
                                        bot_h,
                                        &q_norm,
                                    );
                                });
                        }
                    });

                    // === COLUMNA DERECHA: 2. Catastro ClaveÚnica + 3. Entorno + 4. Remates ===
                    egui::ScrollArea::vertical()
                        .id_salt("setup_right_scroll")
                        .max_height(cols[1].available_height().max(180.0))
                        .auto_shrink([false, false])
                        .show(&mut cols[1], |ui| {
                        card_frame.show(ui, |ui| {
                            ui.label(
                                RichText::new("2. Detalle Catastral Histórico del SII (2018–2026) — ClaveÚnica")
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(52, 211, 153)),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "Opcional pero muy recomendado para ver construcciones, suelos agrícolas, contribuciones e historial de avalúos. Como el SII solicita iniciar sesión con ClaveÚnica o Clave Tributaria:",
                                )
                                .small()
                                .color(Color32::from_rgb(203, 213, 225)),
                            );
                            ui.add_space(4.0);
                            ui.label(RichText::new("• Paso 1: Haz clic en «Ir al Portal del SII» e ingresa con tu ClaveÚnica o RUT.").small());
                            ui.label(RichText::new("• Paso 2: Descarga los archivos nacionales de los semestres que desees consultar (Detalle Catastral y, si quieres ver contribuciones, Rol de Cobro).").small());
                            ui.label(RichText::new("• Paso 3: Arrastra esos archivos descargados sobre esta ventana o usa «Agregar archivos descargados».").small());
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                let portal_btn = egui::Button::new(
                                    RichText::new("🔑 Ir al Portal del SII (ClaveÚnica) ↗").color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(15, 118, 110));
                                if ui.add(portal_btn).clicked() {
                                    AppPaths::open_url(SII_PORTAL_URL);
                                }
                                if ui.add_enabled(!self.running, egui::Button::new("📂 Agregar archivos descargados...")).clicked() {
                                    if let Some(files) = rfd::FileDialog::new()
                                        .add_filter("Archivos del SII", &["zip", "gz", "txt", "dat"])
                                        .pick_files()
                                    {
                                        self.spawn_file_copy_job(files, paths.clone());
                                    }
                                }
                                if ui.button("📁 Ver carpeta guardada").clicked() {
                                    AppPaths::open_in_explorer(&paths.catastros_dir);
                                }
                            });
                            let n_cat = self.disk_stats.n_cat_files;
                            let cat_txt = if n_cat > 0 {
                                format!("✓ {n_cat} archivo(s) de Catastro listos para cruzar con tus comunas")
                            } else {
                                "Todavía no has agregado archivos de Catastro — puedes incorporarlos cuando quieras.".into()
                            };
                            ui.label(
                                RichText::new(cat_txt)
                                    .small()
                                    .color(if n_cat > 0 { Color32::LIGHT_GREEN } else { Color32::from_rgb(148, 163, 184) }),
                            );
                        });

                        ui.add_space(10.0);
                        card_frame.show(ui, |ui| {
                            ui.label(
                                RichText::new("3. Capas Públicas Nacionales y Remates de Tesorería")
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(251, 191, 36)),
                            );
                            ui.add_space(4.0);
                            ui.checkbox(&mut self.download_minvu, "MINVU: Radio Urbano, Planes Reguladores y Áreas de Riesgo");
                            ui.checkbox(&mut self.download_ciren, "CIREN: Catastro Frutícola (último año disponible por región: 2022–2025)");
                            ui.checkbox(&mut self.download_conaf, "CONAF y Medio Ambiente: Humedales, Bosques y Uso Agrícola");
                            ui.horizontal_wrapped(|ui| {
                                ui.checkbox(&mut self.force_redownload, "Volver a descargar todo desde internet");
                                if ui
                                    .add_enabled(!self.running, egui::Button::new("🗑 Limpiar datos temporales"))
                                    .on_hover_text("Borra los archivos temporales de descarga para volver a preparar todo desde cero.")
                                    .clicked()
                                {
                                    match paths.clear_etl_cache() {
                                        Ok(()) => {
                                            self.disk_stats_dirty = true;
                                            self.logs.push("Datos temporales limpiados correctamente.".into());
                                        }
                                        Err(e) => self.last_error = Some(e),
                                    }
                                }
                            });
                            ui.label(
                                RichText::new("✓ Actualización inteligente activa: las comunas y capas que ya tienes listas se abren al instante sin repetir esperas.")
                                    .small()
                                    .color(Color32::from_rgb(134, 239, 172)),
                            );
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("🌐 Ir a Remates Tesorería (TGR) ↗").clicked() {
                                    AppPaths::open_url(TGR_REMATES_URL);
                                }
                                if ui.add_enabled(!self.running, egui::Button::new("📄 Importar tabla de Remates TGR")).clicked() {
                                    if let Some(p) = rfd::FileDialog::new()
                                        .add_filter("Tabla de Remates TGR", &["csv", "tsv", "json"])
                                        .pick_file()
                                    {
                                        self.spawn_file_copy_job(vec![p], paths.clone());
                                    }
                                }
                                if ui.button("📁 Carpeta de datos").clicked() {
                                    AppPaths::open_in_explorer(&paths.data_dir);
                                }
                            });
                            ui.label(
                                RichText::new(format!("Carpeta principal de tus datos: {}", paths.data_dir.display()))
                                    .small()
                                    .weak(),
                            );
                        });

                        ui.add_space(10.0);
                        card_frame.show(ui, |ui| {
                            ui.label(
                                RichText::new("4. Directorio y Dueños de Empresas SII (Portal Empresas)")
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(56, 189, 248)),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "Registro nacional de más de 1,7 millones de sociedades, dueños, socios y porcentajes de participación (2005–2024). Se abre al instante cuando consultas una empresa.",
                                )
                                .small()
                                .color(Color32::from_rgb(203, 213, 225)),
                            );
                            ui.add_space(4.0);
                            let db_mb = self.disk_stats.empresas_db_mb;
                            let bin_mb = self.disk_stats.empresas_bin_mb;
                            let cache_fresh = self.disk_stats.empresas_cache_fresh;
                            let (status_txt, status_col) = match (db_mb, bin_mb, cache_fresh) {
                                (Some(d), Some(b), true) => (
                                    format!("✓ Directorio de empresas listo y al día ({:.0} MB en disco)", d + b),
                                    Color32::from_rgb(52, 211, 153),
                                ),
                                (Some(d), _, false) => (
                                    format!("⚠ Datos de empresas guardados ({d:.0} MB), falta completar la preparación rápida (no requiere volver a descargar)"),
                                    Color32::from_rgb(251, 191, 36),
                                ),
                                _ => (
                                    "Todavía no se ha descargado el directorio de empresas (puedes activarlo aquí).".to_owned(),
                                    Color32::from_rgb(251, 191, 36),
                                ),
                            };
                            ui.label(RichText::new(status_txt).small().color(status_col));
                            ui.add_space(4.0);
                            ui.checkbox(
                                &mut self.download_empresas_sii,
                                "Incluir descarga o actualización de Empresas y Socios SII (2005–2024)",
                            );
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                let emp_label = if cache_fresh && !self.force_redownload {
                                    "✓ Verificar Empresas SII"
                                } else {
                                    "⬇ Descargar / Actualizar Empresas SII"
                                };
                                let emp_btn = egui::Button::new(
                                    RichText::new(emp_label).color(Color32::WHITE),
                                )
                                .fill(if cache_fresh && !self.force_redownload {
                                    Color32::from_rgb(16, 118, 92)
                                } else {
                                    Color32::from_rgb(14, 116, 144)
                                });
                                if ui
                                    .add_enabled(!self.running, emp_btn)
                                    .on_hover_text("Descarga del SII solo lo que falte y deja lista la búsqueda instantánea de sociedades.")
                                    .clicked()
                                {
                                    self.start_pipeline(paths.clone(), false, false, false, true, true, false);
                                }
                                if ui
                                    .add_enabled(!self.running, egui::Button::new("🔄 Preparar desde archivos guardados"))
                                    .on_hover_text("Construye el directorio usando los archivos del SII que ya tienes descargados en el computador, sin usar internet.")
                                    .clicked()
                                {
                                    self.start_pipeline(paths.clone(), false, false, false, true, false, false);
                                }
                                if ui.button("📁 Ver archivos descargados").clicked() {
                                    AppPaths::open_in_explorer(&paths.empresas_sii_raw_dir());
                                }
                            });
                        });

                        ui.add_space(10.0);
                        card_frame.show(ui, |ui| {
                            ui.label(
                                RichText::new("5. Relieve, Pendiente del Terreno y Ríos (MOP / DGA)")
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(134, 239, 172)),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "Descarga automática del relieve satelital de 30 metros y de la red oficial de ríos y esteros de Chile únicamente para las comunas que tengas cargadas.",
                                )
                                .small()
                                .color(Color32::from_rgb(203, 213, 225)),
                            );
                            if self.disk_stats.active_len > 0 {
                                let act_n = self.disk_stats.active_len;
                                let nt = self.disk_stats.terreno_count;
                                let nh = self.disk_stats.hidro_count;
                                ui.label(
                                    RichText::new(format!(
                                        "Cobertura actual: {nt}/{act_n} comunas con Relieve · {nh}/{act_n} comunas con Ríos y Esteros",
                                    ))
                                    .small()
                                    .color(if nt == act_n && nh == act_n {
                                        Color32::from_rgb(52, 211, 153)
                                    } else {
                                        Color32::from_rgb(251, 191, 36)
                                    }),
                                );
                            }
                            ui.checkbox(
                                &mut self.download_terreno_dem,
                                "Calcular pendiente, porcentaje plano (<15°), altitud, orientación solar y sombreado de cerros",
                            );
                            ui.checkbox(
                                &mut self.download_hidro_dga,
                                "Incluir red oficial de ríos/esteros y distancia al curso de agua más cercano (MOP/DGA)",
                            );
                            ui.horizontal_wrapped(|ui| {
                                let terr_btn = egui::Button::new(
                                    RichText::new("⬇ Actualizar Relieve y Ríos").color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(15, 118, 110));
                                let can_run = !self.running && (self.download_terreno_dem || self.download_hidro_dga);
                                if ui.add_enabled(can_run, terr_btn).clicked() {
                                    self.start_pipeline(paths.clone(), false, false, false, false, false, true);
                                }
                            });
                            ui.label(
                                RichText::new(crate::terreno::COPERNICUS_ATTRIBUTION)
                                    .small()
                                    .weak(),
                            );
                        });

                        ui.add_space(10.0);
                        card_frame.show(ui, |ui| {
                            ui.label(
                                RichText::new("6. Cruce de RUT y Propietarios (Sin conexión)")
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(56, 189, 248)),
                            );
                            ui.add_space(4.0);
                            let n_links = self.disk_stats.rut_links;
                            let n_ruts = self.disk_stats.unique_ruts;
                            ui.label(
                                RichText::new(format!(
                                    "Registros guardados: {n_links} roles asociados a un RUT · {n_ruts} RUT distintos (permite ver todas las propiedades de una persona o sociedad)."
                                ))
                                .small()
                                .color(if n_links > 0 {
                                    Color32::from_rgb(52, 211, 153)
                                } else {
                                    Color32::from_rgb(251, 191, 36)
                                }),
                            );
                            ui.label(
                                RichText::new(
                                    "Cruza tus datos guardados en menos de un segundo sin consultar internet: respeta siempre los nombres que hayas escrito y tu carpeta Conocidos, dejando todo listo para buscar, filtrar y exportar a Excel.",
                                )
                                .small()
                                .weak(),
                            );
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                let m_btn = egui::Button::new(
                                    RichText::new("🔄 Cruzar RUT y Empresas guardadas").color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(14, 116, 144));
                                if ui.add_enabled(!self.running, m_btn).clicked() {
                                    self.pending_batch_rut_match = true;
                                    self.disk_stats_dirty = true;
                                }
                                if ui
                                    .add_enabled(!self.running, egui::Button::new("📄 Importar planilla (ROL;RUT;Nombre)"))
                                    .on_hover_text("Acepta archivos CSV o texto con formato COMUNA-MANZANA-PREDIO;RUT;NOMBRE")
                                    .clicked()
                                {
                                    if let Some(p) = rfd::FileDialog::new()
                                        .add_filter("Planilla de RUT", &["csv", "tsv", "txt"])
                                        .pick_file()
                                    {
                                        self.pending_csv_rut_import = Some(p);
                                        self.disk_stats_dirty = true;
                                    }
                                }
                            });
                            if !self.folder_choices_cache.is_empty() {
                                ui.add_space(6.0);
                                ui.separator();
                                ui.label(
                                    RichText::new("Consulta automática por carpeta (máx. 50 roles nuevos por vez):")
                                        .small()
                                        .strong()
                                        .color(Color32::from_rgb(251, 191, 36)),
                                );
                                ui.label(
                                    RichText::new("Omite los roles ya consultados, guarda cada resultado al instante y se detiene sola de forma segura si el portal del SII pide esperar.")
                                        .small()
                                        .weak(),
                                );
                                if self.batch_vicana_folder.is_empty() {
                                    if let Some((f0, _)) = self.folder_choices_cache.first() {
                                        self.batch_vicana_folder = f0.clone();
                                    }
                                }
                                ui.horizontal_wrapped(|ui| {
                                    egui::ComboBox::from_id_salt("batch_vicana_folder_combo")
                                        .selected_text(if self.batch_vicana_folder.is_empty() {
                                            "Elegir carpeta…".to_owned()
                                        } else {
                                            self.batch_vicana_folder.clone()
                                        })
                                        .width(200.0)
                                        .show_ui(ui, |ui| {
                                            for (fname, cnt) in &self.folder_choices_cache {
                                                ui.selectable_value(
                                                    &mut self.batch_vicana_folder,
                                                    fname.clone(),
                                                    format!("{fname} ({cnt} roles)"),
                                                );
                                            }
                                        });
                                    let b_btn = egui::Button::new(
                                        RichText::new("🔍 Consultar carpeta (máx. 50)").color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(180, 83, 9));
                                    if ui
                                        .add_enabled(!self.running && !self.batch_vicana_folder.is_empty(), b_btn)
                                        .clicked()
                                    {
                                        self.pending_batch_vicana_folder = Some(self.batch_vicana_folder.clone());
                                        self.disk_stats_dirty = true;
                                    }
                                });
                            }
                        });

                        ui.add_space(10.0);
                        card_frame.show(ui, |ui| {
                            ui.label(
                                RichText::new("7. Clases de Suelo Agrícola CIREN (I a VIII)")
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(132, 204, 22)),
                            );
                            ui.add_space(3.0);
                            if self.disk_stats.active_len > 0 {
                                let act_n = self.disk_stats.active_len;
                                let ns = self.disk_stats.soil_count;
                                ui.label(
                                    RichText::new(format!(
                                        "Cobertura: {ns}/{act_n} comunas listas (descarga únicamente las comunas que falten).",
                                    ))
                                    .small()
                                    .color(if ns == act_n {
                                        Color32::from_rgb(52, 211, 153)
                                    } else {
                                        Color32::from_rgb(251, 191, 36)
                                    }),
                                );
                            }
                            ui.label(
                                RichText::new("Fuente oficial CIREN / Ministerio de Agricultura. Permite filtrar suelos arables clases I a IV y ver la calidad de suelo coloreada sobre el mapa.")
                                    .small()
                                    .weak(),
                            );
                            if ui
                                .add_enabled(
                                    !self.running,
                                    egui::Button::new(RichText::new("⬇ Descargar / Actualizar Suelos CIREN").color(Color32::WHITE))
                                        .fill(Color32::from_rgb(63, 98, 18)),
                                )
                                .on_hover_text("Descarga oficial por comuna desde CIREN (omite automáticamente las comunas que ya están al día)")
                                .clicked()
                            {
                                self.pending_download_suelos = true;
                            }
                        });

                        ui.add_space(10.0);
                        card_frame.show(ui, |ui| {
                            ui.label(
                                RichText::new("8. Horas Frío y Riesgo de Heladas")
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(125, 211, 252)),
                            );
                            ui.add_space(3.0);
                            if self.disk_stats.active_len > 0 {
                                let act_n = self.disk_stats.active_len;
                                let nc = self.disk_stats.clima_count;
                                ui.label(
                                    RichText::new(format!(
                                        "Cobertura: {nc}/{act_n} comunas listas (promedio climático de 5 años, 2021–2025).",
                                    ))
                                    .small()
                                    .color(if nc == act_n {
                                        Color32::from_rgb(52, 211, 153)
                                    } else {
                                        Color32::from_rgb(251, 191, 36)
                                    }),
                                );
                            }
                            ui.label(
                                RichText::new("Automático y gratuito: calcula Horas Frío para frutales, días de helada al año y heladas tardías de primavera ajustadas según la altitud de cada predio.")
                                    .small()
                                    .weak(),
                            );
                            if ui
                                .add_enabled(
                                    !self.running,
                                    egui::Button::new(RichText::new("⬇ Descargar Horas Frío y Heladas").color(Color32::WHITE))
                                        .fill(Color32::from_rgb(3, 105, 161)),
                                )
                                .on_hover_text("Descarga histórica automática para las comunas del mapa (omite las comunas que ya están guardadas)")
                                .clicked()
                            {
                                self.pending_download_clima = true;
                            }
                        });
                    });
                });
            });
    }
}
