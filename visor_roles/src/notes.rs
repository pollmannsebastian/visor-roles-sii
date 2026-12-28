use eframe::egui::Color32;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

const MAGIC_V2: &[u8; 8] = b"NOTASBN2";

#[derive(Clone, Debug)]
pub struct NoteFolder {
    pub name: String,
    pub stroke: Color32,
    pub fill_base: (u8, u8, u8, u8), // RGBA unmultiplied exacto desde Propiedades.kml
    pub prop_count: usize,
}

impl NoteFolder {
    #[allow(dead_code)]
    pub fn fill_with_opacity(&self, opacity_mult: f32) -> Color32 {
        let (r, g, b, a) = self.fill_base;
        let scaled = ((a as f32) * opacity_mult).clamp(0.0, 230.0) as u8;
        Color32::from_rgba_unmultiplied(r, g, b, scaled)
    }
}

#[derive(Clone, Debug)]
pub struct NoteEntry {
    pub sii_idx: u32,
    pub folder_idx: u16,
    pub group_roles_count: u16,
    pub name: String,
    pub method: String,
    pub desc: String,
    pub links: Vec<String>,
    pub grouped_roles: String,
}

pub struct NotesStore {
    pub folders: Vec<NoteFolder>,
    pub entries: Vec<NoteEntry>,
    by_prop: HashMap<u32, Vec<usize>>,
}

#[inline]
fn rd_u16(buf: &[u8], off: &mut usize) -> u16 {
    let v = u16::from_le_bytes(buf[*off..*off + 2].try_into().unwrap());
    *off += 2;
    v
}

#[inline]
fn rd_u32(buf: &[u8], off: &mut usize) -> u32 {
    let v = u32::from_le_bytes(buf[*off..*off + 4].try_into().unwrap());
    *off += 4;
    v
}

fn rd_str(strings: &[u8], off: u32, len: u32) -> String {
    if len == 0 {
        return String::new();
    }
    let s = off as usize;
    let e = s + len as usize;
    std::str::from_utf8(&strings[s..e]).unwrap_or("").to_owned()
}

pub fn default_folder_colors(name: &str) -> (Color32, (u8, u8, u8, u8)) {
    match name {
        "Favoritos" => (Color32::from_rgb(25, 118, 210), (255, 255, 255, 56)),
        "En estudio" => (Color32::from_rgb(38, 166, 154), (255, 255, 255, 56)),
        "Conocidos" => (Color32::from_rgb(92, 107, 192), (239, 83, 80, 64)),
        "Roles" => (Color32::from_rgb(211, 47, 47), (239, 83, 80, 58)),
        f if f.starts_with("En venta") => (Color32::from_rgb(211, 47, 47), (255, 167, 38, 72)),
        other => {
            // Paleta armónica determinista para cualquier carpeta creada por el usuario
            const PALETTE: &[(u8, u8, u8)] = &[
                (14, 165, 233),
                (16, 185, 129),
                (168, 85, 247),
                (245, 158, 11),
                (244, 63, 94),
                (20, 184, 166),
                (99, 102, 241),
                (132, 204, 22),
            ];
            let mut h = 5381usize;
            for b in other.bytes() {
                h = h.wrapping_mul(33).wrapping_add(b as usize);
            }
            let (r, g, b) = PALETTE[h % PALETTE.len()];
            (Color32::from_rgb(r, g, b), (r, g, b, 58))
        }
    }
}

impl NotesStore {
    pub fn empty() -> Self {
        Self {
            folders: Vec::new(),
            entries: Vec::new(),
            by_prop: HashMap::new(),
        }
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let buf = fs::read(path)
            .map_err(|e| format!("No se pudo leer {}: {}", path.display(), e))?;
        if buf.len() < 24 {
            return Err("Archivo notas.bin demasiado pequeño.".into());
        }
        if &buf[0..8] != MAGIC_V2 {
            return Err("Cabecera inválida en notas.bin (esperado NOTASBN2).".into());
        }

        let mut off = 8usize;
        let version = rd_u32(&buf, &mut off);
        if version != 2 {
            return Err(format!("Versión de notas.bin no soportada: {version}"));
        }
        let num_folders = rd_u32(&buf, &mut off) as usize;
        let num_entries = rd_u32(&buf, &mut off) as usize;
        let strings_len = rd_u32(&buf, &mut off) as usize;

        let expected = 24 + num_folders * 16 + num_entries * 48 + strings_len;
        if buf.len() != expected {
            return Err(format!(
                "Tamaño inesperado en notas.bin: {} (esperado {expected}).",
                buf.len()
            ));
        }

        let mut raw_folders = Vec::with_capacity(num_folders);
        for _ in 0..num_folders {
            let no = rd_u32(&buf, &mut off);
            let nl = rd_u32(&buf, &mut off);
            let line_rgba = rd_u32(&buf, &mut off);
            let fill_rgba = rd_u32(&buf, &mut off);
            raw_folders.push((no, nl, line_rgba, fill_rgba));
        }

        let mut raw_entries = Vec::with_capacity(num_entries);
        for _ in 0..num_entries {
            let sii_idx = rd_u32(&buf, &mut off);
            let folder_idx = rd_u16(&buf, &mut off);
            let group_roles_count = rd_u16(&buf, &mut off);
            let name_o = rd_u32(&buf, &mut off);
            let name_l = rd_u32(&buf, &mut off);
            let met_o = rd_u32(&buf, &mut off);
            let met_l = rd_u32(&buf, &mut off);
            let desc_o = rd_u32(&buf, &mut off);
            let desc_l = rd_u32(&buf, &mut off);
            let links_o = rd_u32(&buf, &mut off);
            let links_l = rd_u32(&buf, &mut off);
            let grp_o = rd_u32(&buf, &mut off);
            let grp_l = rd_u32(&buf, &mut off);
            raw_entries.push((
                sii_idx,
                folder_idx,
                group_roles_count,
                name_o,
                name_l,
                met_o,
                met_l,
                desc_o,
                desc_l,
                links_o,
                links_l,
                grp_o,
                grp_l,
            ));
        }

        let strings = &buf[off..off + strings_len];

        let mut folders: Vec<NoteFolder> = raw_folders
            .into_iter()
            .map(|(no, nl, line_rgba, fill_rgba)| {
                let lr = ((line_rgba >> 24) & 0xff) as u8;
                let lg = ((line_rgba >> 16) & 0xff) as u8;
                let lb = ((line_rgba >> 8) & 0xff) as u8;
                let fr = ((fill_rgba >> 24) & 0xff) as u8;
                let fg = ((fill_rgba >> 16) & 0xff) as u8;
                let fb = ((fill_rgba >> 8) & 0xff) as u8;
                let fa = (fill_rgba & 0xff) as u8;
                NoteFolder {
                    name: rd_str(strings, no, nl),
                    stroke: Color32::from_rgb(lr, lg, lb),
                    fill_base: (fr, fg, fb, fa),
                    prop_count: 0,
                }
            })
            .collect();

        let mut entries = Vec::with_capacity(num_entries);
        let mut by_prop: HashMap<u32, Vec<usize>> = HashMap::with_capacity(num_entries);
        let mut folder_seen: Vec<HashSet<u32>> =
            (0..folders.len()).map(|_| HashSet::new()).collect();

        for (
            sii_idx,
            folder_idx,
            group_roles_count,
            name_o,
            name_l,
            met_o,
            met_l,
            desc_o,
            desc_l,
            links_o,
            links_l,
            grp_o,
            grp_l,
        ) in raw_entries
        {
            let links_raw = rd_str(strings, links_o, links_l);
            let links: Vec<String> = links_raw
                .lines()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned())
                .collect();

            let e_idx = entries.len();
            entries.push(NoteEntry {
                sii_idx,
                folder_idx,
                group_roles_count,
                name: rd_str(strings, name_o, name_l),
                method: rd_str(strings, met_o, met_l),
                desc: rd_str(strings, desc_o, desc_l),
                links,
                grouped_roles: rd_str(strings, grp_o, grp_l),
            });
            by_prop.entry(sii_idx).or_default().push(e_idx);
            if let Some(set) = folder_seen.get_mut(folder_idx as usize) {
                set.insert(sii_idx);
            }
        }

        for (f, set) in folders.iter_mut().zip(folder_seen.into_iter()) {
            f.prop_count = set.len();
        }

        Ok(Self {
            folders,
            entries,
            by_prop,
        })
    }

    pub fn ensure_folder(&mut self, name: &str) -> u16 {
        if let Some(i) = self.folders.iter().position(|f| f.name == name) {
            return i as u16;
        }
        let (stroke, fill_base) = default_folder_colors(name);
        let idx = self.folders.len();
        self.folders.push(NoteFolder {
            name: name.to_owned(),
            stroke,
            fill_base,
            prop_count: 0,
        });
        idx as u16
    }

    #[inline]
    pub fn folder_colors_by_name(&self, name: &str) -> (Color32, (u8, u8, u8, u8)) {
        if let Some(f) = self.folders.iter().find(|f| f.name == name) {
            (f.stroke, f.fill_base)
        } else {
            default_folder_colors(name)
        }
    }

    pub fn set_folder_colors(&mut self, name: &str, stroke: Color32, fill_base: (u8, u8, u8, u8)) {
        let idx = self.ensure_folder(name) as usize;
        if let Some(f) = self.folders.get_mut(idx) {
            f.stroke = stroke;
            f.fill_base = fill_base;
        }
    }

    /// Renombra una carpeta in-place conservando `folder_idx` para entradas legacy.
    /// Si el destino ya existe, reasigna entradas legacy al índice destino.
    pub fn rename_folder(&mut self, old_name: &str, new_name: &str) -> bool {
        if old_name == new_name {
            return false;
        }
        let Some(old_idx) = self.folders.iter().position(|f| f.name == old_name) else {
            self.ensure_folder(new_name);
            return false;
        };
        if let Some(new_idx) = self.folders.iter().position(|f| f.name == new_name) {
            if new_idx != old_idx {
                let target = new_idx as u16;
                let src = old_idx as u16;
                for e in &mut self.entries {
                    if e.folder_idx == src {
                        e.folder_idx = target;
                    }
                }
                self.folders[old_idx].prop_count = 0;
            }
            return true;
        }
        self.folders[old_idx].name = new_name.to_owned();
        true
    }

    /// Elimina físicamente una carpeta si no existen entradas legacy indexadas por `folder_idx`.
    pub fn remove_folder_if_unused(&mut self, name: &str) -> bool {
        if !self.entries.is_empty() {
            if let Some(f) = self.folders.iter_mut().find(|f| f.name == name) {
                f.prop_count = 0;
            }
            return false;
        }
        let before = self.folders.len();
        self.folders.retain(|f| f.name != name);
        self.folders.len() != before
    }

    #[allow(dead_code)]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    #[allow(dead_code)]
    pub fn prop_count(&self) -> usize {
        self.by_prop.len()
    }

    #[inline]
    pub fn entries_for(&self, sii_idx: u32) -> Option<&[usize]> {
        self.by_prop.get(&sii_idx).map(|v| v.as_slice())
    }

    pub fn primary_entry_for(&self, sii_idx: u32) -> Option<&NoteEntry> {
        let ei = *self.by_prop.get(&sii_idx)?.first()?;
        Some(&self.entries[ei])
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<u32> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for e in &self.entries {
            if seen.contains(&e.sii_idx) {
                continue;
            }
            let folder_name = self
                .folders
                .get(e.folder_idx as usize)
                .map(|f| f.name.as_str())
                .unwrap_or("");
            if e.name.to_lowercase().contains(&q)
                || e.desc.to_lowercase().contains(&q)
                || folder_name.to_lowercase().contains(&q)
                || e.links.iter().any(|l| l.to_lowercase().contains(&q))
            {
                seen.insert(e.sii_idx);
                out.push(e.sii_idx);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    pub fn all_prop_indices(&self) -> impl Iterator<Item = u32> + '_ {
        self.by_prop.keys().copied()
    }
}
