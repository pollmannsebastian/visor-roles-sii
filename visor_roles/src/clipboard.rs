use eframe::egui::{self, Align, Color32, CornerRadius, Layout, RichText, Stroke};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_CLIPBOARD_ITEMS: usize = 200;
const POLL_INTERVAL: Duration = Duration::from_millis(300);

#[derive(Clone, Debug)]
pub struct ClipboardEntry {
    pub id: u64,
    pub text: String,
    pub timestamp: String,
    pub pinned: bool,
}

/// Tracker liviano del portapapeles del sistema (Windows nativo sin dependencias externas).
pub struct ClipboardHistory {
    pub open: bool,
    pub paused: bool,
    search: String,
    entries: Vec<ClipboardEntry>,
    next_id: u64,
    last_seq: u32,
    last_poll: Instant,
    /// Ignora brevemente el texto recién copiado desde esta propia ventana
    ignore_next_text: Option<String>,
    /// `(id, instante)` del último elemento copiado desde el historial (feedback visual)
    copied_flash: Option<(u64, Instant)>,
    /// Mantiene el scroll/tamaño cómodo y evita capturar antes de iniciar si está vacío
    initialized: bool,
}

impl Default for ClipboardHistory {
    fn default() -> Self {
        Self {
            open: false,
            paused: false,
            search: String::new(),
            entries: Vec::new(),
            next_id: 1,
            last_seq: 0,
            last_poll: Instant::now() - POLL_INTERVAL,
            ignore_next_text: None,
            copied_flash: None,
            initialized: false,
        }
    }
}

impl ClipboardHistory {
    /// Consulta el número de secuencia del portapapeles del SO y registra texto nuevo si cambió.
    /// Costo mínimo (~0 CPU): no abre el portapapeles mientras `GetClipboardSequenceNumber` no cambie.
    pub fn poll(&mut self, ctx: &egui::Context) {
        if self.last_poll.elapsed() < POLL_INTERVAL {
            return;
        }
        self.last_poll = Instant::now();

        if self.paused {
            return;
        }

        // Mantener un refresco suave para detectar copias hechas en otras apps
        ctx.request_repaint_after(Duration::from_millis(450));

        let seq = platform::clipboard_sequence_number();
        if self.initialized && seq == self.last_seq {
            return;
        }
        let first_read = !self.initialized;
        self.initialized = true;
        self.last_seq = seq;

        let Some(raw) = platform::read_clipboard_text() else {
            return;
        };
        let text = normalize_text(&raw);
        if text.trim().is_empty() {
            return;
        }

        if let Some(ignore) = self.ignore_next_text.take() {
            if ignore == text {
                return;
            }
        }

        // En el primer poll al abrir la app, solo registrar si el portapapeles tenía texto
        let _ = first_read;
        self.push_entry(text);
    }

    fn push_entry(&mut self, text: String) {
        // Si ya es el más reciente (no pineado o pineado), no duplicar
        if let Some(pos) = self.entries.iter().position(|e| e.text == text) {
            let mut existing = self.entries.remove(pos);
            existing.timestamp = current_hhmmss();
            self.entries.insert(0, existing);
            return;
        }

        let id = self.next_id;
        self.next_id += 1;
        self.entries.insert(
            0,
            ClipboardEntry {
                id,
                text,
                timestamp: current_hhmmss(),
                pinned: false,
            },
        );

        // Recortar solo elementos no fijados si superamos el límite
        while self.entries.len() > MAX_CLIPBOARD_ITEMS {
            if let Some(idx) = self.entries.iter().rposition(|e| !e.pinned) {
                self.entries.remove(idx);
            } else {
                break;
            }
        }
    }

    fn clear_unpinned(&mut self) {
        self.entries.retain(|e| e.pinned);
    }

    /// Devuelve el número de secuencia actual del portapapeles del SO (costo ~0 ns, no lee contenido).
    #[inline]
    pub fn sequence_number(&self) -> u32 {
        self.last_seq
    }

    /// Devuelve el texto más reciente capturado únicamente si el portapapeles cambió después de `prev_seq`.
    #[inline]
    pub fn latest_text_since(&self, prev_seq: u32) -> Option<(u32, &str)> {
        if !self.initialized || self.last_seq == prev_seq {
            return None;
        }
        let first = self.entries.first()?;
        Some((self.last_seq, first.text.as_str()))
    }

    /// Ventana flotante independiente del SO (multi-monitor, `always_on_top`) igual que `Calculadora`.
    pub fn show_window(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }

        let mut open = self.open;
        let vp_id = egui::ViewportId::from_hash_of("vp_clipboard_win");
        let builder = egui::ViewportBuilder::default()
            .with_title("Portapapeles")
            .with_inner_size([360.0, 460.0])
            .with_min_inner_size([290.0, 260.0])
            .with_resizable(true)
            .with_always_on_top();

        ctx.show_viewport_immediate(vp_id, builder, |vp_ctx, _class| {
            if vp_ctx.input(|i| i.viewport().close_requested()) {
                open = false;
                return;
            }

            if vp_ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                open = false;
                return;
            }

            let flash_active = self
                .copied_flash
                .map_or(false, |(_, t)| t.elapsed() < Duration::from_secs(2));
            if !flash_active {
                self.copied_flash = None;
            } else {
                vp_ctx.request_repaint_after(Duration::from_millis(200));
            }

            let mut copy_req: Option<(u64, String)> = None;
            let mut pin_req: Option<u64> = None;
            let mut delete_req: Option<u64> = None;
            let mut clear_req = false;

            egui::CentralPanel::default()
                .frame(
                    egui::Frame::central_panel(&vp_ctx.style())
                        .inner_margin(egui::Margin::same(10)),
                )
                .show(vp_ctx, |ui| {
                    // Barra superior de estado y controles
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("📋 {} elemento(s)", self.entries.len()))
                                .strong()
                                .size(13.5),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .button("Limpiar")
                                .on_hover_text("Borra el historial no fijado (mantiene los 📌)")
                                .clicked()
                            {
                                clear_req = true;
                            }
                            let pause_lbl = if self.paused { "▶ Reanudar" } else { "⏸ Pausar" };
                            let pause_btn = if self.paused {
                                egui::Button::new(RichText::new(pause_lbl).color(Color32::WHITE))
                                    .fill(Color32::from_rgb(180, 83, 9))
                            } else {
                                egui::Button::new(pause_lbl)
                            };
                            if ui
                                .add(pause_btn)
                                .on_hover_text("Pausar o reanudar la captura automática del portapapeles")
                                .clicked()
                            {
                                self.paused = !self.paused;
                                if !self.paused {
                                    self.last_seq = platform::clipboard_sequence_number();
                                    self.initialized = true;
                                }
                            }
                        });
                    });

                    ui.add_space(6.0);

                    // Filtro de búsqueda
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.search)
                                .hint_text("Buscar en el historial...")
                                .desired_width(f32::INFINITY),
                        );
                    });

                    ui.add_space(4.0);
                    if self.paused {
                        ui.label(
                            RichText::new("Captura en pausa")
                                .size(11.0)
                                .color(Color32::from_rgb(245, 158, 11)),
                        );
                    } else {
                        ui.label(
                            RichText::new("Capturando automáticamente todo lo que copias (clic en un ítem para volver a copiar).")
                                .size(11.0)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                    }

                    ui.separator();

                    let query = self.search.trim().to_lowercase();
                    // Fijados primero, luego más recientes
                    let mut indices: Vec<usize> = self
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| {
                            query.is_empty() || e.text.to_lowercase().contains(&query)
                        })
                        .map(|(i, _)| i)
                        .collect();
                    indices.sort_by_key(|&i| (!self.entries[i].pinned, i));

                    if indices.is_empty() {
                        ui.add_space(24.0);
                        ui.vertical_centered(|ui| {
                            let empty_msg = if self.entries.is_empty() {
                                "Aún no hay textos copiados.\nCopia cualquier texto (Ctrl+C) y aparecerá aquí."
                            } else {
                                "Sin coincidencias para la búsqueda."
                            };
                            ui.label(
                                RichText::new(empty_msg)
                                    .size(12.5)
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                        });
                        return;
                    }

                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for idx in indices {
                                let entry = &self.entries[idx];
                                let is_flashed = self
                                    .copied_flash
                                    .map_or(false, |(fid, _)| fid == entry.id);

                                let card_fill = if entry.pinned {
                                    Color32::from_rgba_unmultiplied(30, 58, 138, 70)
                                } else {
                                    Color32::from_rgb(24, 30, 42)
                                };
                                let card_stroke = if is_flashed {
                                    Stroke::new(1.5_f32, Color32::from_rgb(34, 197, 94))
                                } else if entry.pinned {
                                    Stroke::new(1.0_f32, Color32::from_rgb(96, 165, 250))
                                } else {
                                    Stroke::new(1.0_f32, Color32::from_rgb(51, 65, 85))
                                };

                                egui::Frame::new()
                                    .fill(card_fill)
                                    .stroke(card_stroke)
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(egui::Margin::symmetric(8, 6))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(&entry.timestamp)
                                                    .size(10.5)
                                                    .color(Color32::from_rgb(148, 163, 184)),
                                            );
                                            let char_count = entry.text.chars().count();
                                            ui.label(
                                                RichText::new(format!("· {char_count} car."))
                                                    .size(10.5)
                                                    .color(Color32::from_rgb(100, 116, 139)),
                                            );
                                            if is_flashed {
                                                ui.label(
                                                    RichText::new("✓ Copiado")
                                                        .size(10.5)
                                                        .strong()
                                                        .color(Color32::from_rgb(74, 222, 128)),
                                                );
                                            }
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                if ui
                                                    .small_button("×")
                                                    .on_hover_text("Eliminar del historial")
                                                    .clicked()
                                                {
                                                    delete_req = Some(entry.id);
                                                }
                                                let pin_txt = if entry.pinned { "📌" } else { "📍" };
                                                if ui
                                                    .small_button(pin_txt)
                                                    .on_hover_text(if entry.pinned {
                                                        "Desfijar"
                                                    } else {
                                                        "Fijar arriba (no se borra al limpiar)"
                                                    })
                                                    .clicked()
                                                {
                                                    pin_req = Some(entry.id);
                                                }
                                                if ui
                                                    .small_button("Copiar")
                                                    .on_hover_text("Copiar de nuevo al portapapeles")
                                                    .clicked()
                                                {
                                                    copy_req = Some((entry.id, entry.text.clone()));
                                                }
                                            });
                                        });

                                        ui.add_space(2.0);
                                        let preview = make_preview(&entry.text, 3, 240);
                                        let resp = ui.add(
                                            egui::Label::new(
                                                RichText::new(preview)
                                                    .size(12.0)
                                                    .color(Color32::from_rgb(241, 245, 249)),
                                            )
                                            .sense(egui::Sense::click()),
                                        );
                                        if resp.on_hover_text("Clic para copiar al portapapeles").clicked() {
                                            copy_req = Some((entry.id, entry.text.clone()));
                                        }
                                    });

                                ui.add_space(4.0);
                            }
                        });
                });

            if clear_req {
                self.clear_unpinned();
            }
            if let Some(pid) = pin_req {
                if let Some(e) = self.entries.iter_mut().find(|e| e.id == pid) {
                    e.pinned = !e.pinned;
                }
            }
            if let Some(did) = delete_req {
                self.entries.retain(|e| e.id != did);
            }
            if let Some((cid, txt)) = copy_req {
                self.ignore_next_text = Some(txt.clone());
                vp_ctx.copy_text(txt);
                self.copied_flash = Some((cid, Instant::now()));
            }
        });

        self.open = open;
    }
}

fn normalize_text(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

fn make_preview(text: &str, max_lines: usize, max_chars: usize) -> String {
    let lines: Vec<&str> = text.lines().take(max_lines).collect();
    let total_lines = text.lines().count();
    let mut out = lines.join("\n");
    let mut truncated = total_lines > max_lines;
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars).collect();
        truncated = true;
    }
    if truncated {
        out.push('…');
    }
    if lines.is_empty() {
        text.chars().take(max_chars).collect()
    } else {
        out
    }
}

/// Hora local aproximada en formato `HH:MM:SS` (sin crates externos de fechas).
fn current_hhmmss() -> String {
    #[cfg(windows)]
    {
        if let Some((h, m, s)) = platform::local_hhmmss() {
            return format!("{h:02}:{m:02}:{s:02}");
        }
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let day_secs = secs % 86_400;
    let h = day_secs / 3_600;
    let m = (day_secs % 3_600) / 60;
    let s = day_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;

    const CF_UNICODETEXT: u32 = 13;

    #[repr(C)]
    struct SystemTimeWin {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetClipboardSequenceNumber() -> u32;
        fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
        fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
    }

    pub fn clipboard_sequence_number() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    pub fn read_clipboard_text() -> Option<String> {
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return None;
            }
            let result = (|| {
                let handle = GetClipboardData(CF_UNICODETEXT);
                if handle.is_null() {
                    return None;
                }
                let ptr = GlobalLock(handle) as *const u16;
                if ptr.is_null() {
                    return None;
                }
                let mut len = 0usize;
                // Tope de seguridad: 1 MB de UTF-16 (~512K caracteres)
                const MAX_U16: usize = 512 * 1024;
                while len < MAX_U16 && *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr, len);
                let text = String::from_utf16_lossy(slice);
                GlobalUnlock(handle);
                Some(text)
            })();
            CloseClipboard();
            result
        }
    }

    pub fn local_hhmmss() -> Option<(u16, u16, u16)> {
        let mut st = SystemTimeWin {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        unsafe {
            GetLocalTime(&mut st);
        }
        Some((st.hour, st.minute, st.second))
    }
}

#[cfg(not(windows))]
mod platform {
    pub fn clipboard_sequence_number() -> u32 {
        0
    }
    pub fn read_clipboard_text() -> Option<String> {
        None
    }
}

/// Extrae un nombre de persona limpio desde el texto copiado en `nombrerutyfirma.com`
/// (soporta copiar la fila completa de la tabla `NOMBRE\tRUT\tSEXO\tDIRECCIÓN...` o solo el nombre).
pub fn extract_person_name_from_clipboard(raw: &str, expected_rut_num: u32) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 600 {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.contains("http://") || low.contains("https://") || low.contains("www.") {
        return None;
    }

    let is_clean_person_name = |cand: &str| -> Option<String> {
        let collapsed = cand.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.len() < 5 || collapsed.len() > 90 {
            return None;
        }
        let words: Vec<&str> = collapsed.split(' ').collect();
        if words.len() < 2 || words.len() > 8 {
            return None;
        }
        let up = collapsed.to_ascii_uppercase();
        if matches!(
            up.as_str(),
            "NOMBRE RUT" | "NOMBRE Y APELLIDOS" | "NOMBRE COMPLETO" | "VER RESULTADOS" | "SIN RESULTADOS"
        ) {
            return None;
        }
        if up.starts_with("NOMBRE ") && (up.contains("RUT") || up.contains("SEXO") || up.contains("DIRECC")) {
            return None;
        }
        if !collapsed
            .chars()
            .all(|c| c.is_alphabetic() || c == ' ' || c == '\'' || c == '-' || c == '.')
        {
            return None;
        }
        if !collapsed.chars().any(|c| c.is_alphabetic()) {
            return None;
        }
        Some(collapsed)
    };

    let rut_digits = expected_rut_num.to_string();
    let rut_fmt = crate::portal_empresas::models::format_rut_u32(expected_rut_num, 0);
    let rut_body_fmt = rut_fmt.split('-').next().unwrap_or("");

    // Examinar línea por línea por si el usuario copió encabezado + fila
    for line in trimmed.lines() {
        let ln = line.trim();
        if ln.is_empty() {
            continue;
        }
        // Caso 1: fila tabulada `NOMBRE\tRUT\t...`
        if ln.contains('\t') {
            let cols: Vec<&str> = ln.split('\t').map(str::trim).filter(|s| !s.is_empty()).collect();
            if cols.len() >= 2 {
                let first_col = cols[0];
                if let Some(name) = is_clean_person_name(first_col) {
                    let row_has_rut = cols.iter().skip(1).any(|c| {
                        let d: String = c.chars().filter(|ch| ch.is_ascii_digit()).collect();
                        !rut_digits.is_empty() && d.starts_with(&rut_digits)
                    });
                    if row_has_rut || expected_rut_num == 0 {
                        return Some(name);
                    }
                }
            }
            continue;
        }
        // Caso 2: fila con espacios donde aparece el RUT formateado (`NOMBRE 20.430.337-1 ...`)
        if !rut_body_fmt.is_empty() {
            if let Some(pos) = ln.find(rut_body_fmt) {
                let before = ln[..pos].trim().trim_end_matches(|c: char| c == '-' || c == '|' || c == ';');
                if let Some(name) = is_clean_person_name(before) {
                    return Some(name);
                }
            }
        }
        if !rut_digits.is_empty() {
            if let Some(pos) = ln.find(&rut_digits) {
                let before = ln[..pos].trim().trim_end_matches(|c: char| c == '-' || c == '|' || c == ';');
                if let Some(name) = is_clean_person_name(before) {
                    return Some(name);
                }
            }
        }
    }

    // Caso 3: el usuario copió únicamente el nombre en una sola línea
    if !trimmed.contains('\n') && !trimmed.contains('\t') {
        return is_clean_person_name(trimmed);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_person_name_handles_table_and_plain_copies() {
        assert_eq!(
            extract_person_name_from_clipboard(
                "JUAN PABLO PEREZ SOTO\t20.430.337-1\tVAR\tAV. PROVIDENCIA 123\tPROVIDENCIA",
                20_430_337
            )
            .as_deref(),
            Some("JUAN PABLO PEREZ SOTO")
        );
        assert_eq!(
            extract_person_name_from_clipboard(
                "Nombre\tRUT\tSexo\tDirección\nMARÍA JOSÉ MUÑOZ ÑANCO\t20.430.337-1\tMUJ\tLINARES",
                20_430_337
            )
            .as_deref(),
            Some("MARÍA JOSÉ MUÑOZ ÑANCO")
        );
        assert_eq!(
            extract_person_name_from_clipboard(
                "PEDRO GONZALEZ DIAZ 20.430.337-1 VAR LINARES",
                20_430_337
            )
            .as_deref(),
            Some("PEDRO GONZALEZ DIAZ")
        );
        assert_eq!(
            extract_person_name_from_clipboard("Ana María Soto", 20_430_337).as_deref(),
            Some("Ana María Soto")
        );
        assert_eq!(
            extract_person_name_from_clipboard(
                "https://www.nombrerutyfirma.com/rut?term=20.430.337-1",
                20_430_337
            ),
            None
        );
        assert_eq!(
            extract_person_name_from_clipboard("Nombre\tRUT\tSexo", 20_430_337),
            None
        );
    }
}
