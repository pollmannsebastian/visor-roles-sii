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

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ActiveComunaEntry {
    pub key: String,
    pub code: u32,
    pub name: String,
    pub num_props: u32,
}

pub fn load_active_comunas(path: &Path) -> Option<Vec<ActiveComunaEntry>> {
    let raw = fs::read_to_string(path).ok()?;
    let list: Vec<ActiveComunaEntry> = serde_json::from_str(&raw).ok()?;
    if list.is_empty() {
        return None;
    }
    Some(list)
}

pub fn save_active_comunas(path: &Path, entries: &[ActiveComunaEntry]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let json = serde_json::to_string_pretty(entries).map_err(|e| format!("{e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|e| format!("{e}"))?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path).map_err(|e| format!("{e}"))?;
    Ok(())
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

    /// Carga paralela desde shards inmutables por comuna (`comunas/<KEY>/roles.rc2`),
    /// con caché binario de `ScaleHilbertBvh` + `rol_sorted` (0 recomputación en arranques posteriores).
    pub fn load_comuna_shards(
        comunas_dir: &Path,
        active: &[ActiveComunaEntry],
        bvh_cache_path: &Path,
    ) -> Result<Self, String> {
        if active.is_empty() {
            return Ok(Self::empty());
        }
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        // 1. Calcular firma del conjunto de shards (por metadata, 0 lectura de vértices)
        let mut h = DefaultHasher::new();
        for ent in active {
            let rp = comunas_dir.join(&ent.key).join("roles.rc2");
            let meta = fs::metadata(&rp).ok();
            let sz = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let mt = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            ent.key.hash(&mut h);
            sz.hash(&mut h);
            mt.hash(&mut h);
        }
        let dataset_sig = h.finish();

        // 2. Cargar todos los roles.rc2 en paralelo
        let n_com = active.len();
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(8)
            .min(n_com)
            .max(1);
        let loaded_slots: std::sync::Mutex<Vec<Option<crate::etl_sii::ComunaParsed>>> =
            std::sync::Mutex::new(vec![None; n_com]);
        let next_i = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..workers {
                let next_i = &next_i;
                let loaded_slots = &loaded_slots;
                s.spawn(move || loop {
                    let i = next_i.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= n_com {
                        break;
                    }
                    let rp = comunas_dir.join(&active[i].key).join("roles.rc2");
                    if let Some(cp) = crate::etl_sii::load_rc2_unverified(&rp) {
                        if let Ok(mut g) = loaded_slots.lock() {
                            g[i] = Some(cp);
                        }
                    }
                });
            }
        });

        let mut parsed: Vec<(usize, crate::etl_sii::ComunaParsed)> = loaded_slots
            .into_inner()
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .filter_map(|(i, opt)| opt.map(|cp| (i, cp)))
            .collect();
        parsed.sort_by_key(|(i, _)| *i);
        if parsed.is_empty() {
            return Err("No se encontraron shards roles.rc2 válidos.".into());
        }

        // 3. Totales y origen global en 1 pasada sobre metadatos
        let mut total_props = 0usize;
        let mut total_polys = 0usize;
        let mut total_rings = 0usize;
        let mut total_verts = 0usize;
        let mut total_str_bytes = 0usize;
        let mut g_min_x = f64::INFINITY;
        let mut g_min_y = f64::INFINITY;
        let mut g_max_x = f64::NEG_INFINITY;
        let mut g_max_y = f64::NEG_INFINITY;
        for (_, cp) in &parsed {
            total_props += cp.props.len();
            total_polys += cp.polys.len();
            total_rings += cp.rings.len();
            total_verts += cp.verts_rel.len();
            total_str_bytes += cp.arena.len() + cp.comuna_name.len();
            for p in &cp.props {
                g_min_x = g_min_x.min(p.min_x);
                g_min_y = g_min_y.min(p.min_y);
                g_max_x = g_max_x.max(p.max_x);
                g_max_y = g_max_y.max(p.max_y);
            }
        }
        let origin_mx = 0.5 * (g_min_x + g_max_x);
        let origin_my = 0.5 * (g_min_y + g_max_y);
        let global_bounds = (
            (g_min_x - origin_mx) as f32,
            (g_min_y - origin_my) as f32,
            (g_max_x - origin_mx) as f32,
            (g_max_y - origin_my) as f32,
        );

        // 4. Ensamblado lineal sin HashMap de strings (1 sola asignación por tabla)
        let mut comunas = Vec::with_capacity(parsed.len());
        let mut props = Vec::with_capacity(total_props);
        let mut bboxes = Vec::with_capacity(total_props);
        let mut prop_comunas = Vec::with_capacity(total_props);
        let mut prop_destinos = Vec::with_capacity(total_props);
        let mut prop_areas = Vec::with_capacity(total_props);
        let mut prop_avaluos = Vec::with_capacity(total_props);
        let mut polys = Vec::with_capacity(total_polys);
        let mut rings = Vec::with_capacity(total_rings);
        let mut verts = Vec::with_capacity(total_verts);
        let mut strings = Vec::with_capacity(total_str_bytes);
        let mut dest_counts: HashMap<char, usize> = HashMap::with_capacity(32);

        for (c_idx_usize, (_, cp)) in parsed.into_iter().enumerate() {
            let c_idx = c_idx_usize as u16;
            let p_base = polys.len() as u32;
            let r_base = rings.len() as u32;
            let v_base = verts.len() as u32;
            let s_base = strings.len() as u32;
            let dx = (cp.origin_mx - origin_mx) as f32;
            let dy = (cp.origin_my - origin_my) as f32;

            strings.extend_from_slice(&cp.arena);
            let name_off = strings.len() as u32;
            strings.extend_from_slice(cp.comuna_name.as_bytes());
            comunas.push(ComunaInfo {
                name: if cp.comuna_name.is_empty() {
                    std::str::from_utf8(&strings[name_off as usize..]).unwrap_or("?").to_owned()
                } else {
                    cp.comuna_name
                },
                code: cp.comuna_code,
            });

            for [vx, vy] in cp.verts_rel {
                verts.push([vx + dx, vy + dy]);
            }
            for (vs, vc) in cp.rings {
                rings.push(Ring { vert_start: vs + v_base, vert_count: vc });
            }
            for (rs, rc) in cp.polys {
                polys.push(PolyPart { ring_start: rs + r_base, ring_count: rc });
            }
            for p in cp.props {
                if p.destino != 0 {
                    if let Some(ch) = char::from_u32(p.destino as u32) {
                        *dest_counts.entry(ch).or_insert(0) += 1;
                    }
                }
                let bb = [
                    (p.min_x - origin_mx) as f32,
                    (p.min_y - origin_my) as f32,
                    (p.max_x - origin_mx) as f32,
                    (p.max_y - origin_my) as f32,
                ];
                props.push(Property {
                    area_m2: p.area_m2,
                    comuna_idx: c_idx,
                    destino: p.destino,
                    manzana: p.manzana,
                    predio: p.predio,
                    poly_start: p.poly_start + p_base,
                    poly_count: p.poly_count,
                    dir_off: if p.d_len > 0 { p.d_off + s_base } else { 0 },
                    dir_len: p.d_len,
                    bc_off: if p.bc_len > 0 { p.bc_off + s_base } else { 0 },
                    bc_len: p.bc_len,
                    avaluo: p.avaluo,
                    semestre: p.semestre,
                    agno: p.agno,
                });
                bboxes.push(bb);
                prop_comunas.push(c_idx);
                prop_destinos.push(p.destino);
                prop_areas.push(p.area_m2);
                prop_avaluos.push(p.avaluo);
            }
        }

        // 5. Cargar BVH + rol_sorted desde caché binario (0 ms de build) o reconstruir y persistir
        let (bvh, rol_sorted) = if let Some(cached) =
            ScaleHilbertBvh::load_cache(bvh_cache_path, dataset_sig, props.len())
        {
            cached
        } else {
            let mut rs: Vec<(u64, u32)> = props
                .iter()
                .enumerate()
                .map(|(i, p)| (pack_mp(p.manzana, p.predio), i as u32))
                .collect();
            let bvh = std::thread::scope(|s| {
                let h = s.spawn(|| rs.sort_unstable_by_key(|&(k, _)| k));
                let b = ScaleHilbertBvh::build(
                    &bboxes,
                    &prop_comunas,
                    &prop_destinos,
                    &prop_areas,
                    &prop_avaluos,
                    global_bounds,
                );
                h.join().unwrap();
                b
            });
            let _ = bvh.save_cache(&rs, dataset_sig, bvh_cache_path);
            (bvh, rs)
        };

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
    /// Búsqueda directa por enteros `(comuna_code, manzana, predio)` sin formatear ni parsear strings.
    #[inline]
    pub fn indices_by_cmp(&self, c: u32, m: u32, p: u32) -> Vec<u32> {
        let mut out = Vec::new();
        for &(_, idx) in self.lookup_mp(m, p) {
            let ci = self.props[idx as usize].comuna_idx as usize;
            if self.comunas.get(ci).map_or(false, |info| info.code == c) {
                out.push(idx);
            }
        }
        out
    }

    pub fn indices_by_rol_completo(&self, rol_completo: &str) -> Vec<u32> {
        let mut it = rol_completo.split('-');
        let (Some(cs), Some(ms), Some(ps)) = (it.next(), it.next(), it.next()) else {
            return Vec::new();
        };
        let (Ok(c), Ok(m), Ok(p)) = (cs.parse::<u32>(), ms.parse::<u32>(), ps.parse::<u32>()) else {
            return Vec::new();
        };
        self.indices_by_cmp(c, m, p)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dataset_load_comuna_shards_merges_and_uses_bvh_cache() {
        let tmp = std::env::temp_dir().join("visor_ds_shards_test");
        let _ = fs::remove_dir_all(&tmp);
        let cdir = tmp.join("comunas");
        let mk_cp = |name: &str, code: u32, ox: f64, oy: f64, mz: u32, pr: u32, dir: &str| {
            let mut arena = Vec::new();
            let d_off = arena.len() as u32;
            arena.extend_from_slice(dir.as_bytes());
            let d_len = dir.len() as u32;
            crate::etl_sii::ComunaParsed {
                comuna_name: name.to_owned(),
                comuna_code: code,
                srs_id: 32719,
                origin_mx: ox,
                origin_my: oy,
                props: vec![crate::etl_sii::RawProp {
                    min_x: ox - 10.0, min_y: oy - 10.0, max_x: ox + 10.0, max_y: oy + 10.0,
                    area_m2: 400.0, comuna_idx: 0, destino: b'A' as u16,
                    manzana: mz, predio: pr, poly_start: 0, poly_count: 1,
                    d_off, d_len, bc_off: 0, bc_len: 0, avaluo: 12_000_000, semestre: 2, agno: 2026,
                }],
                polys: vec![(0, 1)],
                rings: vec![(0, 3)],
                verts_rel: vec![[-10.0, -10.0], [10.0, -10.0], [0.0, 10.0]],
                arena,
            }
        };
        let cp1 = mk_cp("Linares", 7301, 100.0, 200.0, 10, 1, "CAMINO A");
        let cp2 = mk_cp("Chillán", 16101, 500.0, 600.0, 20, 2, "RUTA B");
        crate::etl_sii::save_rc2(&cdir.join("VII_LINARES").join("roles.rc2"), 1, 2, &cp1).unwrap();
        crate::etl_sii::save_rc2(&cdir.join("XVI_CHILLAN").join("roles.rc2"), 3, 4, &cp2).unwrap();
        let active = vec![
            ActiveComunaEntry { key: "VII_LINARES".into(), code: 7301, name: "Linares".into(), num_props: 1 },
            ActiveComunaEntry { key: "XVI_CHILLAN".into(), code: 16101, name: "Chillán".into(), num_props: 1 },
        ];
        let bvh_cache = cdir.join(".bvh_cache.bin");
        let ds1 = Dataset::load_comuna_shards(&cdir, &active, &bvh_cache).unwrap();
        assert!(bvh_cache.exists());
        assert_eq!(ds1.props.len(), 2);
        assert_eq!(ds1.comunas.len(), 2);
        assert_eq!(ds1.direccion(&ds1.props[0]), "CAMINO A");
        assert_eq!(ds1.direccion(&ds1.props[1]), "RUTA B");
        assert_eq!(ds1.indices_by_rol_completo("16101-20-2"), vec![1]);
        let ds2 = Dataset::load_comuna_shards(&cdir, &active, &bvh_cache).unwrap();
        assert_eq!(ds2.props.len(), 2);
        assert_eq!(ds2.indices_by_rol_completo("7301-10-1"), vec![0]);
        let _ = fs::remove_dir_all(&tmp);
    }
}
