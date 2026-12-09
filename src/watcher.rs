use crate::config::{discover_watch_dirs, CompanionConfig};
use arboard::Clipboard;
use image::{ImageBuffer, Rgba};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureKind {
    Screenshot,
    Video,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureItem {
    pub seq: u64,
    pub kind: CaptureKind,
    pub path: PathBuf,
    pub filename: String,
    pub size_bytes: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub source_label: String,
}

struct RecentDedupe {
    recent_images: Vec<(u32, u32, Instant)>,
    recent_videos: Vec<(u64, Instant)>,
    next_seq: u64,
}

impl RecentDedupe {
    fn new() -> Self {
        Self {
            recent_images: Vec::new(),
            recent_videos: Vec::new(),
            next_seq: 1,
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq += 1;
        s
    }

    fn check_and_record_image(&mut self, w: u32, h: u32) -> bool {
        let now = Instant::now();
        self.recent_images
            .retain(|(_, _, ts)| now.duration_since(*ts) < Duration::from_millis(4800));
        if self
            .recent_images
            .iter()
            .any(|(rw, rh, _)| *rw == w && *rh == h)
        {
            return false;
        }
        self.recent_images.push((w, h, now));
        true
    }

    fn check_and_record_video(&mut self, size_bytes: u64) -> bool {
        let now = Instant::now();
        self.recent_videos
            .retain(|(_, ts)| now.duration_since(*ts) < Duration::from_secs(7));
        if self.recent_videos.iter().any(|(sz, _)| *sz == size_bytes) {
            return false;
        }
        self.recent_videos.push((size_bytes, now));
        true
    }
}

#[derive(Clone)]
struct PendingFileState {
    last_size: u64,
    stable_since: Instant,
}

pub struct WatcherControl {
    pub paused: Arc<AtomicBool>,
    pub config: Arc<RwLock<CompanionConfig>>,
    last_clipboard_hash: Arc<Mutex<Option<u64>>>,
}

impl WatcherControl {
    pub fn mark_ignore_next_clipboard(&self) {
        if let Ok(mut cb) = Clipboard::new() {
            if let Ok(img) = cb.get_image() {
                let h = fingerprint_rgba(img.width, img.height, &img.bytes);
                if let Ok(mut guard) = self.last_clipboard_hash.lock() {
                    *guard = Some(h);
                }
            }
        }
    }
}

pub fn spawn_capture_watchers<F>(
    initial_config: CompanionConfig,
    on_capture: F,
) -> WatcherControl
where
    F: Fn(CaptureItem) + Send + Sync + 'static,
{
    let paused = Arc::new(AtomicBool::new(false));
    let config = Arc::new(RwLock::new(initial_config));
    let dedupe = Arc::new(Mutex::new(RecentDedupe::new()));
    let callback = Arc::new(on_capture);
    let last_clipboard_hash = Arc::new(Mutex::new(None));

    // 1. Hilo vigilante del Portapapeles para capturas Win + Shift + S instantáneas
    {
        let paused = Arc::clone(&paused);
        let config = Arc::clone(&config);
        let dedupe = Arc::clone(&dedupe);
        let callback = Arc::clone(&callback);
        let last_hash_ref = Arc::clone(&last_clipboard_hash);

        thread::spawn(move || {
            let mut clipboard = Clipboard::new().ok();

            // Capturamos hash inicial al arrancar para no disparar popup con una imagen vieja
            if let Some(cb) = clipboard.as_mut() {
                if let Ok(img) = cb.get_image() {
                    let h = fingerprint_rgba(img.width, img.height, &img.bytes);
                    if let Ok(mut guard) = last_hash_ref.lock() {
                        *guard = Some(h);
                    }
                }
            }

            loop {
                thread::sleep(Duration::from_millis(450));

                if paused.load(Ordering::Relaxed) {
                    continue;
                }

                let watch_cb = config
                    .read()
                    .map(|c| c.watch_clipboard)
                    .unwrap_or(true);
                if !watch_cb {
                    continue;
                }

                if clipboard.is_none() {
                    clipboard = Clipboard::new().ok();
                }
                let Some(cb) = clipboard.as_mut() else {
                    continue;
                };

                let Ok(img) = cb.get_image() else {
                    continue;
                };

                if img.width < 16 || img.height < 16 {
                    continue;
                }

                let hash = fingerprint_rgba(img.width, img.height, &img.bytes);
                {
                    let Ok(mut guard) = last_hash_ref.lock() else {
                        continue;
                    };
                    if *guard == Some(hash) {
                        continue;
                    }
                    *guard = Some(hash);
                }

                let w = img.width as u32;
                let h = img.height as u32;

                let seq_opt = {
                    let Ok(mut d) = dedupe.lock() else {
                        continue;
                    };
                    if d.check_and_record_image(w, h) {
                        Some(d.alloc_seq())
                    } else {
                        None
                    }
                };

                let Some(seq) = seq_opt else {
                    continue;
                };

                if let Some((saved_path, filename, size_bytes)) =
                    save_clipboard_png(w, h, img.bytes.into_owned())
                {
                    callback(CaptureItem {
                        seq,
                        kind: CaptureKind::Screenshot,
                        path: saved_path,
                        filename,
                        size_bytes,
                        width: Some(w),
                        height: Some(h),
                        source_label: "Win+Shift+S · Portapapeles".to_string(),
                    });
                }
            }
        });
    }

    // 2. Hilo vigilante de carpetas de Windows 11 (Screenshots + Videos\Screen Recordings + ScreenSketch\TempState)
    {
        let paused = Arc::clone(&paused);
        let config = Arc::clone(&config);
        let dedupe = Arc::clone(&dedupe);
        let callback = Arc::clone(&callback);

        thread::spawn(move || {
            let mut known_files: HashSet<PathBuf> = HashSet::new();
            let mut watched_roots_initialized: HashSet<PathBuf> = HashSet::new();
            let mut pending: HashMap<PathBuf, PendingFileState> = HashMap::new();
            let boot_system_time = SystemTime::now();

            loop {
                let dirs = config
                    .read()
                    .map(|cfg| discover_watch_dirs(&cfg))
                    .unwrap_or_default();

                for dir in &dirs {
                    let is_first_scan = watched_roots_initialized.insert(dir.clone());
                    let Ok(entries) = fs::read_dir(dir) else {
                        continue;
                    };

                    for entry in entries.flatten() {
                        let path = entry.path();
                        if !path.is_file() || known_files.contains(&path) {
                            continue;
                        }

                        let Some(kind) = classify_capture_extension(&path) else {
                            continue;
                        };

                        if is_first_scan {
                            // Archivos existentes antes de abrir IGRIS Companion no disparan ventana
                            known_files.insert(path);
                            continue;
                        }

                        let Ok(meta) = entry.metadata() else {
                            continue;
                        };

                        // Ignorar archivos viejos si recién se montó una carpeta
                        if let Ok(modified) = meta.modified() {
                            if modified + Duration::from_secs(3) < boot_system_time {
                                known_files.insert(path);
                                continue;
                            }
                        }

                        if paused.load(Ordering::Relaxed) {
                            known_files.insert(path);
                            continue;
                        }

                        let current_len = meta.len();
                        let now = Instant::now();

                        let entry_state = pending.entry(path.clone()).or_insert(PendingFileState {
                            last_size: current_len,
                            stable_since: now,
                        });

                        if current_len != entry_state.last_size || current_len == 0 {
                            entry_state.last_size = current_len;
                            entry_state.stable_since = now;
                            continue;
                        }

                        // Para videos MP4 de Win+Shift+S esperamos >= 1.25s sin crecer Y sin lock de escritura
                        let min_stable = match kind {
                            CaptureKind::Video => Duration::from_millis(1250),
                            CaptureKind::Screenshot => Duration::from_millis(450),
                        };

                        if now.duration_since(entry_state.stable_since) < min_stable {
                            continue;
                        }

                        if !is_file_unlocked_for_read(&path) {
                            // ScreenSketch.exe todavía está grabando o cerrando el átomo moov del MP4
                            entry_state.stable_since = now;
                            continue;
                        }

                        pending.remove(&path);
                        known_files.insert(path.clone());

                        let filename = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("captura")
                            .to_string();

                        match kind {
                            CaptureKind::Screenshot => {
                                let dims = image::image_dimensions(&path).ok();
                                let seq_opt = {
                                    let Ok(mut d) = dedupe.lock() else {
                                        continue;
                                    };
                                    let unique = match dims {
                                        Some((w, h)) => d.check_and_record_image(w, h),
                                        None => true,
                                    };
                                    if unique {
                                        Some(d.alloc_seq())
                                    } else {
                                        None
                                    }
                                };

                                if let Some(seq) = seq_opt {
                                    callback(CaptureItem {
                                        seq,
                                        kind: CaptureKind::Screenshot,
                                        path,
                                        filename,
                                        size_bytes: current_len,
                                        width: dims.map(|d| d.0),
                                        height: dims.map(|d| d.1),
                                        source_label: "Win+Shift+S · Captura guardada".to_string(),
                                    });
                                }
                            }
                            CaptureKind::Video => {
                                if current_len < 1024 {
                                    continue;
                                }
                                let seq_opt = {
                                    let Ok(mut d) = dedupe.lock() else {
                                        continue;
                                    };
                                    if d.check_and_record_video(current_len) {
                                        Some(d.alloc_seq())
                                    } else {
                                        None
                                    }
                                };

                                if let Some(seq) = seq_opt {
                                    let is_snip_temp = path
                                        .to_string_lossy()
                                        .contains("Microsoft.ScreenSketch");
                                    let source_label = if is_snip_temp {
                                        "Win+Shift+S · Grabación Recortes".to_string()
                                    } else {
                                        "Win+Shift+S · Grabación de pantalla".to_string()
                                    };

                                    callback(CaptureItem {
                                        seq,
                                        kind: CaptureKind::Video,
                                        path,
                                        filename,
                                        size_bytes: current_len,
                                        width: None,
                                        height: None,
                                        source_label,
                                    });
                                }
                            }
                        }
                    }
                }

                // Limpiar pendientes huérfanos si el archivo temporal fue borrado antes de cerrarse
                pending.retain(|p, _| p.exists());

                thread::sleep(Duration::from_millis(600));
            }
        });
    }

    WatcherControl {
        paused,
        config,
        last_clipboard_hash,
    }
}

/// Permite subir manualmente lo que haya en este instante en el portapapeles desde el ícono de bandeja.
pub fn grab_current_clipboard_screenshot(seq: u64) -> Result<CaptureItem, String> {
    let mut cb = Clipboard::new().map_err(|e| format!("No se pudo leer el portapapeles: {e}"))?;
    let img = cb
        .get_image()
        .map_err(|_| "El portapapeles actual no contiene ninguna captura de imagen".to_string())?;

    let w = img.width as u32;
    let h = img.height as u32;
    let (saved_path, filename, size_bytes) = save_clipboard_png(w, h, img.bytes.into_owned())
        .ok_or_else(|| "No se pudo codificar la captura PNG temporal".to_string())?;

    Ok(CaptureItem {
        seq,
        kind: CaptureKind::Screenshot,
        path: saved_path,
        filename,
        size_bytes,
        width: Some(w),
        height: Some(h),
        source_label: "Portapapeles manual".to_string(),
    })
}

fn classify_capture_extension(path: &Path) -> Option<CaptureKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" => Some(CaptureKind::Screenshot),
        "mp4" | "mov" | "mkv" | "webm" => Some(CaptureKind::Video),
        _ => None,
    }
}

/// En Windows abre el archivo exigiendo `FILE_SHARE_READ` exclusivo (sin `FILE_SHARE_WRITE`),
/// de modo que devuelve `false` mientras `ScreenSketch.exe` siga grabando el MP4.
#[cfg(target_os = "windows")]
fn is_file_unlocked_for_read(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .is_ok()
}

#[cfg(not(target_os = "windows"))]
fn is_file_unlocked_for_read(path: &Path) -> bool {
    fs::File::open(path).is_ok()
}

fn fingerprint_rgba(width: usize, height: usize, bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in (width as u64).to_le_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    for b in (height as u64).to_le_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let step = (bytes.len() / 4096).max(1);
    let mut i = 0;
    while i < bytes.len() {
        hash ^= u64::from(bytes[i]);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += step;
    }
    hash
}

fn save_clipboard_png(width: u32, height: u32, rgba: Vec<u8>) -> Option<(PathBuf, String, u64)> {
    let dir = std::env::temp_dir().join("igris-captures");
    let _ = fs::create_dir_all(&dir);

    // Mantener limpio el directorio temporal (borrar capturas temporales de > 24h)
    cleanup_old_temp_captures(&dir);

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let filename = format!("Captura_{ts}.png");
    let out_path = dir.join(&filename);

    let buffer: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(width, height, rgba)?;
    buffer.save(&out_path).ok()?;
    let size = fs::metadata(&out_path).ok()?.len();
    Some((out_path, filename, size))
}

fn cleanup_old_temp_captures(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now() - Duration::from_secs(24 * 3600);
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata() {
            if let Ok(modified) = meta.modified() {
                if modified < cutoff {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}
