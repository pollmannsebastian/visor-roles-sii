use crate::spatial::ScaleHilbertBvh;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

const MAGIC: &[u8; 8] = b"ROLESBN1";

#[derive(Clone, Debug)]
pub struct ComunaInfo {
    pub name: String,
    pub code: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Property {
    pub area_m2: f32,
    pub comuna_idx: u16,
    pub destino: u16,
    pub manzana: u32,
    pub predio: u32,
    pub poly_start: u32,
    pub poly_count: u32,
    pub dir_off: u32,
    pub dir_len: u32,
    pub bc_off: u32,
    pub bc_len: u32,
    pub avaluo: u64,
    pub semestre: u16,
    pub agno: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct PolyPart {
    pub ring_start: u32,
    pub ring_count: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Ring {
    pub vert_start: u32,
    pub vert_count: u32,
}

pub struct Dataset {
    pub origin_mx: f64,
    pub origin_my: f64,
    pub global_bounds: (f32, f32, f32, f32),
    pub comunas: Vec<ComunaInfo>,
    pub props: Vec<Property>,
    /// Array SoA de AABBs `[min_x, min_y, max_x, max_y]` (4 cajas por línea de caché de 64B).
    pub bboxes: Vec<[f32; 4]>,
    pub polys: Vec<PolyPart>,
    pub rings: Vec<Ring>,
    /// Vértices en metros Web Mercator relativos a (origin_mx, origin_my)
    pub verts: Vec<[f32; 2]>,
    /// Arena UTF-8 deduplicada (1 sola asignación para todas las propiedades)
    strings: Vec<u8>,
    /// Índice espacial Hilbert BVH empaquetado con poda de escala y bitmask de comunas
    pub bvh: ScaleHilbertBvh,
    /// Índice plano ordenado (1 sola asignación): `((manzana << 32) | predio, prop_idx)`
    rol_sorted: Vec<(u64, u32)>,
    /// Destinos distintos presentes en los datos
    pub destinos: Vec<char>,
}

#[inline(always)]
fn rd_u16(buf: &[u8], off: &mut usize) -> u16 {
    let v = u16::from_le_bytes(buf[*off..*off + 2].try_into().unwrap());
    *off += 2;
    v
}

#[inline(always)]
fn rd_u32(buf: &[u8], off: &mut usize) -> u32 {
    let v = u32::from_le_bytes(buf[*off..*off + 4].try_into().unwrap());
    *off += 4;
    v
}

#[inline(always)]
fn rd_u64(buf: &[u8], off: &mut usize) -> u64 {
    let v = u64::from_le_bytes(buf[*off..*off + 8].try_into().unwrap());
    *off += 8;
    v
}

#[inline(always)]
fn rd_f32(buf: &[u8], off: &mut usize) -> f32 {
    let v = f32::from_le_bytes(buf[*off..*off + 4].try_into().unwrap());
    *off += 4;
    v
}

#[inline(always)]
fn rd_f64(buf: &[u8], off: &mut usize) -> f64 {
    let v = f64::from_le_bytes(buf[*off..*off + 8].try_into().unwrap());
    *off += 8;
    v
}

#[inline(always)]
fn pack_mp(manzana: u32, predio: u32) -> u64 {
    ((manzana as u64) << 32) | (predio as u64)
}

/// Búsqueda de subcadena ASCII insensible a mayúsculas con CERO asignaciones de heap.
#[inline]
fn contains_ascii_ci(haystack: &str, needle_upper: &[u8]) -> bool {
    let hb = haystack.as_bytes();
    let n = needle_upper.len();
    if n == 0 {
        return true;
    }
    if n > hb.len() {
        return false;
    }
    let first = needle_upper[0];
    let limit = hb.len() - n;
    let mut i = 0;
    while i <= limit {
        if hb[i].to_ascii_uppercase() == first {
            let mut matched = true;
            let mut j = 1;
            while j < n {
                if hb[i + j].to_ascii_uppercase() != needle_upper[j] {
                    matched = false;
                    break;
                }
                j += 1;
            }
            if matched {
                return true;
            }
        }
        i += 1;
    }
    false
}

impl Dataset {
    pub fn empty() -> Self {
        Self {
            origin_mx: 0.0,
            origin_my: 0.0,
            global_bounds: (-1000.0, -1000.0, 1000.0, 1000.0),
            comunas: Vec::new(),
            props: Vec::new(),
            bboxes: Vec::new(),
            polys: Vec::new(),
            rings: Vec::new(),
            verts: Vec::new(),
            strings: Vec::new(),
            bvh: ScaleHilbertBvh::build(&[], &[], &[], &[], &[], (-1000.0, -1000.0, 1000.0, 1000.0)),
            rol_sorted: Vec::new(),
            destinos: Vec::new(),
        }
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let buf = fs::read(path)
            .map_err(|e| format!("No se pudo leer {}: {}", path.display(), e))?;
        if buf.len() < 64 {
            return Err("Archivo binario demasiado pequeño.".into());
        }
        if &buf[0..8] != MAGIC {
            return Err("Cabecera inválida en roles.bin (esperado ROLESBN1).".into());
        }

        let mut off = 8usize;
        let version = rd_u32(&buf, &mut off);
        if version != 1 {
            return Err(format!("Versión no soportada: {version}"));
        }
        let num_comunas = rd_u32(&buf, &mut off) as usize;
        let num_props = rd_u32(&buf, &mut off) as usize;
        let num_polys = rd_u32(&buf, &mut off) as usize;
        let num_rings = rd_u32(&buf, &mut off) as usize;
        let num_verts = rd_u32(&buf, &mut off) as usize;
        let strings_len = rd_u32(&buf, &mut off) as usize;
        let origin_mx = rd_f64(&buf, &mut off);
        let origin_my = rd_f64(&buf, &mut off);
        off = 64;

        let expected = 64
            + num_comunas * 12
            + num_props * 72
            + num_polys * 8
            + num_rings * 8
            + num_verts * 8
            + strings_len;
        if buf.len() != expected {
            return Err(format!(
                "Tamaño inesperado en roles.bin: {} bytes (esperado {} bytes).",
                buf.len(),
                expected
            ));
        }

        let mut raw_comunas = Vec::with_capacity(num_comunas);
        for _ in 0..num_comunas {
            let name_off = rd_u32(&buf, &mut off) as usize;
            let name_len = rd_u32(&buf, &mut off) as usize;
            let code = rd_u32(&buf, &mut off);
            raw_comunas.push((name_off, name_len, code));
        }

        let mut props = Vec::with_capacity(num_props);
        let mut bboxes = Vec::with_capacity(num_props);
        let mut prop_comunas = Vec::with_capacity(num_props);
        let mut prop_destinos = Vec::with_capacity(num_props);
        let mut prop_areas = Vec::with_capacity(num_props);
        let mut prop_avaluos = Vec::with_capacity(num_props);
        let mut rol_sorted = Vec::with_capacity(num_props);
        let mut dest_counts: HashMap<char, usize> = HashMap::with_capacity(32);

        let mut g_min_x = f32::INFINITY;
        let mut g_min_y = f32::INFINITY;
        let mut g_max_x = f32::NEG_INFINITY;
        let mut g_max_y = f32::NEG_INFINITY;

        for idx in 0..num_props {
            let min_x = rd_f32(&buf, &mut off);
            let min_y = rd_f32(&buf, &mut off);
            let max_x = rd_f32(&buf, &mut off);
            let max_y = rd_f32(&buf, &mut off);
            let area_m2 = rd_f32(&buf, &mut off);
            let comuna_idx = rd_u16(&buf, &mut off);
            let destino = rd_u16(&buf, &mut off);
            let manzana = rd_u32(&buf, &mut off);
            let predio = rd_u32(&buf, &mut off);
            let poly_start = rd_u32(&buf, &mut off);
            let poly_count = rd_u32(&buf, &mut off);
            let dir_off = rd_u32(&buf, &mut off);
            let dir_len = rd_u32(&buf, &mut off);
            let bc_off = rd_u32(&buf, &mut off);
            let bc_len = rd_u32(&buf, &mut off);
            let avaluo = rd_u64(&buf, &mut off);
            let semestre = rd_u16(&buf, &mut off);
            let agno = rd_u16(&buf, &mut off);
            let _pad = rd_u32(&buf, &mut off);

            g_min_x = g_min_x.min(min_x);
            g_min_y = g_min_y.min(min_y);
            g_max_x = g_max_x.max(max_x);
            g_max_y = g_max_y.max(max_y);

            if destino != 0 {
                if let Some(ch) = char::from_u32(destino as u32) {
                    *dest_counts.entry(ch).or_insert(0) += 1;
                }
            }

            props.push(Property {
                area_m2,
                comuna_idx,
                destino,
                manzana,
                predio,
                poly_start,
                poly_count,
                dir_off,
                dir_len,
                bc_off,
                bc_len,
                avaluo,
                semestre,
                agno,
            });
            bboxes.push([min_x, min_y, max_x, max_y]);
            prop_comunas.push(comuna_idx);
            prop_destinos.push(destino);
            prop_areas.push(area_m2);
            prop_avaluos.push(avaluo);
            rol_sorted.push((pack_mp(manzana, predio), idx as u32));
        }

        let polys_slice = &buf[off..off + num_polys * 8];
        off += num_polys * 8;
        let rings_slice = &buf[off..off + num_rings * 8];
        off += num_rings * 8;
        let verts_slice = &buf[off..off + num_verts * 8];
        off += num_verts * 8;
        let strings_slice = &buf[off..off + strings_len];

        let global_bounds = (g_min_x, g_min_y, g_max_x, g_max_y);

        // Solapar en paralelo: parseo de geometría + ordenamiento de índice ROL + Hilbert BVH 3-tier
        let ((polys, rings, verts, strings), bvh) = std::thread::scope(|s| {
            let geom_handle = s.spawn(|| {
                let mut polys = Vec::with_capacity(num_polys);
                for chunk in polys_slice.chunks_exact(8) {
                    polys.push(PolyPart {
                        ring_start: u32::from_le_bytes(chunk[0..4].try_into().unwrap()),
                        ring_count: u32::from_le_bytes(chunk[4..8].try_into().unwrap()),
                    });
                }
                let mut rings = Vec::with_capacity(num_rings);
                for chunk in rings_slice.chunks_exact(8) {
                    rings.push(Ring {
                        vert_start: u32::from_le_bytes(chunk[0..4].try_into().unwrap()),
                        vert_count: u32::from_le_bytes(chunk[4..8].try_into().unwrap()),
                    });
                }
                let mut verts = Vec::with_capacity(num_verts);
                for chunk in verts_slice.chunks_exact(8) {
                    verts.push([
                        f32::from_le_bytes(chunk[0..4].try_into().unwrap()),
                        f32::from_le_bytes(chunk[4..8].try_into().unwrap()),
                    ]);
                }
                let strings = strings_slice.to_vec();
                (polys, rings, verts, strings)
            });

            let rol_handle = s.spawn(|| {
                rol_sorted.sort_unstable_by_key(|&(k, _)| k);
            });

            let bvh = ScaleHilbertBvh::build(
                &bboxes,
                &prop_comunas,
                &prop_destinos,
                &prop_areas,
                &prop_avaluos,
                global_bounds,
            );
            rol_handle.join().unwrap();
            (geom_handle.join().unwrap(), bvh)
        });

        let comunas = raw_comunas
            .into_iter()
            .map(|(so, sl, code)| {
                let name = std::str::from_utf8(&strings[so..so + sl])
                    .unwrap_or("?")
                    .to_owned();
                ComunaInfo { name, code }
            })
            .collect();

        let mut dest_vec: Vec<(char, usize)> = dest_counts.into_iter().collect();
        dest_vec.sort_by(|a, b| b.1.cmp(&a.1));
        let destinos = dest_vec.into_iter().map(|(c, _)| c).collect();

        Ok(Self {
            origin_mx,
            origin_my,
            global_bounds,
            comunas,
            props,
            bboxes,
            polys,
            rings,
            verts,
            strings,
            bvh,
            rol_sorted,
            destinos,
        })
    }

    #[inline(always)]
    pub fn str_slice(&self, off: u32, len: u32) -> &str {
        if len == 0 {
            return "";
        }
        let s = off as usize;
        let e = s + len as usize;
        std::str::from_utf8(&self.strings[s..e]).unwrap_or("")
    }

    #[inline(always)]
    pub fn direccion(&self, p: &Property) -> &str {
        let s = self.str_slice(p.dir_off, p.dir_len);
        if s.is_empty() {
            "Sin dato"
        } else {
            s
        }
    }

    #[inline(always)]
    pub fn bien_comun(&self, p: &Property) -> &str {
        let s = self.str_slice(p.bc_off, p.bc_len);
        if s.is_empty() {
            "No"
        } else {
            s
        }
    }

    #[inline(always)]
    pub fn destino_char(&self, p: &Property) -> char {
        char::from_u32(p.destino as u32).unwrap_or('?')
    }

    #[inline]
    pub fn rol_completo(&self, p: &Property) -> String {
        let code = self
            .comunas
            .get(p.comuna_idx as usize)
            .map(|c| c.code)
            .unwrap_or(0);
        format!("{code}-{}-{}", p.manzana, p.predio)
    }

    /// Búsqueda binaria O(log N) sobre índice plano contiguo (cero HashMap).
    #[inline]
    pub fn lookup_mp(&self, manzana: u32, predio: u32) -> &[(u64, u32)] {
        let key = pack_mp(manzana, predio);
        let start = self.rol_sorted.partition_point(|&(k, _)| k < key);
        let mut end = start;
        while end < self.rol_sorted.len() && self.rol_sorted[end].0 == key {
            end += 1;
        }
        &self.rol_sorted[start..end]
    }

    /// Devuelve TODOS los índices de polígonos que comparten un mismo ROL SII completo
    /// (en SII un mismo ROL puede tener 2 o más polígonos separados, ej. hijuelas o predios divididos por camino).
    pub fn indices_by_rol_completo(&self, rol_completo: &str) -> Vec<u32> {
        let mut it = rol_completo.split('-');
        let (Some(cs), Some(ms), Some(ps)) = (it.next(), it.next(), it.next()) else {
            return Vec::new();
        };
        let (Ok(c), Ok(m), Ok(p)) = (cs.parse::<u32>(), ms.parse::<u32>(), ps.parse::<u32>()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &(_, idx) in self.lookup_mp(m, p) {
            let ci = self.props[idx as usize].comuna_idx as usize;
            if self.comunas.get(ci).map_or(false, |info| info.code == c) {
                out.push(idx);
            }
        }
        out
    }

    pub fn idx_by_rol_completo(&self, rol_completo: &str) -> Option<u32> {
        self.indices_by_rol_completo(rol_completo).into_iter().next()
    }

    #[inline(always)]
    pub fn ring_verts(&self, ring: &Ring) -> &[[f32; 2]] {
        let s = ring.vert_start as usize;
        let e = s + ring.vert_count as usize;
        &self.verts[s..e]
    }

    #[inline]
    pub fn contains_point(&self, p: &Property, px: f32, py: f32) -> bool {
        let ps = p.poly_start as usize;
        let pe = ps + p.poly_count as usize;
        for part in &self.polys[ps..pe] {
            let rs = part.ring_start as usize;
            let re = rs + part.ring_count as usize;
            if rs >= re {
                continue;
            }
            let outer = self.ring_verts(&self.rings[rs]);
            if !point_in_ring(outer, px, py) {
                continue;
            }
            let mut in_hole = false;
            for ring in &self.rings[rs + 1..re] {
                if point_in_ring(self.ring_verts(ring), px, py) {
                    in_hole = true;
                    break;
                }
            }
            if !in_hole {
                return true;
            }
        }
        false
    }

    /// Búsqueda instantánea por ROL (`manzana-predio`, `comuna-manzana-predio`) o texto de dirección (cero allocs por fila).
    pub fn search(&self, query: &str, limit: usize) -> Vec<u32> {
        let q = query.trim();
        if q.is_empty() {
            return Vec::new();
        }

        // Intento 1: formato exacto numérico "manzana-predio" o "comuna-manzana-predio" (O(log N)!)
        let mut parts = q.split(|c: char| c == '-' || c == ' ').filter(|s| !s.is_empty());
        let p0 = parts.next();
        let p1 = parts.next();
        let p2 = parts.next();
        let p3 = parts.next();
        if p3.is_none() {
            if let (Some(a), Some(b), None) = (p0, p1, p2) {
                if let (Ok(m), Ok(p)) = (a.parse::<u32>(), b.parse::<u32>()) {
                    let hits = self.lookup_mp(m, p);
                    if !hits.is_empty() {
                        return hits.iter().map(|&(_, id)| id).take(limit).collect();
                    }
                }
            } else if let (Some(a), Some(b), Some(c)) = (p0, p1, p2) {
                if let (Ok(com), Ok(m), Ok(p)) = (a.parse::<u32>(), b.parse::<u32>(), c.parse::<u32>()) {
                    let filtered: Vec<u32> = self
                        .lookup_mp(m, p)
                        .iter()
                        .map(|&(_, id)| id)
                        .filter(|&idx| {
                            let ci = self.props[idx as usize].comuna_idx as usize;
                            self.comunas.get(ci).map_or(false, |info| info.code == com)
                        })
                        .take(limit)
                        .collect();
                    if !filtered.is_empty() {
                        return filtered;
                    }
                }
            }
        }

        // Intento 2: prefijo numérico de manzana (O(log N) sobre rol_sorted!)
        if q.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(m) = q.parse::<u32>() {
                let start_key = pack_mp(m, 0);
                let end_key = pack_mp(m, u32::MAX);
                let start = self.rol_sorted.partition_point(|&(k, _)| k < start_key);
                let mut res = Vec::new();
                for &(k, idx) in &self.rol_sorted[start..] {
                    if k > end_key || res.len() >= limit {
                        break;
                    }
                    res.push(idx);
                }
                if !res.is_empty() {
                    return res;
                }
            }
        }

        // Intento 3: subcadena en dirección (cero asignaciones por fila)
        let q_up = q.to_ascii_uppercase();
        let q_bytes = q_up.as_bytes();
        let mut results = Vec::with_capacity(limit);
        for (idx, p) in self.props.iter().enumerate() {
            let dir = self.str_slice(p.dir_off, p.dir_len);
            if !dir.is_empty() && contains_ascii_ci(dir, q_bytes) {
                results.push(idx as u32);
                if results.len() >= limit {
                    break;
                }
            }
        }
        results
    }

    pub fn approx_memory_mb(&self) -> f64 {
        let bytes = self.props.len() * std::mem::size_of::<Property>()
            + self.bboxes.len() * std::mem::size_of::<[f32; 4]>()
            + self.polys.len() * std::mem::size_of::<PolyPart>()
            + self.rings.len() * std::mem::size_of::<Ring>()
            + self.verts.len() * std::mem::size_of::<[f32; 2]>()
            + self.strings.len()
            + self.rol_sorted.len() * std::mem::size_of::<(u64, u32)>()
            + self.bvh.memory_bytes();
        bytes as f64 / (1024.0 * 1024.0)
    }
}

#[inline]
pub fn point_in_ring(ring: &[[f32; 2]], px: f32, py: f32) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let xi = ring[i][0];
        let yi = ring[i][1];
        let xj = ring[j][0];
        let yj = ring[j][1];
        if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

pub fn destino_nombre(codigo: char) -> &'static str {
    destino_nombre_serie(codigo, b'N')
}

/// Nombre oficial del destino SII respetando la diferencia entre Serie Agrícola y No Agrícola:
/// en Serie Agrícola, `'P'` corresponde a **Casa Patronal** (no Administración Pública).
pub fn destino_nombre_serie(codigo: char, serie: u8) -> &'static str {
    match codigo.to_ascii_uppercase() {
        'A' => "Agrícola",
        'B' => "Agroindustrial",
        'C' => "Comercio",
        'D' => "Deporte y Recreación",
        'E' => "Educación y Cultura",
        'F' => "Forestal",
        'G' => "Hotel, Motel",
        'H' => "Habitacional",
        'I' => "Industria",
        'K' => "Bien Común",
        'L' => "Bodega y Almacenaje",
        'M' => "Minería",
        'O' => "Oficina",
        'P' => {
            if serie.to_ascii_uppercase() == b'A' {
                "Casa Patronal"
            } else {
                "Administración Pública y Defensa"
            }
        }
        'Q' => "Culto",
        'S' => "Salud",
        'T' => "Transporte y Telecomunicaciones",
        'V' => "Otros no considerados",
        'W' => "Sitio Eriazo",
        'Y' => "Gallineros, chancheras y otros",
        'Z' => "Estacionamiento",
        _ => "Sin dato",
    }
}

pub fn formatear_clp(valor: u64) -> String {
    if valor == 0 {
        return "Sin dato".into();
    }
    let s = valor.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3 + 1);
    out.push('$');
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('.');
        }
        out.push(ch);
    }
    out
}

pub fn formatear_area(area_m2: f32) -> String {
    if area_m2 >= 10_000.0 {
        let ha = area_m2 / 10_000.0;
        format!("{:.2} ha ({:.0} m²)", ha, area_m2)
    } else {
        format!("{:.0} m²", area_m2)
    }
}
