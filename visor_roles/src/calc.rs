use eframe::egui::{self, Align, Color32, Event, Key, Layout, RichText, Vec2};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalcOp {
    Add,
    Sub,
    Mul,
    Div,
}

impl CalcOp {
    pub fn symbol(self) -> &'static str {
        match self {
            CalcOp::Add => "+",
            CalcOp::Sub => "−",
            CalcOp::Mul => "×",
            CalcOp::Div => "÷",
        }
    }
}

/// Estado de la calculadora emergente simple para cálculo rápido de valores prediales.
pub struct CalculatorState {
    pub open: bool,
    /// Entrada actual en texto ASCII (`"0"`, `"12345.67"`, `"-42"`, `"Error"`)
    input: String,
    /// Acumulador izquierdo cuando hay una operación pendiente
    acc: Option<f64>,
    /// Operador pendiente
    pending_op: Option<CalcOp>,
    /// Línea superior con la operación en curso o última ecuación resuelta
    expression: String,
    /// Si true, el próximo dígito reemplaza `input` en lugar de concatenarse
    fresh_input: bool,
    /// Feedback breve al copiar al portapapeles
    copied_notice: bool,
}

impl Default for CalculatorState {
    fn default() -> Self {
        Self {
            open: false,
            input: "0".into(),
            acc: None,
            pending_op: None,
            expression: String::new(),
            fresh_input: true,
            copied_notice: false,
        }
    }
}

impl CalculatorState {
    pub fn clear_all(&mut self) {
        self.input = "0".into();
        self.acc = None;
        self.pending_op = None;
        self.expression.clear();
        self.fresh_input = true;
        self.copied_notice = false;
    }

    pub fn backspace(&mut self) {
        self.copied_notice = false;
        if self.input == "Error" || self.fresh_input {
            self.input = "0".into();
            self.fresh_input = true;
            return;
        }
        self.input.pop();
        if self.input.is_empty() || self.input == "-" {
            self.input = "0".into();
            self.fresh_input = true;
        }
    }

    pub fn push_digit(&mut self, d: char) {
        if !d.is_ascii_digit() {
            return;
        }
        self.copied_notice = false;
        if self.input == "Error" {
            self.clear_all();
        }
        if self.fresh_input || self.input == "0" {
            self.input = d.to_string();
            self.fresh_input = false;
        } else if self.input.len() < 18 {
            self.input.push(d);
        }
    }

    pub fn push_decimal(&mut self) {
        self.copied_notice = false;
        if self.input == "Error" {
            self.clear_all();
        }
        if self.fresh_input {
            self.input = "0.".into();
            self.fresh_input = false;
        } else if !self.input.contains('.') {
            self.input.push('.');
        }
    }

    pub fn toggle_sign(&mut self) {
        self.copied_notice = false;
        if self.input == "Error" || self.input == "0" {
            return;
        }
        if let Some(rest) = self.input.strip_prefix('-') {
            self.input = rest.to_owned();
        } else {
            self.input.insert(0, '-');
        }
    }

    pub fn set_value(&mut self, value: f64) {
        self.copied_notice = false;
        if !value.is_finite() {
            self.input = "Error".into();
            self.fresh_input = true;
            return;
        }
        self.input = format_raw_number(value);
        self.fresh_input = false;
    }

    pub fn current_value(&self) -> f64 {
        self.input.parse::<f64>().unwrap_or(0.0)
    }

    pub fn press_op(&mut self, op: CalcOp) {
        self.copied_notice = false;
        if self.input == "Error" {
            self.clear_all();
        }
        let val = self.current_value();

        // Si ya había un operador pendiente y el usuario escribió un número nuevo, encadenar el cálculo
        if let (Some(left), Some(prev_op)) = (self.acc, self.pending_op) {
            if !self.fresh_input {
                match apply_op(left, val, prev_op) {
                    Some(res) => {
                        self.acc = Some(res);
                        self.input = format_raw_number(res);
                    }
                    None => {
                        self.set_error();
                        return;
                    }
                }
            }
        } else {
            self.acc = Some(val);
        }

        self.pending_op = Some(op);
        if let Some(a) = self.acc {
            self.expression = format!("{} {}", format_cl_display(&format_raw_number(a)), op.symbol());
        }
        self.fresh_input = true;
    }

    /// Porcentaje intuitivo para valores inmobiliarios:
    /// - Con `+` o `−`: `base * (pct / 100)` (ej. `100.000.000 + 19%` -> `+ 19.000.000`).
    /// - Con `×` o `÷` o sin operador: `pct / 100` (ej. `50.000.000 × 2%` -> `1.000.000`).
    pub fn press_percent(&mut self) {
        self.copied_notice = false;
        if self.input == "Error" {
            return;
        }
        let val = self.current_value();
        let pct_val = match (self.acc, self.pending_op) {
            (Some(base), Some(CalcOp::Add | CalcOp::Sub)) => base * (val / 100.0),
            _ => val / 100.0,
        };
        self.input = format_raw_number(pct_val);
        self.fresh_input = false;
    }

    pub fn press_equals(&mut self) {
        self.copied_notice = false;
        if self.input == "Error" {
            self.clear_all();
            return;
        }
        if let (Some(left), Some(op)) = (self.acc, self.pending_op) {
            let right = self.current_value();
            let left_str = format_cl_display(&format_raw_number(left));
            let right_str = format_cl_display(&format_raw_number(right));
            match apply_op(left, right, op) {
                Some(res) => {
                    self.expression = format!("{left_str} {} {right_str} =", op.symbol());
                    self.input = format_raw_number(res);
                    self.acc = None;
                    self.pending_op = None;
                    self.fresh_input = true;
                }
                None => {
                    self.set_error();
                }
            }
        }
    }

    fn set_error(&mut self) {
        self.input = "Error".into();
        self.acc = None;
        self.pending_op = None;
        self.expression.clear();
        self.fresh_input = true;
    }

    pub fn display_text(&self) -> String {
        if self.input == "Error" {
            "Error".into()
        } else {
            format_cl_display(&self.input)
        }
    }

    /// Dibuja la calculadora como una ventana independiente del sistema operativo (multi-monitor).
    /// `selected_info`: `(area_m2, avaluo_clp, label)` del predio seleccionado o multi-selección.
    pub fn show_window(
        &mut self,
        ctx: &egui::Context,
        selected_info: Option<(f32, u64, &str)>,
    ) {
        if !self.open {
            return;
        }

        let mut open = self.open;
        let vp_id = egui::ViewportId::from_hash_of("vp_calculator_win");
        let builder = egui::ViewportBuilder::default()
            .with_title("Calculadora")
            .with_inner_size([268.0, 352.0])
            .with_min_inner_size([260.0, 310.0])
            .with_resizable(false)
            .with_always_on_top();

        ctx.show_viewport_immediate(vp_id, builder, |vp_ctx, _class| {
            if vp_ctx.input(|i| i.viewport().close_requested()) {
                open = false;
                return;
            }

            // Capturar teclado numérico y operadores cuando la ventana de la calculadora tiene foco
            if !vp_ctx.wants_keyboard_input() {
                let events = vp_ctx.input(|i| i.events.clone());
                for ev in events {
                    match ev {
                        Event::Text(txt) => {
                            for ch in txt.chars() {
                                match ch {
                                    '0'..='9' => self.push_digit(ch),
                                    '.' | ',' => self.push_decimal(),
                                    '+' => self.press_op(CalcOp::Add),
                                    '-' => self.press_op(CalcOp::Sub),
                                    '*' | 'x' | 'X' => self.press_op(CalcOp::Mul),
                                    '/' => self.press_op(CalcOp::Div),
                                    '%' => self.press_percent(),
                                    '=' => self.press_equals(),
                                    _ => {}
                                }
                            }
                        }
                        Event::Key {
                            key, pressed: true, ..
                        } => match key {
                            Key::Enter => self.press_equals(),
                            Key::Backspace => self.backspace(),
                            Key::Delete => self.clear_all(),
                            Key::Escape => {
                                open = false;
                            }
                            _ => {}
                        },
                        _ => {}
                    }
                }
            }

            egui::CentralPanel::default()
                .frame(
                    egui::Frame::central_panel(&vp_ctx.style())
                        .inner_margin(egui::Margin::same(10)),
                )
                .show(vp_ctx, |ui| {
                    // Pantalla de resultado
                    egui::Frame::group(ui.style())
                        .fill(Color32::from_rgb(15, 23, 42))
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(226.0);
                            ui.with_layout(Layout::top_down(Align::RIGHT), |ui| {
                                let expr = if self.expression.is_empty() {
                                    " "
                                } else {
                                    self.expression.as_str()
                                };
                                ui.label(
                                    RichText::new(expr)
                                        .size(12.0)
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                                let disp = self.display_text();
                                let font_sz = if disp.len() > 15 {
                                    18.0
                                } else if disp.len() > 11 {
                                    22.0
                                } else {
                                    26.0
                                };
                                ui.label(
                                    RichText::new(disp)
                                        .size(font_sz)
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                            });
                        });

                    ui.add_space(6.0);

                    // Grilla 4x5 de botones clásicos
                    let btn_sz = Vec2::new(54.0, 36.0);
                    let op_fill = Color32::from_rgb(30, 58, 138);
                    let eq_fill = Color32::from_rgb(21, 128, 61);
                    let fn_fill = Color32::from_rgb(51, 65, 85);

                    egui::Grid::new("calc_keypad_grid")
                        .spacing([5.0, 5.0])
                        .show(ui, |ui| {
                            if calc_btn(ui, "C", btn_sz, Some(fn_fill)).clicked() {
                                self.clear_all();
                            }
                            if calc_btn(ui, "⌫", btn_sz, Some(fn_fill)).clicked() {
                                self.backspace();
                            }
                            if calc_btn(ui, "%", btn_sz, Some(fn_fill)).clicked() {
                                self.press_percent();
                            }
                            if calc_btn(ui, "÷", btn_sz, Some(op_fill)).clicked() {
                                self.press_op(CalcOp::Div);
                            }
                            ui.end_row();

                            for d in ['7', '8', '9'] {
                                if calc_btn(ui, &d.to_string(), btn_sz, None).clicked() {
                                    self.push_digit(d);
                                }
                            }
                            if calc_btn(ui, "×", btn_sz, Some(op_fill)).clicked() {
                                self.press_op(CalcOp::Mul);
                            }
                            ui.end_row();

                            for d in ['4', '5', '6'] {
                                if calc_btn(ui, &d.to_string(), btn_sz, None).clicked() {
                                    self.push_digit(d);
                                }
                            }
                            if calc_btn(ui, "−", btn_sz, Some(op_fill)).clicked() {
                                self.press_op(CalcOp::Sub);
                            }
                            ui.end_row();

                            for d in ['1', '2', '3'] {
                                if calc_btn(ui, &d.to_string(), btn_sz, None).clicked() {
                                    self.push_digit(d);
                                }
                            }
                            if calc_btn(ui, "+", btn_sz, Some(op_fill)).clicked() {
                                self.press_op(CalcOp::Add);
                            }
                            ui.end_row();

                            if calc_btn(ui, "±", btn_sz, Some(fn_fill)).clicked() {
                                self.toggle_sign();
                            }
                            if calc_btn(ui, "0", btn_sz, None).clicked() {
                                self.push_digit('0');
                            }
                            if calc_btn(ui, ",", btn_sz, None).clicked() {
                                self.push_decimal();
                            }
                            if calc_btn(ui, "=", btn_sz, Some(eq_fill)).clicked() {
                                self.press_equals();
                            }
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .small_button("Copiar resultado")
                            .on_hover_text("Copia el valor actual al portapapeles")
                            .clicked()
                        {
                            vp_ctx.copy_text(self.display_text());
                            self.copied_notice = true;
                        }
                        if self.copied_notice {
                            ui.label(
                                RichText::new("✓ Copiado")
                                    .small()
                                    .color(Color32::LIGHT_GREEN),
                            );
                        }
                    });

                    // Atajos rápidos desde el predio o selección activa (ha, m², avalúo)
                    if let Some((area_m2, avaluo, lbl)) = selected_info {
                        ui.separator();
                        ui.label(
                            RichText::new(format!("Insertar desde {lbl}:"))
                                .small()
                                .weak(),
                        );
                        ui.horizontal_wrapped(|ui| {
                            let ha = (area_m2 as f64) / 10_000.0;
                            if ui
                                .small_button(format!("{ha:.2} ha"))
                                .on_hover_text("Cargar hectáreas en la calculadora")
                                .clicked()
                            {
                                self.set_value((ha * 100.0).round() / 100.0);
                            }
                            if ui
                                .small_button(format!("{:.0} m²", area_m2))
                                .on_hover_text("Cargar metros cuadrados en la calculadora")
                                .clicked()
                            {
                                self.set_value((area_m2 as f64).round());
                            }
                            if avaluo > 0
                                && ui
                                    .small_button("Avalúo SII")
                                    .on_hover_text("Cargar avalúo fiscal en la calculadora")
                                    .clicked()
                            {
                                self.set_value(avaluo as f64);
                            }
                        });
                    }
                });
        });

        self.open = open;
    }
}

fn calc_btn(
    ui: &mut egui::Ui,
    label: &str,
    size: Vec2,
    fill: Option<Color32>,
) -> egui::Response {
    let mut b = egui::Button::new(RichText::new(label).size(15.0).strong()).min_size(size);
    if let Some(c) = fill {
        b = b.fill(c);
    }
    ui.add(b)
}

fn apply_op(a: f64, b: f64, op: CalcOp) -> Option<f64> {
    let res = match op {
        CalcOp::Add => a + b,
        CalcOp::Sub => a - b,
        CalcOp::Mul => a * b,
        CalcOp::Div => {
            if b.abs() < 1e-15 {
                return None;
            }
            a / b
        }
    };
    if res.is_finite() {
        Some(res)
    } else {
        None
    }
}

/// Convierte un f64 limpio a cadena ASCII sin ruido de punto flotante (ej. `0.30000000000000004` -> `"0.3"`).
fn format_raw_number(v: f64) -> String {
    if !v.is_finite() {
        return "Error".into();
    }
    let clean = if v.abs() < 1e-12 { 0.0 } else { v };
    // Redondear a 10 dígitos significativos después de evitar errores binarios pequeños
    let s = if clean.abs() >= 1e14 || (clean != 0.0 && clean.abs() < 1e-6) {
        format!("{clean:.6e}")
    } else {
        let mut s = format!("{clean:.6}");
        if s.contains('.') {
            while s.ends_with('0') {
                s.pop();
            }
            if s.ends_with('.') {
                s.pop();
            }
        }
        s
    };
    if s == "-0" {
        "0".into()
    } else {
        s
    }
}

/// Formatea un número con separador de miles `.` y coma decimal `,` (formato chileno).
pub fn format_cl_display(raw: &str) -> String {
    if raw == "Error" || raw.contains('e') || raw.contains('E') {
        return raw.to_owned();
    }
    let (neg, body) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    let (int_part, frac_part) = match body.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (body, None),
    };

    let mut out = String::with_capacity(raw.len() + raw.len() / 3 + 2);
    if neg {
        out.push('-');
    }
    let len = int_part.len();
    for (idx, ch) in int_part.chars().enumerate() {
        if idx > 0 && (len - idx) % 3 == 0 {
            out.push('.');
        }
        out.push(ch);
    }
    if let Some(frac) = frac_part {
        out.push(',');
        out.push_str(frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_arithmetic_and_chaining() {
        let mut c = CalculatorState::default();
        c.set_value(12.5);
        c.press_op(CalcOp::Mul);
        c.set_value(15_000_000.0);
        c.press_equals();
        assert_eq!(c.display_text(), "187.500.000");

        // Encadenamiento: 187.500.000 / 3 = 62.500.000
        c.press_op(CalcOp::Div);
        c.set_value(3.0);
        c.press_equals();
        assert_eq!(c.display_text(), "62.500.000");
    }

    #[test]
    fn percent_iva_and_commission() {
        // IVA: 10.000.000 + 19% = 11.900.000
        let mut c = CalculatorState::default();
        c.set_value(10_000_000.0);
        c.press_op(CalcOp::Add);
        c.set_value(19.0);
        c.press_percent();
        c.press_equals();
        assert_eq!(c.display_text(), "11.900.000");

        // Comisión: 50.000.000 * 2% = 1.000.000
        c.clear_all();
        c.set_value(50_000_000.0);
        c.press_op(CalcOp::Mul);
        c.set_value(2.0);
        c.press_percent();
        c.press_equals();
        assert_eq!(c.display_text(), "1.000.000");
    }

    #[test]
    fn division_by_zero_recovers() {
        let mut c = CalculatorState::default();
        c.set_value(100.0);
        c.press_op(CalcOp::Div);
        c.set_value(0.0);
        c.press_equals();
        assert_eq!(c.display_text(), "Error");

        c.push_digit('5');
        assert_eq!(c.display_text(), "5");
    }
}
