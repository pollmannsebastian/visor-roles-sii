//! Procesador nativo paralelo en Rust de **Detalle Catastral y Rol de Cobro SII (2018–2026)**.
//!
//! Lee directamente archivos `.zip`, `.gz` o `.txt` dentro de `catastros_dir/`, filtra
//! por las comunas y roles presentes en `roles.bin` usando pre-filtro rápido en bytes,
//! deduplica construcciones, suelos y textos y escribe `catastro.bin` (`CATASTV1`).
//! Cero dependencia de Python.

use crate::etl_sii::EtlProgress;
use flate2::read::GzDecoder;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use zip::ZipArchive;

const SNAP_FLAG_ASEO: u8 = 1 << 0;
const SNAP_FLAG_DETALLE: u8 = 1 << 1;
const SNAP_FLAG_ROL_COBRO: u8 = 1 << 2;
const SNAP_FLAG_EXENCION_INDEF: u8 = 1 << 3;

const PERIOD_FLAG_A: u8 = 1 << 0;
const PERIOD_FLAG_N: u8 = 1 << 1;
const PERIOD_FLAG_RC: u8 = 1 << 2;

type RoleKey = (u32, u32, u32);
type PeriodKey = (u16, u8);

#[derive(Clone, Default)]
struct ConstLine {
    linea: u16,
    material: [u8; 2],
    calidad: u8,
    anio: u16,
    superficie: f32,
    destino: u8,
    condicion: [u8; 2],
    pisos: u8,
    es_m3: u8,
}

impl ConstLine {
    fn to_bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..4].copy_from_slice(&self.superficie.max(0.0).to_le_bytes());
        b[4..6].copy_from_slice(&self.linea.to_le_bytes());
        b[6..8].copy_from_slice(&self.anio.to_le_bytes());
        b[8..10].copy_from_slice(&self.material);
        b[10..12].copy_from_slice(&self.condicion);
        b[12] = self.calidad;
        b[13] = self.destino;
        b[14] = self.pisos;
        b[15] = self.es_m3;
        b
    }
}

#[derive(Clone, Default)]
struct SoilLine {
    codigo: [u8; 2],
    superficie_ha: f32,
}

impl SoilLine {
    fn to_bytes(&self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[0..4].copy_from_slice(&self.superficie_ha.max(0.0).to_le_bytes());
        b[4..6].copy_from_slice(&self.codigo);
        b
    }
}

#[derive(Clone, Default)]
struct SnapshotRec {
    serie: u8,
    ubicacion: u8,
    destino: u8,
    direccion: String,
    avaluo_total: u64,
    avaluo_exento: u64,
    contrib_semestral: u64,
    cuota_trimestral: u64,
    anio_termino_exencion: u16,
    terreno_m2: f64,
    bc1: String,
    bc2: String,
    padre: String,
    flags: u8,
    constructions: Vec<ConstLine>,
    soils: Vec<SoilLine>,
}

fn is_m3_mat(m: [u8; 2]) -> u8 {
    if matches!(&m, b"SA" | b"SB" | b"EA" | b"EB") {
        1
    } else {
        0
    }
}

fn code2(s: &str) -> [u8; 2] {
    let mut out = [b' '; 2];
    for (i, b) in s.trim().bytes().take(2).enumerate() {
        out[i] = b.to_ascii_uppercase();
    }
    out
}

fn parse_u64(s: &str) -> u64 {
    let t = s.trim();
    if t.is_empty() {
        return 0;
    }
    let mut acc = 0u64;
    for b in t.bytes() {
        if b.is_ascii_digit() {
            acc = acc.saturating_mul(10).saturating_add((b - b'0') as u64);
        }
    }
    acc
}

fn parse_surface(s: &str) -> f32 {
    let t = s.trim();
    if t.is_empty() {
        return 0.0;
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        return t.parse::<f32>().unwrap_or(0.0);
    }
    let norm = if t.contains(',') && t.contains('.') {
        t.replace('.', "").replace(',', ".")
    } else {
        t.replace(',', ".")
    };
    norm.parse::<f32>().unwrap_or(0.0).max(0.0)
}

fn parse_soil_ha(s: &str) -> f32 {
    let t = s.trim();
    if t.is_empty() {
        return 0.0;
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        return t.parse::<u64>().unwrap_or(0) as f32 / 100.0;
    }
    t.replace(',', ".").parse::<f32>().unwrap_or(0.0).max(0.0)
}

fn fmt_rol(c: &str, m: &str, p: &str) -> String {
    let ci = parse_u64(c);
    let mi = parse_u64(m);
    let pi = parse_u64(p);
    if ci == 0 && mi == 0 && pi == 0 {
        String::new()
    } else {
        format!("{ci}-{mi}-{pi}")
    }
}

fn decode_latin1_or_utf8(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_owned(),
        Err(_) => raw.iter().map(|&b| b as char).collect(),
    }
}

fn detect_period(hint: &str) -> Option<PeriodKey> {
    let bytes = hint.as_bytes();
    // Buscar patrón 20XX_1 / 20XX_2 / 20XX1 / 20XX2
    for i in 0..bytes.len().saturating_sub(4) {
        if bytes[i] == b'2'
            && bytes[i + 1] == b'0'
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
        {
            let year = ((bytes[i] - b'0') as u16) * 1000
                + ((bytes[i + 1] - b'0') as u16) * 100
                + ((bytes[i + 2] - b'0') as u16) * 10
                + ((bytes[i + 3] - b'0') as u16);
            if !(2010..=2035).contains(&year) {
                continue;
            }
            for &sep in bytes[i + 4..].iter().take(4) {
                if sep == b'1' || sep == b'2' {
                    return Some((year, sep - b'0'));
                }
            }
        }
    }
    None
}

fn classify_name(name: &str) -> Option<&'static str> {
    let up = Path::new(name)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_uppercase();
    if up.contains("BRORGA2441AL") || up.contains("BRTMPCATASAL") || up.contains("CATASAL") {
        Some("AL")
    } else if up.contains("BRORGA2441NL") || up.contains("BRTMPCATASNL") || up.contains("CATASNL") {
        Some("NL")
    } else if up.contains("BRORGA2441A") || up.contains("BRTMPCATASA") || up.contains("CATASA") {
        Some("A")
    } else if up.contains("BRORGA2441N") || up.contains("BRTMPCATASN") || up.contains("CATASN") {
        Some("N")
    } else if up.contains("BRTMPNACROL") || up.contains("NACROL") || up.contains("ROL_COBRO") {
        Some("RC")
    } else {
        None
    }
}

fn scan_reader(
    reader: impl Read,
    ftype: &'static str,
    period_hint: Option<PeriodKey>,
    allowed_comunas: &HashSet<u32>,
    allowed_roles: &HashSet<RoleKey>,
    periods_flags: &mut HashMap<PeriodKey, u8>,
    data: &mut HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>>,
) -> usize {
    let mut br = BufReader::with_capacity(1 << 20, reader);
    let mut line_buf = Vec::with_capacity(512);
    let mut kept = 0usize;

    loop {
        line_buf.clear();
        let n = match br.read_until(b'\n', &mut line_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if n < 5 {
            continue;
        }
        // Filtro ultrarrápido de 5 dígitos de comuna en bytes antes de decodificar texto
        let mut com = 0u32;
        let mut ok_digits = true;
        for &b in &line_buf[..5] {
            if b.is_ascii_digit() {
                com = com * 10 + (b - b'0') as u32;
            } else {
                ok_digits = false;
                break;
            }
        }
        if ok_digits && !allowed_comunas.is_empty() && !allowed_comunas.contains(&com) {
            continue;
        }

        let trimmed = line_buf
            .iter()
            .copied()
            .take_while(|&b| b != b'\r' && b != b'\n')
            .collect::<Vec<u8>>();
        let line = decode_latin1_or_utf8(&trimmed);

        if ftype == "RC" {
            if line.len() < 116 {
                continue;
            }
            let com = parse_u64(&line[0..5]) as u32;
            if !allowed_comunas.contains(&com) {
                continue;
            }
            let year = parse_u64(&line[5..9]) as u16;
            let sem = parse_u64(&line[9..10]) as u8;
            if !(2010..=2035).contains(&year) || !(sem == 1 || sem == 2) {
                continue;
            }
            let man = parse_u64(&line[57..62]) as u32;
            let pred = parse_u64(&line[62..67]) as u32;
            let rkey = (com, man, pred);
            if !allowed_roles.is_empty() && !allowed_roles.contains(&rkey) {
                continue;
            }
            let pkey = (year, sem);
            *periods_flags.entry(pkey).or_insert(0) |= PERIOD_FLAG_RC;
            let rec = data.entry(pkey).or_default().entry(rkey).or_default();
            let aseo = line.as_bytes()[10].eq_ignore_ascii_case(&b'A');
            let serie = line[67..68].trim().bytes().next().unwrap_or(0).to_ascii_uppercase();
            let cuota_trim = parse_u64(&line[68..81]);
            let av_total = parse_u64(&line[81..96]);
            let av_exento = parse_u64(&line[96..111]);
            let anio_ex = parse_u64(&line[111..115]) as u16;
            let ubic = line[115..116].trim().bytes().next().unwrap_or(0).to_ascii_uppercase();
            let dest = if line.len() >= 117 {
                line[116..117].trim().bytes().next().unwrap_or(0).to_ascii_uppercase()
            } else {
                0
            };
            if rec.serie == 0 { rec.serie = serie; }
            if rec.direccion.is_empty() { rec.direccion = line[17..57].trim().to_owned(); }
            if rec.ubicacion == 0 { rec.ubicacion = ubic; }
            if rec.destino == 0 { rec.destino = dest; }
            if rec.avaluo_total == 0 && av_total > 0 { rec.avaluo_total = av_total; }
            if rec.avaluo_exento == 0 && av_exento > 0 { rec.avaluo_exento = av_exento; }
            if cuota_trim > 0 {
                rec.cuota_trimestral = cuota_trim;
                if rec.contrib_semestral == 0 {
                    rec.contrib_semestral = cuota_trim * 2;
                }
            }
            if anio_ex > 0 {
                rec.anio_termino_exencion = anio_ex;
                if anio_ex == 2055 {
                    rec.flags |= SNAP_FLAG_EXENCION_INDEF;
                }
            }
            if aseo { rec.flags |= SNAP_FLAG_ASEO; }
            rec.flags |= SNAP_FLAG_ROL_COBRO;
            kept += 1;
            continue;
        }

        let Some(pkey) = period_hint else { continue };
        let c: Vec<&str> = if line.contains('|') {
            line.split('|').collect()
        } else {
            line.split('\t').collect()
        };
        if c.len() < 8 {
            continue;
        }
        let com = parse_u64(c[0]) as u32;
        if !allowed_comunas.contains(&com) {
            continue;
        }
        let man = parse_u64(c[1]) as u32;
        let pred = parse_u64(c[2]) as u32;
        let rkey = (com, man, pred);
        if !allowed_roles.is_empty() && !allowed_roles.contains(&rkey) {
            continue;
        }

        match ftype {
            "A" => {
                *periods_flags.entry(pkey).or_insert(0) |= PERIOD_FLAG_A;
                let rec = data.entry(pkey).or_default().entry(rkey).or_default();
                rec.serie = b'A';
                rec.direccion = c[3].trim().to_owned();
                rec.avaluo_total = parse_u64(c[4]);
                rec.contrib_semestral = parse_u64(c[5]);
                if rec.cuota_trimestral == 0 && rec.contrib_semestral > 0 {
                    rec.cuota_trimestral = rec.contrib_semestral / 2;
                }
                rec.destino = c[6].trim().bytes().next().unwrap_or(0).to_ascii_uppercase();
                rec.avaluo_exento = parse_u64(c[7]);
                rec.ubicacion = c.get(8).and_then(|s| s.trim().bytes().next()).unwrap_or(b'R').to_ascii_uppercase();
                rec.flags |= SNAP_FLAG_DETALLE;
                kept += 1;
            }
            "AL" if c.len() >= 10 => {
                let soil_ha = parse_soil_ha(c[4]);
                let soil_cod = code2(c[3]);
                let c_sup = parse_surface(c[8]);
                let c_mat = code2(c[6]);
                let has_s = soil_ha > 0.0 && soil_cod != *b"  ";
                let has_c = c_sup > 0.0;
                if !has_s && !has_c {
                    continue;
                }
                *periods_flags.entry(pkey).or_insert(0) |= PERIOD_FLAG_A;
                let rec = data.entry(pkey).or_default().entry(rkey).or_default();
                if rec.serie == 0 { rec.serie = b'A'; }
                if rec.ubicacion == 0 { rec.ubicacion = b'R'; }
                rec.flags |= SNAP_FLAG_DETALLE;
                if has_s {
                    rec.soils.push(SoilLine { codigo: soil_cod, superficie_ha: soil_ha });
                    rec.terreno_m2 = rec.soils.iter().map(|s| s.superficie_ha as f64).sum::<f64>() * 10_000.0;
                    kept += 1;
                }
                if has_c {
                    rec.constructions.push(ConstLine {
                        linea: parse_u64(c[5]) as u16,
                        material: c_mat,
                        calidad: parse_u64(c[7]) as u8,
                        anio: 0,
                        superficie: c_sup,
                        destino: c[9].trim().bytes().next().unwrap_or(0).to_ascii_uppercase(),
                        condicion: c.get(10).map(|s| code2(s)).unwrap_or(*b"  "),
                        pisos: c.get(11).map(|s| parse_u64(s) as u8).unwrap_or(0),
                        es_m3: is_m3_mat(c_mat),
                    });
                    kept += 1;
                }
            }
            "N" if c.len() >= 15 => {
                *periods_flags.entry(pkey).or_insert(0) |= PERIOD_FLAG_N;
                let rec = data.entry(pkey).or_default().entry(rkey).or_default();
                rec.serie = b'N';
                rec.direccion = c[3].trim().to_owned();
                rec.avaluo_total = parse_u64(c[4]);
                rec.contrib_semestral = parse_u64(c[5]);
                if rec.cuota_trimestral == 0 && rec.contrib_semestral > 0 {
                    rec.cuota_trimestral = rec.contrib_semestral / 2;
                }
                rec.destino = c[6].trim().bytes().next().unwrap_or(0).to_ascii_uppercase();
                rec.avaluo_exento = parse_u64(c[7]);
                rec.bc1 = fmt_rol(c[8], c[9], c[10]);
                rec.bc2 = fmt_rol(c[11], c[12], c[13]);
                rec.terreno_m2 = parse_surface(c[14]) as f64;
                rec.ubicacion = c.get(15).and_then(|s| s.trim().bytes().next()).unwrap_or(b'U').to_ascii_uppercase();
                if c.len() >= 19 {
                    rec.padre = fmt_rol(c[16], c[17], c[18]);
                }
                rec.flags |= SNAP_FLAG_DETALLE;
                kept += 1;
            }
            "NL" if c.len() >= 9 => {
                let c_sup = parse_surface(c[7]);
                if c_sup <= 0.0 {
                    continue;
                }
                let c_mat = code2(c[4]);
                *periods_flags.entry(pkey).or_insert(0) |= PERIOD_FLAG_N;
                let rec = data.entry(pkey).or_default().entry(rkey).or_default();
                if rec.serie == 0 { rec.serie = b'N'; }
                if rec.ubicacion == 0 { rec.ubicacion = b'U'; }
                rec.flags |= SNAP_FLAG_DETALLE;
                rec.constructions.push(ConstLine {
                    linea: parse_u64(c[3]) as u16,
                    material: c_mat,
                    calidad: parse_u64(c[5]) as u8,
                    anio: parse_u64(c[6]) as u16,
                    superficie: c_sup,
                    destino: c[8].trim().bytes().next().unwrap_or(0).to_ascii_uppercase(),
                    condicion: c.get(9).map(|s| code2(s)).unwrap_or(*b"  "),
                    pisos: c.get(10).map(|s| parse_u64(s) as u8).unwrap_or(0),
                    es_m3: is_m3_mat(c_mat),
                });
                kept += 1;
            }
            _ => {}
        }
    }
    kept
}

#[derive(Default)]
struct Arena {
    buf: Vec<u8>,
    map: HashMap<String, (u32, u32)>,
}

impl Arena {
    fn add(&mut self, s: &str) -> (u32, u32) {
        if s.is_empty() {
            return (0, 0);
        }
        if let Some(&hit) = self.map.get(s) {
            return hit;
        }
        let off = self.buf.len() as u32;
        let len = s.len() as u32;
        self.buf.extend_from_slice(s.as_bytes());
        self.map.insert(s.to_owned(), (off, len));
        (off, len)
    }
}

pub fn count_raw_catastro_files(catastros_dir: &Path) -> usize {
    let mut files = Vec::new();
    collect_files(catastros_dir, &mut files);
    files.len()
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files(&p, out);
        } else if p.is_file() {
            let name = p.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
            if name.starts_with('.') {
                continue;
            }
            if name.ends_with(".zip") || name.ends_with(".gz") || name.ends_with(".txt") || name.ends_with(".dat") || name.ends_with(".csv") {
                out.push(p);
            }
        }
    }
}

/// Procesa todos los archivos catastrales en `catastros_dir` y escribe `catastro.bin` (`CATASTV1`).
pub fn build_catastro_bin_from_raw(
    catastros_dir: &Path,
    roles_bin: &Path,
    output_bin: &Path,
    tx: &Sender<EtlProgress>,
) -> Result<bool, String> {
    let mut files = Vec::new();
    collect_files(catastros_dir, &mut files);
    files.sort();
    if files.is_empty() {
        return Ok(false);
    }

    let ds = crate::data::Dataset::load(roles_bin)?;
    let mut allowed_comunas = HashSet::new();
    let mut allowed_roles = HashSet::new();
    for p in &ds.props {
        let cc = ds.comunas[p.comuna_idx as usize].code;
        allowed_comunas.insert(cc);
        allowed_roles.insert((cc, p.manzana, p.predio));
    }

    let mut periods_flags: HashMap<PeriodKey, u8> = HashMap::new();
    let mut data: HashMap<PeriodKey, HashMap<RoleKey, SnapshotRec>> = HashMap::new();

    let total = files.len().max(1);
    for (fi, path) in files.iter().enumerate() {
        let fname = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let _ = tx.send(EtlProgress::Stage {
            label: format!("Procesando Catastro SII ({}/{total}): {fname}", fi + 1),
            frac: fi as f32 / total as f32,
        });
        let low = fname.to_ascii_lowercase();
        let mut kept_file = 0usize;
        if low.ends_with(".zip") {
            let Ok(f) = File::open(path) else { continue };
            let Ok(mut z) = ZipArchive::new(f) else { continue };
            for i in 0..z.len() {
                let Ok(zf) = z.by_index(i) else { continue };
                let inner = zf.name().to_owned();
                if let Some(ft) = classify_name(&inner) {
                    let per = detect_period(&format!("{fname}/{inner}"));
                    if inner.to_ascii_lowercase().ends_with(".gz") {
                        kept_file += scan_reader(GzDecoder::new(zf), ft, per, &allowed_comunas, &allowed_roles, &mut periods_flags, &mut data);
                    } else {
                        kept_file += scan_reader(zf, ft, per, &allowed_comunas, &allowed_roles, &mut periods_flags, &mut data);
                    }
                }
            }
        } else if low.ends_with(".gz") {
            if let Some(ft) = classify_name(&fname) {
                if let Ok(f) = File::open(path) {
                    let per = detect_period(&fname);
                    kept_file += scan_reader(GzDecoder::new(f), ft, per, &allowed_comunas, &allowed_roles, &mut periods_flags, &mut data);
                }
            }
        } else if let Some(ft) = classify_name(&fname) {
            if let Ok(f) = File::open(path) {
                let per = detect_period(&fname);
                kept_file += scan_reader(f, ft, per, &allowed_comunas, &allowed_roles, &mut periods_flags, &mut data);
            }
        }
        let _ = tx.send(EtlProgress::Log(format!("  Catastro {fname}: {kept_file} registros cruzados.")));
    }

    if data.is_empty() {
        return Err("No hubo coincidencias catastrales para las comunas seleccionadas.".into());
    }

    let mut sorted_periods: Vec<PeriodKey> = periods_flags.keys().copied().collect();
    sorted_periods.sort();
    let p_to_idx: HashMap<PeriodKey, u16> = sorted_periods
        .iter()
        .enumerate()
        .map(|(i, &p)| (p, i as u16))
        .collect();

    let mut by_role: HashMap<RoleKey, Vec<(u16, SnapshotRec)>> = HashMap::new();
    for (pk, bucket) in data {
        let pi = p_to_idx[&pk];
        for (rk, rec) in bucket {
            by_role.entry(rk).or_default().push((pi, rec));
        }
    }
    let mut sorted_roles: Vec<RoleKey> = by_role.keys().copied().collect();
    sorted_roles.sort();

    let mut arena = Arena::default();
    let mut const_bytes_all = Vec::<u8>::new();
    let mut const_pool: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut num_consts = 0u32;

    let mut soil_bytes_all = Vec::<u8>::new();
    let mut soil_pool: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut num_soils = 0u32;

    let mut roles_idx_buf = Vec::<u8>::with_capacity(sorted_roles.len() * 20);
    let mut snaps_buf = Vec::<u8>::new();
    let mut num_snaps = 0u32;

    for rk in &sorted_roles {
        let entries = by_role.get_mut(rk).unwrap();
        entries.sort_by_key(|&(pi, _)| pi);
        let snap_start = num_snaps;

        for (pi, rec) in entries.iter_mut() {
            let mut c_m2 = 0.0_f64;
            let mut c_m3 = 0.0_f64;
            let const_count = rec.constructions.len();
            let const_start = if const_count > 0 {
                rec.constructions.sort_by_key(|x| (x.linea, x.destino, x.material));
                let mut cb = Vec::with_capacity(const_count * 16);
                for cl in &rec.constructions {
                    cb.extend_from_slice(&cl.to_bytes());
                    if cl.es_m3 != 0 {
                        c_m3 += cl.superficie as f64;
                    } else {
                        c_m2 += cl.superficie as f64;
                    }
                }
                if let Some(&hit) = const_pool.get(&cb) {
                    hit
                } else {
                    let start = num_consts;
                    const_bytes_all.extend_from_slice(&cb);
                    const_pool.insert(cb, start);
                    num_consts += const_count as u32;
                    start
                }
            } else {
                0
            };

            let soil_count = rec.soils.len();
            let soil_start = if soil_count > 0 {
                rec.soils.sort_by_key(|x| x.codigo);
                let mut sb = Vec::with_capacity(soil_count * 8);
                for sl in &rec.soils {
                    sb.extend_from_slice(&sl.to_bytes());
                }
                if let Some(&hit) = soil_pool.get(&sb) {
                    hit
                } else {
                    let start = num_soils;
                    soil_bytes_all.extend_from_slice(&sb);
                    soil_pool.insert(sb, start);
                    num_soils += soil_count as u32;
                    start
                }
            } else {
                0
            };

            let (dir_off, dir_len) = arena.add(&rec.direccion);
            let (bc1_off, bc1_len) = arena.add(&rec.bc1);
            let (bc2_off, bc2_len) = arena.add(&rec.bc2);
            let (pad_off, pad_len) = arena.add(&rec.padre);

            let mut s = [0u8; 96];
            s[0..8].copy_from_slice(&rec.avaluo_total.to_le_bytes());
            s[8..16].copy_from_slice(&rec.avaluo_exento.to_le_bytes());
            s[16..24].copy_from_slice(&rec.contrib_semestral.to_le_bytes());
            s[24..32].copy_from_slice(&rec.cuota_trimestral.to_le_bytes());
            s[32..40].copy_from_slice(&rec.terreno_m2.max(0.0).to_le_bytes());
            s[40..44].copy_from_slice(&(c_m2 as f32).to_le_bytes());
            s[44..48].copy_from_slice(&(c_m3 as f32).to_le_bytes());
            s[48..52].copy_from_slice(&const_start.to_le_bytes());
            s[52..56].copy_from_slice(&soil_start.to_le_bytes());
            s[56..60].copy_from_slice(&dir_off.to_le_bytes());
            s[60..64].copy_from_slice(&bc1_off.to_le_bytes());
            s[64..68].copy_from_slice(&bc2_off.to_le_bytes());
            s[68..72].copy_from_slice(&pad_off.to_le_bytes());
            s[72..74].copy_from_slice(&(const_count.min(65535) as u16).to_le_bytes());
            s[74..76].copy_from_slice(&(soil_count.min(65535) as u16).to_le_bytes());
            s[76..78].copy_from_slice(&pi.to_le_bytes());
            s[78..80].copy_from_slice(&rec.anio_termino_exencion.to_le_bytes());
            s[80..82].copy_from_slice(&(dir_len.min(65535) as u16).to_le_bytes());
            s[82] = bc1_len.min(255) as u8;
            s[83] = bc2_len.min(255) as u8;
            s[84] = pad_len.min(255) as u8;
            s[85] = rec.serie;
            s[86] = rec.ubicacion;
            s[87] = rec.destino;
            s[88] = rec.flags;
            snaps_buf.extend_from_slice(&s);
            num_snaps += 1;
        }

        roles_idx_buf.extend_from_slice(&rk.0.to_le_bytes());
        roles_idx_buf.extend_from_slice(&rk.1.to_le_bytes());
        roles_idx_buf.extend_from_slice(&rk.2.to_le_bytes());
        roles_idx_buf.extend_from_slice(&snap_start.to_le_bytes());
        roles_idx_buf.extend_from_slice(&(entries.len().min(65535) as u16).to_le_bytes());
        roles_idx_buf.extend_from_slice(&0u16.to_le_bytes());
    }

    let mut periods_buf = Vec::with_capacity(sorted_periods.len() * 4);
    for pk in &sorted_periods {
        periods_buf.extend_from_slice(&pk.0.to_le_bytes());
        periods_buf.push(pk.1);
        periods_buf.push(*periods_flags.get(pk).unwrap_or(&0));
    }

    let periods_off = 96u64;
    let roles_off = periods_off + periods_buf.len() as u64;
    let snaps_off = roles_off + roles_idx_buf.len() as u64;
    let consts_off = snaps_off + snaps_buf.len() as u64;
    let soils_off = consts_off + const_bytes_all.len() as u64;
    let strings_off = soils_off + soil_bytes_all.len() as u64;

    if let Some(parent) = output_bin.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = output_bin.with_extension("bin.tmp");
    {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp).map_err(|e| format!("{e}"))?);
        w.write_all(b"CATASTV1").map_err(|e| format!("{e}"))?;
        w.write_all(&1u32.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(sorted_periods.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(sorted_roles.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_snaps.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_consts.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&num_soils.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&(arena.buf.len() as u32).to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&periods_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&roles_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&snaps_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&consts_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&soils_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&strings_off.to_le_bytes()).map_err(|e| format!("{e}"))?;
        w.write_all(&[0u8; 12]).map_err(|e| format!("{e}"))?;
        w.write_all(&periods_buf).map_err(|e| format!("{e}"))?;
        w.write_all(&roles_idx_buf).map_err(|e| format!("{e}"))?;
        w.write_all(&snaps_buf).map_err(|e| format!("{e}"))?;
        w.write_all(&const_bytes_all).map_err(|e| format!("{e}"))?;
        w.write_all(&soil_bytes_all).map_err(|e| format!("{e}"))?;
        w.write_all(&arena.buf).map_err(|e| format!("{e}"))?;
        w.flush().map_err(|e| format!("{e}"))?;
    }
    if output_bin.exists() {
        let _ = fs::remove_file(output_bin);
    }
    fs::rename(&tmp, output_bin).map_err(|e| format!("{e}"))?;
    let _ = tx.send(EtlProgress::Log(format!(
        "catastro.bin listo: {} periodos, {} roles cruzados ({:.2} MB).",
        sorted_periods.len(),
        sorted_roles.len(),
        fs::metadata(output_bin).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0)
    )));
    Ok(true)
}

