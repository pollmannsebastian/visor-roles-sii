use eframe::egui::{ColorImage, Context, TextureHandle, TextureId, TextureOptions};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_RAM_TILES: usize = 320;
const WORKER_THREADS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BaseMap {
    EsriSatellite,
    OpenStreetMap,
    EsriTopo,
}

impl BaseMap {
    pub fn label(self) -> &'static str {
        match self {
            BaseMap::EsriSatellite => "Satélite (Esri)",
            BaseMap::OpenStreetMap => "Calles (OSM)",
            BaseMap::EsriTopo => "Topográfico (Esri)",
        }
    }

    pub fn cache_subdir(self) -> &'static str {
        match self {
            BaseMap::EsriSatellite => "esri_sat",
            BaseMap::OpenStreetMap => "osm",
            BaseMap::EsriTopo => "esri_topo",
        }
    }

    pub fn max_zoom(self) -> u8 {
        match self {
            BaseMap::EsriSatellite => 18,
            BaseMap::OpenStreetMap => 18,
            BaseMap::EsriTopo => 17,
        }
    }

    pub fn url(self, z: u8, x: u32, y: u32) -> String {
        match self {
            BaseMap::EsriSatellite => format!(
                "https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/{z}/{y}/{x}"
            ),
            BaseMap::OpenStreetMap => format!("https://tile.openstreetmap.org/{z}/{x}/{y}.png"),
            BaseMap::EsriTopo => format!(
                "https://server.arcgisonline.com/ArcGIS/rest/services/World_Topo_Map/MapServer/tile/{z}/{y}/{x}"
            ),
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            BaseMap::EsriSatellite => "jpg",
            BaseMap::OpenStreetMap => "png",
            BaseMap::EsriTopo => "jpg",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub map: BaseMap,
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

struct CachedTile {
    texture: TextureHandle,
    last_used: u64,
}

struct TileResult {
    key: TileKey,
    image: Option<ColorImage>,
    /// True cuando el servidor devolvió el tile vacío "Map data not yet available"
    unavailable: bool,
}

struct SharedQueue {
    deque: Mutex<VecDeque<TileKey>>,
    cv: Condvar,
}

pub struct TileManager {
    cache: HashMap<TileKey, CachedTile>,
    in_flight: HashSet<TileKey>,
    failed_cooldown: HashMap<TileKey, Instant>,
    tick: u64,
    queue: Arc<SharedQueue>,
    rx: Receiver<TileResult>,
    cache_dir: PathBuf,
    egui_ctx: Context,
}

impl TileManager {
    pub fn new(cache_dir: PathBuf, egui_ctx: Context) -> Self {
        let _ = fs::create_dir_all(&cache_dir);
        let queue = Arc::new(SharedQueue {
            deque: Mutex::new(VecDeque::with_capacity(96)),
            cv: Condvar::new(),
        });
        let (tx, rx): (Sender<TileResult>, Receiver<TileResult>) = channel();

        for _ in 0..WORKER_THREADS {
            let q = Arc::clone(&queue);
            let tx_c = tx.clone();
            let dir = cache_dir.clone();
            let ctx = egui_ctx.clone();
            thread::spawn(move || worker_loop(q, tx_c, dir, ctx));
        }

        Self {
            cache: HashMap::with_capacity(MAX_RAM_TILES),
            in_flight: HashSet::with_capacity(96),
            failed_cooldown: HashMap::new(),
            tick: 0,
            queue,
            rx,
            cache_dir,
            egui_ctx,
        }
    }

    pub fn next_frame(&mut self) {
        self.tick += 1;
        while let Ok(res) = self.rx.try_recv() {
            self.in_flight.remove(&res.key);
            if let Some(img) = res.image {
                let name = format!(
                    "{}_{}_{}_{}",
                    res.key.map.cache_subdir(),
                    res.key.z,
                    res.key.x,
                    res.key.y
                );
                let tex = self.egui_ctx.load_texture(name, img, TextureOptions::LINEAR);
                self.cache.insert(
                    res.key,
                    CachedTile {
                        texture: tex,
                        last_used: self.tick,
                    },
                );
                self.failed_cooldown.remove(&res.key);
            } else {
                let wait = if res.unavailable {
                    Duration::from_secs(3600)
                } else {
                    Duration::from_secs(20)
                };
                self.failed_cooldown
                    .insert(res.key, Instant::now() + wait);
            }
        }
        self.evict_if_needed();
    }

    #[inline]
    pub fn is_unavailable(&self, key: TileKey) -> bool {
        self.failed_cooldown
            .get(&key)
            .map_or(false, |&until| Instant::now() < until)
    }

    fn enqueue(&mut self, key: TileKey, max_backlog: usize) {
        if self.in_flight.insert(key) {
            if let Ok(mut q) = self.queue.deque.lock() {
                if q.len() > max_backlog {
                    if let Some(old) = q.pop_back() {
                        self.in_flight.remove(&old);
                    }
                }
                q.push_front(key);
                self.queue.cv.notify_one();
            }
        }
    }

    pub fn request_only(&mut self, key: TileKey) {
        if self.cache.contains_key(&key) || self.is_unavailable(key) {
            return;
        }
        self.enqueue(key, 80);
    }

    /// Devuelve el TextureId del tile si está en RAM; si no, lo encola en segundo plano (0 ms latencia).
    pub fn get_or_request(&mut self, key: TileKey) -> Option<TextureId> {
        if let Some(entry) = self.cache.get_mut(&key) {
            entry.last_used = self.tick;
            return Some(entry.texture.id());
        }
        if self.is_unavailable(key) {
            return None;
        }
        self.enqueue(key, 64);
        None
    }

    /// Busca en RAM un tile padre ya cargado para evitar parpadeos al hacer zoom.
    pub fn find_parent(&mut self, key: TileKey) -> Option<(TileKey, TextureId)> {
        let mut z = key.z;
        let mut x = key.x;
        let mut y = key.y;
        while z > 0 {
            z -= 1;
            x /= 2;
            y /= 2;
            let pk = TileKey {
                map: key.map,
                z,
                x,
                y,
            };
            if let Some(entry) = self.cache.get_mut(&pk) {
                entry.last_used = self.tick;
                return Some((pk, entry.texture.id()));
            }
        }
        None
    }

    pub fn cached_count(&self) -> usize {
        self.cache.len()
    }

    pub fn max_tiles(&self) -> usize {
        MAX_RAM_TILES
    }

    pub fn approx_ram_mb(&self) -> f64 {
        (self.cache.len() * 256 * 256 * 4) as f64 / (1024.0 * 1024.0)
    }

    pub fn pending_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn clear_disk_cache(&self) -> std::io::Result<()> {
        if self.cache_dir.exists() {
            fs::remove_dir_all(&self.cache_dir)?;
            fs::create_dir_all(&self.cache_dir)?;
        }
        Ok(())
    }

    fn evict_if_needed(&mut self) {
        while self.cache.len() > MAX_RAM_TILES {
            let lru_key = self
                .cache
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| *k);
            if let Some(k) = lru_key {
                self.cache.remove(&k);
            } else {
                break;
            }
        }
    }
}

fn worker_loop(
    queue: Arc<SharedQueue>,
    tx: Sender<TileResult>,
    cache_dir: PathBuf,
    egui_ctx: Context,
) {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(12))
        .user_agent("VisorRolesRust/0.2 (Windows)")
        .build();

    loop {
        // Espera sin polling (0% CPU en reposo y 0 ms de latencia al despertar)
        let key = {
            let mut guard = match queue.deque.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            loop {
                if let Some(k) = guard.pop_front() {
                    break k;
                }
                guard = match queue.cv.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        };

        let path = cache_dir
            .join(key.map.cache_subdir())
            .join(key.z.to_string())
            .join(key.x.to_string())
            .join(format!("{}.{}", key.y, key.map.ext()));

        let mut unavailable = false;
        let from_disk = path.exists();
        let bytes = if from_disk {
            fs::read(&path).ok()
        } else {
            let url = key.map.url(key.z, key.x, key.y);
            match agent.get(&url).call() {
                Ok(resp) => {
                    let mut buf = Vec::with_capacity(32 * 1024);
                    if resp.into_reader().read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                        Some(buf)
                    } else {
                        None
                    }
                }
                Err(_) => None,
            }
        };

        let image = match bytes {
            Some(b) => match decode_tile(&b) {
                TileDecode::Valid(img) => {
                    if !from_disk {
                        if let Some(parent) = path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let _ = fs::write(&path, &b);
                    }
                    Some(img)
                }
                TileDecode::Placeholder => {
                    unavailable = true;
                    if from_disk {
                        let _ = fs::remove_file(&path);
                    }
                    None
                }
                TileDecode::Invalid => {
                    if from_disk {
                        let _ = fs::remove_file(&path);
                    }
                    None
                }
            },
            None => None,
        };

        if tx
            .send(TileResult {
                key,
                image,
                unavailable,
            })
            .is_err()
        {
            return;
        }
        egui_ctx.request_repaint();
    }
}

enum TileDecode {
    Valid(ColorImage),
    Placeholder,
    Invalid,
}

/// Detector rápido con early-exit de tiles grises Esri ("Map data not yet available").
/// En fotos satelitales reales aborta en < 1 µs tras encontrar unos pocos píxeles de color.
fn is_esri_placeholder(w: u32, h: u32, raw: &[u8], stride: usize) -> bool {
    if w < 64 || h < 64 {
        return false;
    }
    let step = 8usize;
    let wu = w as usize;
    let hu = h as usize;
    let expected_samples = ((hu + step - 1) / step) * ((wu + step - 1) / step);
    let max_non_clean = (expected_samples / 16).max(4) as u32; // > 6.25% píxeles de color -> es foto real

    let mut total = 0u32;
    let mut flat_grey = 0u32;
    let mut white_txt = 0u32;
    let mut non_clean = 0u32;

    for y in (0..hu).step_by(step) {
        for x in (0..wu).step_by(step) {
            let i = (y * wu + x) * stride;
            if i + 2 >= raw.len() {
                continue;
            }
            let r = raw[i] as i32;
            let g = raw[i + 1] as i32;
            let b = raw[i + 2] as i32;
            total += 1;
            let chroma = (r - g).abs().max((g - b).abs()).max((r - b).abs());
            if chroma <= 4 && (190..=218).contains(&r) {
                flat_grey += 1;
            } else if chroma <= 8 && r >= 220 {
                white_txt += 1;
            } else {
                non_clean += 1;
                if non_clean > max_non_clean {
                    return false;
                }
            }
        }
    }
    if total == 0 {
        return false;
    }
    let grey_ratio = flat_grey as f32 / total as f32;
    let clean_ratio = (flat_grey + white_txt) as f32 / total as f32;
    grey_ratio >= 0.72 && clean_ratio >= 0.94
}

fn decode_tile(bytes: &[u8]) -> TileDecode {
    let Ok(dyn_img) = image::load_from_memory(bytes) else {
        return TileDecode::Invalid;
    };
    // Fast-path para JPEG RGB8 (Esri Satélite/Topo): evita doble copia a RGBA8
    match dyn_img {
        image::DynamicImage::ImageRgb8(rgb) => {
            let (w, h) = rgb.dimensions();
            let raw = rgb.as_raw();
            if is_esri_placeholder(w, h, raw, 3) {
                return TileDecode::Placeholder;
            }
            TileDecode::Valid(ColorImage::from_rgb([w as usize, h as usize], raw))
        }
        other => {
            let img = other.to_rgba8();
            let (w, h) = img.dimensions();
            let raw = img.as_raw();
            if is_esri_placeholder(w, h, raw, 4) {
                return TileDecode::Placeholder;
            }
            TileDecode::Valid(ColorImage::from_rgba_unmultiplied(
                [w as usize, h as usize],
                raw,
            ))
        }
    }
}
