use crate::geo::MERCATOR_R;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// Edición de metadatos de un predio (guardada por ROL SII completo, p.ej. "7301-218-36").
#[derive(Clone, Debug, Default)]
pub struct MetaEdit {
    pub name: String,
    pub folder: String,
    pub desc: String,
    pub links: Vec<String>,
}

/// Geometría editada de un predio (anillo exterior en WGS 84 lon/lat para portabilidad total).
#[derive(Clone, Debug)]
pub struct GeomEdit {
    /// Vértices en WGS 84 (lon, lat)
    pub ring_lonlat: Vec<(f64, f64)>,
    /// Vértices preproyectados en metros Web Mercator relativos al origen actual del Dataset
    pub ring_merc: Vec<[f32; 2]>,
    pub bbox: (f32, f32, f32, f32),
    pub area_m2: f32,
}

/// Grupo de múltiples roles fusionados por el usuario.
#[derive(Clone, Debug)]
pub struct MergedGroup {
    pub id: u32,
    pub name: String,
    pub folder: String,
    pub desc: String,
    pub links: Vec<String>,
    pub roles: Vec<String>, // ROL SII completo: "7301-218-36"
}

#[derive(Clone, Default)]
pub struct UserEdits {
    pub meta: HashMap<String, MetaEdit>,
    pub geoms: HashMap<String, GeomEdit>,
    pub groups: Vec<MergedGroup>,
    /// Índice rápido rol_completo -> índice en `groups`
    pub role_to_group: HashMap<String, usize>,
    pub next_group_id: u32,
    /// Colores personalizados por carpeta: nombre -> ((lr,lg,lb), (fr,fg,fb,fa))
    pub folder_colors: HashMap<String, ((u8, u8, u8), (u8, u8, u8, u8))>,
    /// Orden personalizado de carpetas (persistido en cambios_usuario.txt)
    pub folder_order: Vec<String>,
    /// Carpetas eliminadas/ocultas por el usuario (evita que reaparezcan carpetas estándar)
    pub hidden_folders: Vec<String>,
}

#[inline]
pub fn lonlat_to_merc_rel(lon: f64, lat: f64, origin_mx: f64, origin_my: f64) -> [f32; 2] {
    let lat_c = lat.clamp(-85.05112878, 85.05112878);
    let mx = MERCATOR_R * lon.to_radians();
    let my = MERCATOR_R * (std::f64::consts::FRAC_PI_4 + lat_c.to_radians() * 0.5).tan().ln();
    [(mx - origin_mx) as f32, (my - origin_my) as f32]
}

/// Calcula el área real aproximada en m² corrigiendo el factor de escala cos²(lat) de Web Mercator.
pub fn compute_area_m2_from_merc(ring: &[[f32; 2]], origin_my: f64) -> f32 {
    if ring.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0_f64;
    let mut avg_my = 0.0_f64;
    let n = ring.len();
    for i in 0..n {
        let p1 = ring[i];
        let p2 = ring[(i + 1) % n];
        sum += p1[0] as f64 * p2[1] as f64 - p2[0] as f64 * p1[1] as f64;
        avg_my += p1[1] as f64;
    }
    let area_merc = sum.abs() * 0.5;
    avg_my = avg_my / (n as f64) + origin_my;
    let lat_rad = 2.0 * (avg_my / MERCATOR_R).exp().atan() - std::f64::consts::FRAC_PI_2;
    let cos_lat = lat_rad.cos();
    (area_merc * cos_lat * cos_lat) as f32
}

pub fn build_geom_edit_from_merc(
    ring_merc: Vec<[f32; 2]>,
    origin_mx: f64,
    origin_my: f64,
) -> GeomEdit {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut ring_lonlat = Vec::with_capacity(ring_merc.len());
    for p in &ring_merc {
        min_x = min_x.min(p[0]);
        min_y = min_y.min(p[1]);
        max_x = max_x.max(p[0]);
        max_y = max_y.max(p[1]);
        let (lon, lat) = crate::geo::mercator_to_lonlat(p[0] as f64 + origin_mx, p[1] as f64 + origin_my);
        ring_lonlat.push((lon, lat));
    }
    let area_m2 = compute_area_m2_from_merc(&ring_merc, origin_my);
    GeomEdit {
        ring_lonlat,
        ring_merc,
        bbox: (min_x, min_y, max_x, max_y),
        area_m2,
    }
}

/// Escape seguro para formato de línea UTF-8 sin dependencias externas.
fn rol_sort_key(rol: &str) -> (u32, u32, u32) {
    let mut it = rol.split('-');
    let c = it.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let m = it.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let p = it.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    (c, m, p)
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '|' => out.push_str("\\p"),
            _ => out.push(ch),
        }
    }
    out
}

fn unesc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('p') => out.push('|'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

impl UserEdits {
    pub fn load(path: &Path, origin_mx: f64, origin_my: f64) -> Self {
        let mut edits = Self {
            next_group_id: 1,
            ..Default::default()
        };
        let Ok(content) = fs::read_to_string(path) else {
            return edits;
        };
        for line in content.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            match parts[0] {
                "META" if parts.len() >= 6 => {
                    let rol = unesc(parts[1]);
                    let links: Vec<String> = parts[5]
                        .split('|')
                        .filter(|s| !s.is_empty())
                        .map(unesc)
                        .collect();
                    edits.meta.insert(
                        rol,
                        MetaEdit {
                            name: unesc(parts[2]),
                            folder: unesc(parts[3]),
                            desc: unesc(parts[4]),
                            links,
                        },
                    );
                }
                "GEOM" if parts.len() >= 3 => {
                    let rol = unesc(parts[1]);
                    let mut ring_lonlat = Vec::new();
                    let mut ring_merc = Vec::new();
                    let mut min_x = f32::INFINITY;
                    let mut min_y = f32::INFINITY;
                    let mut max_x = f32::NEG_INFINITY;
                    let mut max_y = f32::NEG_INFINITY;
                    for pair in parts[2].split(';') {
                        let mut it = pair.split(',');
                        if let (Some(ls), Some(las)) = (it.next(), it.next()) {
                            if let (Ok(lon), Ok(lat)) = (ls.parse::<f64>(), las.parse::<f64>()) {
                                let m = lonlat_to_merc_rel(lon, lat, origin_mx, origin_my);
                                min_x = min_x.min(m[0]);
                                min_y = min_y.min(m[1]);
                                max_x = max_x.max(m[0]);
                                max_y = max_y.max(m[1]);
                                ring_lonlat.push((lon, lat));
                                ring_merc.push(m);
                            }
                        }
                    }
                    if ring_merc.len() >= 3 {
                        let area_m2 = compute_area_m2_from_merc(&ring_merc, origin_my);
                        edits.geoms.insert(
                            rol,
                            GeomEdit {
                                ring_lonlat,
                                ring_merc,
                                bbox: (min_x, min_y, max_x, max_y),
                                area_m2,
                            },
                        );
                    }
                }
                "GROUP" if parts.len() >= 7 => {
                    let id = parts[1].parse::<u32>().unwrap_or(edits.next_group_id);
                    edits.next_group_id = edits.next_group_id.max(id + 1);
                    let links: Vec<String> = parts[5]
                        .split('|')
                        .filter(|s| !s.is_empty())
                        .map(unesc)
                        .collect();
                    let mut roles: Vec<String> = Vec::new();
                    for raw_r in parts[6].split(',') {
                        let r = unesc(raw_r.trim());
                        if !r.is_empty() && !roles.contains(&r) {
                            roles.push(r);
                        }
                    }
                    if !roles.is_empty() {
                        edits.groups.push(MergedGroup {
                            id,
                            name: unesc(parts[2]),
                            folder: unesc(parts[3]),
                            desc: unesc(parts[4]),
                            links,
                            roles,
                        });
                    }
                }
                "COLOR" if parts.len() >= 4 => {
                    let fname = unesc(parts[1]);
                    let mut lit = parts[2].split(',');
                    let mut fit = parts[3].split(',');
                    if let (
                        Some(lr),
                        Some(lg),
                        Some(lb),
                        Some(fr),
                        Some(fg),
                        Some(fb),
                        Some(fa),
                    ) = (
                        lit.next().and_then(|s| s.parse::<u8>().ok()),
                        lit.next().and_then(|s| s.parse::<u8>().ok()),
                        lit.next().and_then(|s| s.parse::<u8>().ok()),
                        fit.next().and_then(|s| s.parse::<u8>().ok()),
                        fit.next().and_then(|s| s.parse::<u8>().ok()),
                        fit.next().and_then(|s| s.parse::<u8>().ok()),
                        fit.next().and_then(|s| s.parse::<u8>().ok()),
                    ) {
                        edits.folder_colors.insert(fname, ((lr, lg, lb), (fr, fg, fb, fa)));
                    }
                }
                "FOLDER_ORDER" if parts.len() >= 2 => {
                    edits.folder_order.clear();
                    for raw in &parts[1..] {
                        let name = unesc(raw).trim().to_owned();
                        if !name.is_empty() && !edits.folder_order.contains(&name) {
                            edits.folder_order.push(name);
                        }
                    }
                }
                "HIDDEN_FOLDERS" if parts.len() >= 2 => {
                    edits.hidden_folders.clear();
                    for raw in &parts[1..] {
                        let name = unesc(raw).trim().to_owned();
                        if !name.is_empty() && !edits.hidden_folders.contains(&name) {
                            edits.hidden_folders.push(name);
                        }
                    }
                }
                _ => {}
            }
        }
        edits.rebuild_group_index();
        edits
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut out = String::from("# Visor de Roles - Cambios de usuario (UTF-8)\n");

        let mut meta_keys: Vec<&String> = self.meta.keys().collect();
        meta_keys.sort_by_key(|k| rol_sort_key(k));
        for rol in meta_keys {
            let m = &self.meta[rol];
            let links_s = m.links.iter().map(|s| esc(s)).collect::<Vec<_>>().join("|");
            out.push_str(&format!(
                "META\t{}\t{}\t{}\t{}\t{}\n",
                esc(rol),
                esc(&m.name),
                esc(&m.folder),
                esc(&m.desc),
                links_s
            ));
        }

        let mut geom_keys: Vec<&String> = self.geoms.keys().collect();
        geom_keys.sort_by_key(|k| rol_sort_key(k));
        for rol in geom_keys {
            let g = &self.geoms[rol];
            let coords_s = g
                .ring_lonlat
                .iter()
                .map(|(lon, lat)| format!("{lon:.7},{lat:.7}"))
                .collect::<Vec<_>>()
                .join(";");
            out.push_str(&format!("GEOM\t{}\t{}\n", esc(rol), coords_s));
        }

        for g in &self.groups {
            let links_s = g.links.iter().map(|s| esc(s)).collect::<Vec<_>>().join("|");
            let roles_s = g.roles.iter().map(|s| esc(s)).collect::<Vec<_>>().join(",");
            out.push_str(&format!(
                "GROUP\t{}\t{}\t{}\t{}\t{}\t{}\n",
                g.id,
                esc(&g.name),
                esc(&g.folder),
                esc(&g.desc),
                links_s,
                roles_s
            ));
        }

        let mut color_keys: Vec<&String> = self.folder_colors.keys().collect();
        color_keys.sort();
        for fname in color_keys {
            let ((lr, lg, lb), (fr, fg, fb, fa)) = self.folder_colors[fname];
            out.push_str(&format!(
                "COLOR\t{}\t{lr},{lg},{lb}\t{fr},{fg},{fb},{fa}\n",
                esc(fname)
            ));
        }

        if !self.folder_order.is_empty() {
            let items = self
                .folder_order
                .iter()
                .map(|s| esc(s))
                .collect::<Vec<_>>()
                .join("\t");
            out.push_str(&format!("FOLDER_ORDER\t{items}\n"));
        }

        if !self.hidden_folders.is_empty() {
            let items = self
                .hidden_folders
                .iter()
                .map(|s| esc(s))
                .collect::<Vec<_>>()
                .join("\t");
            out.push_str(&format!("HIDDEN_FOLDERS\t{items}\n"));
        }

        fs::write(path, out).map_err(|e| format!("Error guardando cambios: {e}"))
    }

    pub fn rebuild_group_index(&mut self) {
        self.role_to_group.clear();
        for (gi, g) in self.groups.iter().enumerate() {
            for r in &g.roles {
                self.role_to_group.insert(r.clone(), gi);
            }
        }
    }

    pub fn group_for_role(&self, rol_completo: &str) -> Option<&MergedGroup> {
        let &gi = self.role_to_group.get(rol_completo)?;
        self.groups.get(gi)
    }

    pub fn group_for_role_mut(&mut self, rol_completo: &str) -> Option<&mut MergedGroup> {
        let &gi = self.role_to_group.get(rol_completo)?;
        self.groups.get_mut(gi)
    }

    pub fn create_group(
        &mut self,
        name: String,
        folder: String,
        desc: String,
        links: Vec<String>,
        roles: Vec<String>,
    ) {
        // Deduplicar roles (por si el usuario seleccionó 2 polígonos con el mismo ROL)
        let mut unique_roles: Vec<String> = Vec::with_capacity(roles.len());
        for r in roles {
            if !r.is_empty() && !unique_roles.contains(&r) {
                unique_roles.push(r);
            }
        }
        if unique_roles.is_empty() {
            return;
        }

        // Retirar roles de grupos anteriores y limpiar META individual obsoleta para que nunca tape la fusión
        for g in &mut self.groups {
            g.roles.retain(|r| !unique_roles.contains(r));
        }
        self.groups.retain(|g| !g.roles.is_empty());
        for r in &unique_roles {
            self.meta.remove(r);
        }

        let id = self.next_group_id;
        self.next_group_id += 1;
        self.groups.push(MergedGroup {
            id,
            name,
            folder,
            desc,
            links,
            roles: unique_roles,
        });
        self.rebuild_group_index();
    }

    pub fn dissolve_group(&mut self, group_id: u32) {
        self.groups.retain(|g| g.id != group_id);
        self.rebuild_group_index();
    }

    pub fn total_changes(&self) -> usize {
        self.meta.len()
            + self.geoms.len()
            + self.groups.len()
            + self.folder_colors.len()
            + usize::from(!self.folder_order.is_empty())
            + self.hidden_folders.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_folder_order_and_hidden_folders() {
        let dir = std::env::temp_dir().join(format!(
            "visor_roles_edits_test_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("cambios_usuario.txt");

        let mut edits = UserEdits::default();
        edits.folder_order = vec![
            "Favoritos".into(),
            "Mi carpeta ñ|1".into(),
            "En venta/Campos".into(),
            "En venta/Terrenos".into(),
        ];
        edits.hidden_folders = vec!["En estudio".into(), "En venta/Locales".into()];
        edits.save(&path).expect("save edits");

        let loaded = UserEdits::load(&path, 0.0, 0.0);
        assert_eq!(loaded.folder_order, edits.folder_order);
        assert_eq!(loaded.hidden_folders, edits.hidden_folders);
        assert_eq!(loaded.total_changes(), 3);

        let _ = fs::remove_dir_all(&dir);
    }
}
