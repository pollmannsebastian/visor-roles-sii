//! Floating top-right technical HUD window with SII company profile,
//! interactive historical `egui::Painter` charts, and clickable ownership lists.

use crate::portal_empresas::graph_index::GraphIndex;
use crate::portal_empresas::models::{
    format_int, tier_color, tramo_capital_label, tramo_ventas_label, tramo_ventas_midpoint_uf,
    tramo_ventas_short, CompanyDetail, YearlyRecord,
};
use crate::portal_empresas::theme;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, ScrollArea, Sense, Stroke,
    StrokeKind, Vec2,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartTab {
    Ventas,
    Trabajadores,
    Capital,
}

impl Default for ChartTab {
    fn default() -> Self {
        Self::Ventas
    }
}

/// Propiedad resumida dentro del portafolio de un RUT (empresa o persona natural).
#[derive(Clone, Debug)]
pub struct OwnerPropertySummary {
    pub prop_idx: u32,
    pub rol_completo: String,
    pub comuna: String,
    pub destino: &'static str,
    pub avaluo: u64,
    pub area_m2: f32,
}

/// Consolidado de propiedades asociadas a un RUT (o a un grupo completo de RUTs) en el mapa actual.
#[derive(Clone, Debug)]
pub struct OwnerPortfolio {
    pub rut_num: u32,
    pub group_ruts: Vec<u32>,
    pub group_label: String,
    pub total_roles: usize,
    pub total_avaluo: u64,
    pub total_area_m2: f32,
    pub comunas_summary: String,
    pub props: Vec<OwnerPropertySummary>,
}

/// Vista de un vínculo manual societario/grupo para mostrar y editar en el HUD.
#[derive(Clone, Debug)]
pub struct ManualEdgeItem {
    pub sociedad_rut: u32,
    pub socio_rut: u32,
    pub other_rut: u32,
    pub other_label: String,
    pub pct: Option<f32>,
    pub is_socio_of_current: bool,
}

/// Estado temporal editable para la ficha de entidad / persona natural y vínculos de grupo.
#[derive(Default, Clone)]
pub struct EntityEditorDraft {
    pub rut_num: u32,
    pub name: String,
    pub notes: String,
    pub add_partner_rut: String,
    pub add_partner_pct: String,
    pub add_as_socio: bool, // true: el RUT ingresado es socio DE este nodo; false: este nodo es socio DEL RUT ingresado
}

#[derive(Default)]
pub struct HudAction {
    pub jump_to_node: Option<u32>,
    pub jump_to_rut: Option<u32>,
    pub expand_socios: Option<u32>,
    pub expand_participaciones: Option<u32>,
    pub center_node: Option<u32>,
    pub focus_property_idx: Option<u32>,
    pub filter_map_by_rut: Option<u32>,
    pub filter_map_by_ruts: Option<(String, Vec<u32>)>,
    pub save_entity: Option<(u32, String, String)>,
    pub add_edge: Option<(u32, u32, Option<f32>)>,
    pub remove_edge: Option<(u32, u32)>,
}

#[allow(clippy::too_many_arguments)]
pub fn show_detail_hud(
    ctx: &egui::Context,
    open: &mut bool,
    index: &GraphIndex,
    selected_id: Option<u32>,
    detail: Option<&CompanyDetail>,
    detail_loading: bool,
    chart_tab: &mut ChartTab,
    portfolio: Option<&OwnerPortfolio>,
    group_portfolio: Option<&OwnerPortfolio>,
    manual_edges: &[ManualEdgeItem],
    draft: &mut EntityEditorDraft,
    show_props_list: &mut bool,
) -> HudAction {
    let mut action = HudAction::default();
    if !*open {
        return action;
    }
    let Some(node_id) = selected_id else {
        return action;
    };

    let screen = ctx.screen_rect();
    let default_w = 408.0_f32;
    let default_pos = Pos2::new((screen.max.x - default_w - 14.0).max(20.0), 56.0);

    egui::Window::new(RichText::new("Ficha Societaria & SII").size(12.5).strong().color(theme::ACCENT_FOCUS))
        .id(egui::Id::new("portal_empresas_detail_hud"))
        .open(open)
        .default_pos(default_pos)
        .default_size([default_w, (screen.height() - 100.0).clamp(400.0, 650.0)])
        .min_width(320.0)
        .min_height(260.0)
        .resizable(true)
        .collapsible(true)
        .frame(
            egui::Frame::NONE
                .fill(theme::BG_CARD)
                .stroke(Stroke::new(1.0_f32, theme::BORDER_CARD))
                .corner_radius(CornerRadius::same(theme::RADIUS_WINDOW))
                .inner_margin(egui::Margin::same(theme::WINDOW_MARGIN)),
        )
        .show(ctx, |ui| {
            ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let is_comp = index.is_company(node_id);
                let tramo = index.tramo_ventas[node_id as usize];
                let rut_fmt = index.rut_formatted(node_id);

                // Header block
                ui.label(
                    RichText::new(index.display_name(node_id))
                        .size(15.0)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(format!("RUT {}", rut_fmt)).size(11.5).color(theme::TEXT_SECONDARY));
                    if is_comp {
                        theme::badge(ui, tramo_ventas_short(tramo as i32), tier_color(tramo));
                        if index.is_vigente(node_id) {
                            theme::badge(ui, "Vigente", theme::ACCENT_SUCCESS);
                        } else {
                            theme::badge(ui, "Término de giro", theme::TEXT_ERROR);
                        }
                    } else {
                        theme::badge(ui, "Socio / Persona", theme::ACCENT_TEAL);
                    }
                });

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    let n_soc = index.in_degree(node_id);
                    let n_par = index.out_degree(node_id);
                    if n_soc > 0 && theme::cta_btn(ui, &format!("↑ Socios ({})", n_soc)).clicked() {
                        action.expand_socios = Some(node_id);
                    }
                    if n_par > 0 && theme::toggle_btn(ui, false, &format!("↓ Participa ({})", n_par), theme::TOGGLE_ACTIVE).clicked() {
                        action.expand_participaciones = Some(node_id);
                    }
                    if ui.button(RichText::new("Centrar").size(11.0)).clicked() {
                        action.center_node = Some(node_id);
                    }
                    if !rut_fmt.is_empty()
                        && ui
                            .button(RichText::new("🔎 NombreRutYFirma ↗").size(11.0))
                            .on_hover_text(format!("Consultar RUT {rut_fmt} en nombrerutyfirma.com"))
                            .clicked()
                    {
                        crate::paths::AppPaths::open_url(&super::models::nombrefirma_url_from_formatted(&rut_fmt));
                    }
                });

                ui.add_space(8.0);

                // Compact KPI grid
                theme::sub_frame().show(ui, |ui| {
                    let workers = index.n_trabajadores[node_id as usize];
                    let cap_t = index.tramo_capital[node_id as usize];
                    let anio = index.ultimo_anio[node_id as usize];
                    ui.columns(2, |cols| {
                        cols[0].label(RichText::new("TRAMO VENTAS").size(9.5).color(theme::TEXT_MUTED));
                        cols[0].label(
                            RichText::new(if tramo > 0 { tramo_ventas_label(tramo as i32) } else { "S/I" })
                                .size(11.5)
                                .strong()
                                .color(theme::ACCENT_FOCUS),
                        );
                        cols[0].add_space(4.0);
                        cols[0].label(RichText::new("CAPITAL PROPIO +").size(9.5).color(theme::TEXT_MUTED));
                        cols[0].label(
                            RichText::new(if cap_t > 0 { format!("Tramo {}", cap_t) } else { "S/I".to_string() })
                                .size(11.5)
                                .strong()
                                .color(theme::ACCENT_AMBER),
                        );

                        cols[1].label(RichText::new("TRABAJADORES").size(9.5).color(theme::TEXT_MUTED));
                        cols[1].label(
                            RichText::new(if is_comp { format_int(workers as i64) } else { "—".into() })
                                .size(11.5)
                                .strong()
                                .color(theme::ACCENT_SUCCESS),
                        );
                        cols[1].add_space(4.0);
                        cols[1].label(RichText::new("ÚLTIMO AÑO SII").size(9.5).color(theme::TEXT_MUTED));
                        cols[1].label(
                            RichText::new(if anio > 0 { anio.to_string() } else { "—".into() })
                                .size(11.5)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                    });
                });

                ui.add_space(8.0);

                // Consolidado de propiedades en el mapa (avalúo total, superficie total y listado interactivo)
                if let Some(pf) = portfolio {
                    draw_portfolio_section(ui, pf, "Propiedades en mapa", false, show_props_list, &mut action);
                    ui.add_space(6.0);
                }
                if let Some(gpf) = group_portfolio {
                    if gpf.group_ruts.len() > 1 {
                        draw_portfolio_section(ui, gpf, "Consolidado Grupo (con vínculos)", true, show_props_list, &mut action);
                        ui.add_space(6.0);
                    }
                }
                draw_entity_and_group_editor(ui, manual_edges, draft, &mut action);
                ui.add_space(8.0);

                // Historical chart section (loaded lazily from SQLite)
                if detail_loading {
                    theme::sub_frame().show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new("Cargando historial SII…").size(11.5).color(theme::TEXT_MUTED));
                        });
                    });
                } else if let Some(d) = detail {
                    if !d.history.is_empty() {
                        theme::sub_frame().show(ui, |ui| {
                            ui.horizontal(|ui| {
                                theme::section_title(ui, "Evolución Histórica");
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if theme::toggle_btn(ui, *chart_tab == ChartTab::Capital, "Capital", theme::TOGGLE_AMBER).clicked() {
                                        *chart_tab = ChartTab::Capital;
                                    }
                                    if theme::toggle_btn(ui, *chart_tab == ChartTab::Trabajadores, "Trab.", theme::ACCENT_TEAL_DARK).clicked() {
                                        *chart_tab = ChartTab::Trabajadores;
                                    }
                                    if theme::toggle_btn(ui, *chart_tab == ChartTab::Ventas, "Ventas", theme::TOGGLE_ACTIVE).clicked() {
                                        *chart_tab = ChartTab::Ventas;
                                    }
                                });
                            });
                            ui.add_space(4.0);
                            draw_history_chart(ui, &d.history, *chart_tab);
                        });
                        ui.add_space(8.0);
                    }
                }

                // Instant CSR Ownership Lists
                let socios: Vec<(u32, Option<f32>)> = index.socios(node_id).collect();
                ui.collapsing(
                    RichText::new(format!("Socios / Dueños ({})", socios.len()))
                        .size(12.0)
                        .strong()
                        .color(theme::ACCENT_FOCUS),
                    |ui| {
                        if socios.is_empty() {
                            ui.label(RichText::new("Sin socios declarados en SII.").size(11.0).color(theme::TEXT_MUTED));
                        } else {
                            for (sid, pct) in socios.iter().take(60) {
                                ui.horizontal(|ui| {
                                    let ptxt = pct
                                        .map(|p| format!("{:.1}%", p))
                                        .unwrap_or_else(|| "S/%".into());
                                    theme::badge(ui, &ptxt, if pct.is_some() { theme::ACCENT_AMBER } else { theme::TEXT_MUTED });
                                    let label = truncate(index.display_name(*sid), 30);
                                    if ui.link(RichText::new(label).size(11.2).color(theme::TEXT_PRIMARY)).clicked() {
                                        action.jump_to_node = Some(*sid);
                                    }
                                });
                            }
                        }
                    },
                );

                let parts: Vec<(u32, Option<f32>)> = index.participaciones(node_id).collect();
                ui.collapsing(
                    RichText::new(format!("Participa en sociedades ({})", parts.len()))
                        .size(12.0)
                        .strong()
                        .color(theme::ACCENT_TEAL),
                    |ui| {
                        if parts.is_empty() {
                            ui.label(RichText::new("No figura como socia en otras empresas.").size(11.0).color(theme::TEXT_MUTED));
                        } else {
                            for (tid, pct) in parts.iter().take(60) {
                                ui.horizontal(|ui| {
                                    let ptxt = pct
                                        .map(|p| format!("{:.1}%", p))
                                        .unwrap_or_else(|| "S/%".into());
                                    theme::badge(ui, &ptxt, if pct.is_some() { theme::ACCENT_TEAL } else { theme::TEXT_MUTED });
                                    let label = truncate(index.display_name(*tid), 30);
                                    if ui.link(RichText::new(label).size(11.2).color(theme::TEXT_PRIMARY)).clicked() {
                                        action.jump_to_node = Some(*tid);
                                    }
                                });
                            }
                        }
                    },
                );

                // Detailed metadata + yearly table from SQLite
                if let Some(d) = detail {
                    ui.add_space(4.0);
                    ui.collapsing(
                        RichText::new("Actividad y Ubicación")
                            .size(12.0)
                            .strong()
                            .color(theme::TEXT_SECONDARY),
                        |ui| {
                            kv_row(ui, "Rubro", &d.rubro);
                            kv_row(ui, "Subrubro", &d.subrubro);
                            kv_row(ui, "Actividad", &d.actividad_economica);
                            kv_row(ui, "Comuna", &format!("{} ({})", d.comuna, d.region));
                            kv_row(ui, "Inicio act.", &d.fecha_inicio_actividades);
                            kv_row(ui, "Capital +", tramo_capital_label(d.tramo_capital_positivo));
                        },
                    );

                    if !d.history.is_empty() {
                        ui.collapsing(
                            RichText::new(format!("Historial Anual ({} años)", d.history.len()))
                                .size(12.0)
                                .strong()
                                .color(theme::TEXT_SECONDARY),
                            |ui| {
                                egui::Grid::new("hud_hist_grid")
                                    .striped(true)
                                    .spacing([12.0, 4.0])
                                    .show(ui, |ui| {
                                        ui.label(RichText::new("Año").size(10.5).strong().color(theme::TEXT_MUTED));
                                        ui.label(RichText::new("Ventas").size(10.5).strong().color(theme::TEXT_MUTED));
                                        ui.label(RichText::new("Trab.").size(10.5).strong().color(theme::TEXT_MUTED));
                                        ui.label(RichText::new("Cap+").size(10.5).strong().color(theme::TEXT_MUTED));
                                        ui.end_row();
                                        for h in d.history.iter().rev() {
                                            ui.label(RichText::new(h.anio_comercial.to_string()).size(10.5));
                                            ui.label(RichText::new(tramo_ventas_short(h.tramo_ventas)).size(10.5).color(tier_color(h.tramo_ventas.max(0) as u8)));
                                            ui.label(RichText::new(format_int(h.n_trabajadores)).size(10.5).color(theme::ACCENT_SUCCESS));
                                            ui.label(
                                                RichText::new(
                                                    h.tramo_capital_positivo
                                                        .map(|c| format!("T{}", c))
                                                        .unwrap_or_else(|| "—".into()),
                                                )
                                                .size(10.5)
                                                .color(theme::ACCENT_AMBER),
                                            );
                                            ui.end_row();
                                        }
                                    });
                            },
                        );
                    }
                }
            });
        });

    action
}

/// Ventana HUD independiente para un RUT que tiene propiedades o ficha guardada pero no figura en empresas (persona natural).
#[allow(clippy::too_many_arguments)]
pub fn show_person_portfolio_hud(
    ctx: &egui::Context,
    open: &mut bool,
    rut_fmt: &str,
    owner_name: Option<&str>,
    portfolio: Option<&OwnerPortfolio>,
    group_portfolio: Option<&OwnerPortfolio>,
    manual_edges: &[ManualEdgeItem],
    draft: &mut EntityEditorDraft,
    show_props_list: &mut bool,
) -> HudAction {
    let mut action = HudAction::default();
    if !*open {
        return action;
    }
    let screen = ctx.screen_rect();
    let default_w = 418.0_f32;
    let default_pos = Pos2::new((screen.max.x - default_w - 14.0).max(20.0), 56.0);
    egui::Window::new(RichText::new("Ficha de Propietario / Persona (RUT)").size(12.5).strong().color(theme::ACCENT_FOCUS))
        .id(egui::Id::new("portal_empresas_person_hud"))
        .open(open)
        .default_pos(default_pos)
        .default_size([default_w, 520.0])
        .min_width(330.0)
        .min_height(260.0)
        .resizable(true)
        .collapsible(true)
        .frame(
            egui::Frame::NONE
                .fill(theme::BG_CARD)
                .stroke(Stroke::new(1.0_f32, theme::BORDER_CARD))
                .corner_radius(CornerRadius::same(theme::RADIUS_WINDOW))
                .inner_margin(egui::Margin::same(theme::WINDOW_MARGIN)),
        )
        .show(ctx, |ui| {
            ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let title = owner_name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Persona natural (guardada localmente)");
                ui.label(RichText::new(title).size(14.5).strong().color(theme::TEXT_PRIMARY));
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(format!("RUT {rut_fmt}")).size(11.5).color(theme::TEXT_SECONDARY));
                    theme::badge(ui, "Persona / Entidad", theme::ACCENT_TEAL);
                    if !rut_fmt.is_empty()
                        && ui
                            .small_button("🔎 NombreRutYFirma ↗")
                            .on_hover_text(format!("Consultar RUT {rut_fmt} en nombrerutyfirma.com"))
                            .clicked()
                    {
                        crate::paths::AppPaths::open_url(&super::models::nombrefirma_url_from_formatted(&rut_fmt));
                    }
                });
                ui.add_space(6.0);
                if let Some(pf) = portfolio {
                    draw_portfolio_section(ui, pf, "Propiedades en mapa", false, show_props_list, &mut action);
                    ui.add_space(6.0);
                } else {
                    ui.label(
                        RichText::new("Sin propiedades vinculadas en el mapa actual para este RUT.")
                            .size(11.0)
                            .color(theme::TEXT_MUTED),
                    );
                    ui.add_space(6.0);
                }
                if let Some(gpf) = group_portfolio {
                    if gpf.group_ruts.len() > 1 {
                        draw_portfolio_section(ui, gpf, "Consolidado Grupo (con vínculos)", true, show_props_list, &mut action);
                        ui.add_space(6.0);
                    }
                }
                draw_entity_and_group_editor(ui, manual_edges, draft, &mut action);
            });
        });
    action
}

fn draw_entity_and_group_editor(
    ui: &mut egui::Ui,
    manual_edges: &[ManualEdgeItem],
    draft: &mut EntityEditorDraft,
    action: &mut HudAction,
) {
    ui.collapsing(
        RichText::new("Editar Ficha / Vincular Grupo o Socios")
            .size(11.8)
            .strong()
            .color(theme::ACCENT_TEAL),
        |ui| {
            ui.label(RichText::new("Nombre / Apodo local").size(10.5).color(theme::TEXT_MUTED));
            ui.add(
                egui::TextEdit::singleline(&mut draft.name)
                    .hint_text("Ej. Juan Pérez / Grupo Agrícola X")
                    .desired_width(ui.available_width().max(160.0)),
            );
            ui.label(RichText::new("Notas / Comentarios").size(10.5).color(theme::TEXT_MUTED));
            ui.add(
                egui::TextEdit::multiline(&mut draft.notes)
                    .desired_rows(2)
                    .desired_width(ui.available_width().max(160.0)),
            );
            if theme::cta_btn(ui, "💾 Guardar ficha").clicked() {
                action.save_entity = Some((draft.rut_num, draft.name.clone(), draft.notes.clone()));
            }
            ui.separator();
            ui.label(
                RichText::new("Fusionar en grupo (vincular empresa ↔ persona natural):")
                    .size(10.5)
                    .color(theme::TEXT_SECONDARY),
            );
            ui.horizontal(|ui| {
                ui.selectable_value(&mut draft.add_as_socio, true, "Es socio de este");
                ui.selectable_value(&mut draft.add_as_socio, false, "Participa en RUT");
            });
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut draft.add_partner_rut)
                        .hint_text("RUT (ej. 76019328-3)")
                        .desired_width(135.0),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut draft.add_partner_pct)
                        .hint_text("% opc.")
                        .desired_width(52.0),
                );
                if ui.button("+ Vincular").clicked() {
                    if let Some(other) = crate::sii_vicana::parse_rut_num(&draft.add_partner_rut) {
                        if other != draft.rut_num {
                            let pct = draft
                                .add_partner_pct
                                .trim()
                                .replace(',', ".")
                                .parse::<f32>()
                                .ok()
                                .filter(|v| *v >= 0.0 && *v <= 100.0);
                            let pair = if draft.add_as_socio {
                                (draft.rut_num, other, pct)
                            } else {
                                (other, draft.rut_num, pct)
                            };
                            action.add_edge = Some(pair);
                            draft.add_partner_rut.clear();
                            draft.add_partner_pct.clear();
                        }
                    }
                }
            });
            if !manual_edges.is_empty() {
                ui.add_space(4.0);
                for me in manual_edges {
                    ui.horizontal(|ui| {
                        let dir = if me.is_socio_of_current { "← Socio:" } else { "→ En:" };
                        let ptxt = me.pct.map(|p| format!("{p:.1}%")).unwrap_or_else(|| "grupo".into());
                        theme::badge(ui, &ptxt, theme::ACCENT_AMBER);
                        ui.label(RichText::new(dir).size(10.0).color(theme::TEXT_MUTED));
                        if ui.link(RichText::new(&me.other_label).size(10.5).color(theme::TEXT_PRIMARY)).clicked() {
                            action.jump_to_rut = Some(me.other_rut);
                        }
                        if ui.small_button("×").on_hover_text("Quitar vínculo manual").clicked() {
                            action.remove_edge = Some((me.sociedad_rut, me.socio_rut));
                        }
                    });
                }
            }
        },
    );
}

fn draw_portfolio_section(
    ui: &mut egui::Ui,
    pf: &OwnerPortfolio,
    heading: &str,
    is_group: bool,
    show_props_list: &mut bool,
    action: &mut HudAction,
) {
    theme::sub_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            theme::section_title(ui, &format!("{heading} ({})", pf.total_roles));
        });
        ui.add_space(2.0);
        let ha = pf.total_area_m2 as f64 / 10_000.0;
        let area_txt = if ha >= 1.0 {
            format!("{ha:.2} ha")
        } else {
            format!("{} m²", format_int(pf.total_area_m2.round() as i64))
        };
        ui.columns(2, |cols| {
            cols[0].label(RichText::new("AVALÚO TOTAL").size(9.5).color(theme::TEXT_MUTED));
            cols[0].label(
                RichText::new(format!("${}", format_int(pf.total_avaluo as i64)))
                    .size(12.0)
                    .strong()
                    .color(theme::ACCENT_AMBER),
            );
            cols[1].label(RichText::new("SUPERFICIE TOTAL").size(9.5).color(theme::TEXT_MUTED));
            cols[1].label(
                RichText::new(area_txt)
                    .size(12.0)
                    .strong()
                    .color(theme::ACCENT_SUCCESS),
            );
        });
        if !pf.comunas_summary.is_empty() {
            ui.label(
                RichText::new(format!("Comunas: {}", pf.comunas_summary))
                    .size(10.5)
                    .color(theme::TEXT_MUTED),
            );
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if is_group {
                if theme::cta_btn(ui, &format!("🗺 Filtrar grupo ({} RUTs)", pf.group_ruts.len())).clicked() {
                    action.filter_map_by_ruts = Some((pf.group_label.clone(), pf.group_ruts.clone()));
                }
            } else if theme::cta_btn(ui, "🗺 Filtrar en mapa").clicked() {
                action.filter_map_by_rut = Some(pf.rut_num);
            }
            let list_lbl = if *show_props_list {
                "▾ Ocultar listado".to_owned()
            } else {
                format!("▸ Ver listado ({})", pf.props.len())
            };
            if theme::toggle_btn(ui, *show_props_list, &list_lbl, theme::TOGGLE_ACTIVE).clicked() {
                *show_props_list = !*show_props_list;
            }
        });
        if *show_props_list && !pf.props.is_empty() {
            ui.add_space(4.0);
            ui.label(
                RichText::new("Doble clic en una propiedad para ir al predio en el mapa.")
                    .size(10.0)
                    .color(theme::TEXT_MUTED),
            );
            let row_h = 22.0_f32;
            ScrollArea::vertical()
                .id_salt(if is_group { "group_portfolio_list" } else { "owner_portfolio_list" })
                .max_height(180.0)
                .show_rows(ui, row_h, pf.props.len(), |ui, range| {
                    for i in range {
                        let p = &pf.props[i];
                        let p_ha = p.area_m2 as f64 / 10_000.0;
                        let sz = if p_ha >= 1.0 {
                            format!("{p_ha:.2} ha")
                        } else {
                            format!("{} m²", format_int(p.area_m2.round() as i64))
                        };
                        let lbl = format!(
                            "{} · {} · {} · {} · ${}",
                            p.rol_completo,
                            p.comuna,
                            p.destino,
                            sz,
                            format_int(p.avaluo as i64)
                        );
                        let resp = ui.selectable_label(false, RichText::new(lbl).size(10.5));
                        if resp.double_clicked() {
                            action.focus_property_idx = Some(p.prop_idx);
                        }
                    }
                });
        }
    });
}

fn kv_row(ui: &mut egui::Ui, label: &str, val: &str) {
    if val.trim().is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(format!("{}:", label)).size(10.5).color(theme::TEXT_MUTED));
        ui.label(RichText::new(val).size(10.5).color(theme::TEXT_SECONDARY));
    });
}

fn draw_history_chart(ui: &mut egui::Ui, history: &[YearlyRecord], tab: ChartTab) {
    let desired = Vec2::new(ui.available_width().max(220.0), 132.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::hover());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, CornerRadius::same(5), theme::BG_DEEP);
    let plot = rect.shrink2(Vec2::new(10.0, 18.0));

    let values: Vec<f64> = history
        .iter()
        .map(|h| match tab {
            ChartTab::Ventas => tramo_ventas_midpoint_uf(h.tramo_ventas),
            ChartTab::Trabajadores => h.n_trabajadores as f64,
            ChartTab::Capital => h.tramo_capital_positivo.unwrap_or(0) as f64,
        })
        .collect();
    let max_val = values.iter().copied().fold(0.0_f64, f64::max).max(1.0);
    let color = match tab {
        ChartTab::Ventas => theme::ACCENT_FOCUS,
        ChartTab::Trabajadores => theme::ACCENT_SUCCESS,
        ChartTab::Capital => theme::ACCENT_AMBER,
    };

    // Subtle horizontal guide lines
    for frac in [0.0_f32, 0.5, 1.0] {
        let y = plot.max.y - plot.height() * frac;
        painter.line_segment(
            [Pos2::new(plot.min.x, y), Pos2::new(plot.max.x, y)],
            Stroke::new(1.0_f32, theme::BORDER_TOPBAR),
        );
    }

    let count = history.len();
    let step_x = if count > 1 {
        plot.width() / (count as f32)
    } else {
        plot.width()
    };
    let bar_w = (step_x * 0.68).clamp(3.0, 18.0);
    let hover_pos = resp.hover_pos();
    let mut hovered_idx = None;

    for (i, (&val, h)) in values.iter().zip(history.iter()).enumerate() {
        let cx = plot.min.x + step_x * (i as f32 + 0.5);
        let bh = ((val / max_val) as f32 * plot.height()).max(2.0);
        let bar = Rect::from_min_max(
            Pos2::new(cx - bar_w * 0.5, plot.max.y - bh),
            Pos2::new(cx + bar_w * 0.5, plot.max.y),
        );
        let is_hover = hover_pos
            .map(|p| p.x >= cx - step_x * 0.5 && p.x <= cx + step_x * 0.5 && plot.contains(Pos2::new(cx, p.y.clamp(plot.min.y, plot.max.y))))
            .unwrap_or(false);
        if is_hover {
            hovered_idx = Some(i);
        }
        let fill = if is_hover {
            Color32::WHITE
        } else {
            color
        };
        painter.rect_filled(bar, CornerRadius::same(2), fill);

        // X-axis labels (first, middle, last)
        if i == 0 || i == count - 1 || (count > 8 && i == count / 2) {
            painter.text(
                Pos2::new(cx, rect.max.y - 8.0),
                Align2::CENTER_CENTER,
                h.anio_comercial.to_string(),
                FontId::proportional(9.5),
                theme::TEXT_MUTED,
            );
        }
    }

    // Hover tooltip inside HUD
    if let Some(i) = hovered_idx {
        let h = &history[i];
        let txt = match tab {
            ChartTab::Ventas => format!("{}: {}", h.anio_comercial, tramo_ventas_label(h.tramo_ventas)),
            ChartTab::Trabajadores => format!("{}: {} trab.", h.anio_comercial, format_int(h.n_trabajadores)),
            ChartTab::Capital => format!(
                "{}: {}",
                h.anio_comercial,
                tramo_capital_label(h.tramo_capital_positivo)
            ),
        };
        let galley = painter.layout_no_wrap(txt, FontId::proportional(10.0), theme::TEXT_PRIMARY);
        let trect = Rect::from_min_size(Pos2::new(plot.min.x + 2.0, rect.min.y + 3.0), galley.size() + Vec2::new(10.0, 3.0));
        painter.rect_filled(trect, CornerRadius::same(4), theme::BG_TOPBAR);
        painter.rect_stroke(trect, CornerRadius::same(4), Stroke::new(1.0_f32, color), StrokeKind::Inside);
        painter.galley(trect.min + Vec2::new(5.0, 1.5), galley, theme::TEXT_PRIMARY);
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
