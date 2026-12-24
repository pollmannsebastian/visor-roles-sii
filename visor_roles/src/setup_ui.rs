//! Ventana Inicial / Gestor de Datos y Configuración (100% gráfica, cero terminal).
//!
//! Permite al usuario final elegir cualquier Región, Comuna o Todo Chile, seguir la guía
//! paso a paso de descarga de Detalle Catastral SII con **ClaveÚnica**, activar capas
//! nacionales de Entorno (MINVU, CIREN, CONAF, MMA), importar Remates TGR o KML/KMZ
//! y ejecutar el pipeline nativo en Rust con barra de progreso en vivo.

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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;

const SII_PORTAL_URL: &str = "https://www4.sii.cl/sismunInternet6/?caller=DETALLE_CAT_Y_ROL_COBRO";
const TGR_REMATES_URL: &str = "https://remates.tgr.cl/remates/inicio";

pub struct SetupState {
    pub open: bool,
    pub is_first_run: bool,
    pub selected: Vec<bool>, // paralelo a chile::COMUNAS
    pub loaded_norms: HashSet<String>,
    pub search_comuna: String,
    pub download_minvu: bool,
    pub download_ciren: bool,
    pub download_conaf: bool,
    pub force_redownload: bool,
    pub running: bool,
    pub cancel_flag: Arc<AtomicBool>,
    pub progress_label: String,
    pub progress_frac: f32,
    pub logs: Vec<String>,
    pub last_error: Option<String>,
    pub rx: Option<Receiver<EtlProgress>>,
    pub pending_reload: bool,
    pub release_catastro_handle: bool,
}

impl SetupState {
    pub fn new(is_first_run: bool, _preselected_codes: &[u32]) -> Self {
        Self {
            open: is_first_run,
            is_first_run,
            selected: vec![false; COMUNAS.len()],
            loaded_norms: HashSet::new(),
            search_comuna: String::new(),
            download_minvu: true,
            download_ciren: true,
            download_conaf: true,
            force_redownload: false,
            running: false,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            progress_label: String::new(),
            progress_frac: 0.0,
            logs: Vec::new(),
            last_error: None,
            rx: None,
            pending_reload: false,
            release_catastro_handle: false,
        }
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
                        if self.logs.len() > 200 {
                            self.logs.remove(0);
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
                        self.progress_frac = if ok { 1.0 } else { self.progress_frac };
                        self.progress_label = message.clone();
                        if ok {
                            self.last_error = None;
                            if roles_updated || catastro_updated || entorno_updated {
                                should_reload = true;
                            }
                        } else {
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

    fn start_pipeline(&mut self, paths: AppPaths, build_roles: bool, build_catastro: bool, build_entorno: bool) {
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
        self.progress_label = "Iniciando pipeline...".into();
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&self.cancel_flag);

        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let force = self.force_redownload;
        let use_minvu = self.download_minvu;
        let use_ciren = self.download_ciren;
        let use_conaf = self.download_conaf;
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
                                message: format!("Error construyendo shards SII: {e}"),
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
                                    let _ = tx.send(EtlProgress::Log(format!("AVISO Catastro: {e}")));
                                }
                            }
                        } else {
                            let _ = tx.send(EtlProgress::Log("Sin archivos de Catastro SII en carpeta catastros/ (omitido).".into()));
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
                                let _ = tx.send(EtlProgress::Log(format!("AVISO Entorno: {e}")));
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
                                    let _ = tx.send(EtlProgress::Log(format!("AVISO Catastro: {e}")));
                                }
                            }
                        } else {
                            let _ = tx.send(EtlProgress::Log("Sin archivos de Catastro SII en carpeta catastros/ (omitido).".into()));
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
                                let _ = tx.send(EtlProgress::Log(format!("AVISO Entorno nacional: {e}")));
                            }
                        }
                    }
                }

                let _ = tx.send(EtlProgress::Done {
                    ok: true,
                    message: "¡Listo! Datos actualizados correctamente.".into(),
                    roles_updated: roles_updated || build_roles,
                    catastro_updated,
                    entorno_updated,
                });
            }));
            if let Err(payload) = res {
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_owned()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "panic desconocido".to_owned()
                };
                let _ = tx_panic.send(EtlProgress::Done {
                    ok: false,
                    message: format!("Error interno recuperado (la app sigue estable): {msg}"),
                    roles_updated: false,
                    catastro_updated: false,
                    entorno_updated: false,
                });
            }
        });
    }

    pub fn draw(&mut self, ctx: &egui::Context, paths: &AppPaths) {
        // Soporte de arrastrar y soltar ZIP/GZ directamente sobre la ventana
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped.is_empty() && !self.running {
            let mut copied = 0usize;
            for f in dropped {
                if let Some(src) = f.path {
                    let fname = src.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let low = fname.to_ascii_lowercase();
                    if low.ends_with(".zip") || low.ends_with(".gz") || low.ends_with(".txt") {
                        let _ = fs::create_dir_all(&paths.catastros_dir);
                        if fs::copy(&src, paths.catastros_dir.join(&fname)).is_ok() {
                            copied += 1;
                        }
                    } else if low.ends_with(".csv") || low.ends_with(".tsv") || low.ends_with(".json") {
                        let _ = fs::create_dir_all(&paths.entorno_dir);
                        if fs::copy(&src, paths.remates_csv()).is_ok() {
                            self.logs.push(format!("Importado remates TGR: {fname}"));
                        }
                    }
                }
            }
            if copied > 0 {
                self.logs.push(format!("Copiados {copied} archivo(s) a la carpeta de Catastro SII."));
            }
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
                            RichText::new("Visor de Roles Prediales — Datos y Comunas (V3 Nacional)")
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
                                self.start_pipeline(paths.clone(), true, true, true);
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
                        self.start_pipeline(paths.clone(), true, true, true);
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
                            self.start_pipeline(paths.clone(), false, true, false);
                        }
                        if ui.button("Solo actualizar Entorno / Remates").clicked() {
                            self.start_pipeline(paths.clone(), false, false, true);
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
                                        .monospace()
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
                                        let vis_indices: Vec<usize> = all_bucket_indices
                                            .iter()
                                            .copied()
                                            .filter(|&i| {
                                                q_norm.is_empty()
                                                    || COMUNAS[i].norm.contains(q_norm)
                                                    || reg.name.to_ascii_uppercase().contains(q_norm)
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
                                RichText::new("2. Detalle Catastral SII (2018–2026) — ClaveÚnica")
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(52, 211, 153)),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "Este paso es opcional pero recomendado para ver construcciones, suelos agrícolas, contribuciones e historial de avalúos. El SII requiere iniciar sesión con tu ClaveÚnica o RUT + Clave Tributaria:",
                                )
                                .small()
                                .color(Color32::from_rgb(203, 213, 225)),
                            );
                            ui.add_space(4.0);
                            ui.label(RichText::new("• Paso 1: Haz clic en el botón de abajo e inicia sesión en sismunInternet6.").small());
                            ui.label(RichText::new("• Paso 2: Descarga los archivos nacionales de los semestres que quieras:").small());
                            ui.label(
                                RichText::new("   - BRORGA2441_NAC_AAAA_S.zip  (Detalle Catastral Agríc./No Agríc.)\n   - BRTMPNACROL_NAC_AAAA_S.gz   (Rol de Cobro, opcional)")
                                    .small()
                                    .monospace()
                                    .color(Color32::from_rgb(165, 243, 252)),
                            );
                            ui.label(RichText::new("• Paso 3: Arrastra esos archivos a esta ventana o usa 'Seleccionar archivos'.").small());
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                let portal_btn = egui::Button::new(
                                    RichText::new("🔑 Ir al Portal SII (ClaveÚnica) ↗").color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(15, 118, 110));
                                if ui.add(portal_btn).clicked() {
                                    AppPaths::open_url(SII_PORTAL_URL);
                                }
                                if ui.button("📂 Seleccionar ZIP / GZ...").clicked() {
                                    if let Some(files) = rfd::FileDialog::new()
                                        .add_filter("Archivos SII", &["zip", "gz", "txt", "dat"])
                                        .pick_files()
                                    {
                                        let _ = fs::create_dir_all(&paths.catastros_dir);
                                        let mut n = 0;
                                        for src in files {
                                            let dst = paths.catastros_dir.join(src.file_name().unwrap_or_default());
                                            if fs::copy(&src, &dst).is_ok() { n += 1; }
                                        }
                                        self.logs.push(format!("Agregados {n} archivo(s) de Catastro SII."));
                                    }
                                }
                                if ui.button("📁 Abrir carpeta").clicked() {
                                    AppPaths::open_in_explorer(&paths.catastros_dir);
                                }
                            });
                            let n_cat = count_raw_catastro_files(&paths.catastros_dir);
                            let cat_txt = if n_cat > 0 {
                                format!("✓ {n_cat} archivo(s) detectados en catastros/ (se procesarán automáticamente)")
                            } else {
                                "Sin archivos de catastro todavía — puedes cargarlos manualmente más adelante.".into()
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
                                RichText::new("3. Capas Públicas Nacionales y Remates TGR")
                                    .size(15.5)
                                    .strong()
                                    .color(Color32::from_rgb(251, 191, 36)),
                            );
                            ui.add_space(4.0);
                            ui.checkbox(&mut self.download_minvu, "MINVU: Radio Urbano, PRC y Áreas de Riesgo (Todo Chile)");
                            ui.checkbox(&mut self.download_ciren, "CIREN: Catastro Frutícola (último año por región: 2022–2025)");
                            ui.checkbox(&mut self.download_conaf, "CONAF/MMA: Humedales, Bosques y Uso Agrícola (14 regiones)");
                            ui.horizontal_wrapped(|ui| {
                                ui.checkbox(&mut self.force_redownload, "Forzar redescarga (ignorar caché local)");
                                if ui
                                    .add_enabled(!self.running, egui::Button::new("🗑 Limpiar caché ETL"))
                                    .on_hover_text("Borra cache_etl/ (comunas parseadas, recortes de catastro y respuestas HTTP) para reprocesar todo desde cero")
                                    .clicked()
                                {
                                    match paths.clear_etl_cache() {
                                        Ok(()) => self.logs.push("Caché ETL limpiada correctamente.".into()),
                                        Err(e) => self.last_error = Some(e),
                                    }
                                }
                            });
                            ui.label(
                                RichText::new("✓ Caché incremental activo: las comunas, recortes regionales de Catastro y capas de Entorno ya procesadas se reutilizan al instante.")
                                    .small()
                                    .color(Color32::from_rgb(134, 239, 172)),
                            );
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("🌐 Abrir remates.tgr.cl ↗").clicked() {
                                    AppPaths::open_url(TGR_REMATES_URL);
                                }
                                if ui.button("📄 Importar CSV Remates TGR").clicked() {
                                    if let Some(p) = rfd::FileDialog::new()
                                        .add_filter("Tabla TGR", &["csv", "tsv", "json"])
                                        .pick_file()
                                    {
                                        let _ = fs::create_dir_all(&paths.entorno_dir);
                                        if fs::copy(&p, paths.remates_csv()).is_ok() {
                                            self.logs.push("CSV de remates TGR importado correctamente.".into());
                                        }
                                    }
                                }
                                if ui.button("📁 Carpeta de datos").clicked() {
                                    AppPaths::open_in_explorer(&paths.data_dir);
                                }
                            });
                            ui.label(
                                RichText::new(format!("Datos guardados en: {}", paths.data_dir.display()))
                                    .small()
                                    .weak(),
                            );
                        });
                    });
                });
            });
    }
}
