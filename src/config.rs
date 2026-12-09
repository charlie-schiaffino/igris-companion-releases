use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionConfig {
    pub server_url: String,
    pub secret_path: String,
    pub username: String,
    pub password: String,
    pub optimize_videos: bool,
    #[serde(default)]
    pub transcribe_videos: bool,
    pub watch_clipboard: bool,
    pub start_with_windows: bool,
    #[serde(default)]
    pub extra_watch_dirs: Vec<String>,
}

impl Default for CompanionConfig {
    fn default() -> Self {
        Self {
            server_url: "https://igris.app".to_string(),
            secret_path: String::new(),
            username: String::new(),
            password: String::new(),
            optimize_videos: true,
            transcribe_videos: false,
            watch_clipboard: true,
            start_with_windows: true,
            extra_watch_dirs: Vec::new(),
        }
    }
}

impl CompanionConfig {
    pub fn normalized_server_url(&self) -> String {
        let trimmed = self.server_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            "https://igris.app".to_string()
        } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_string()
        } else {
            format!("https://{trimmed}")
        }
    }

    pub fn normalized_secret_path(&self) -> String {
        self.secret_path.trim().trim_matches('/').to_string()
    }

    /// Copia de la configuración sin sesión: borra usuario y contraseña y deja el resto
    /// (servidor, carpetas vigiladas, interruptores) como estaba.
    pub fn signed_out(&self) -> Self {
        Self {
            username: String::new(),
            password: String::new(),
            ..self.clone()
        }
    }

    /// Basta con usuario y contraseña: la ruta secreta es opcional (la app entra por `/api/auth/app-login`).
    pub fn is_configured(&self) -> bool {
        !self.username.trim().is_empty()
            && !self.password.trim().is_empty()
    }
}

pub fn config_file_path() -> PathBuf {
    let base = dirs::config_dir()
        .unwrap_or_else(|| std::env::temp_dir())
        .join("IgrisCompanion");
    let _ = fs::create_dir_all(&base);
    base.join("config.json")
}

pub fn load_config() -> CompanionConfig {
    let path = config_file_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return CompanionConfig::default();
    };
    serde_json::from_str::<CompanionConfig>(&raw).unwrap_or_default()
}

pub fn save_config(cfg: &CompanionConfig) -> Result<(), String> {
    let path = config_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("No se pudo crear carpeta config: {e}"))?;
    }
    let json = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("Error serializando configuración: {e}"))?;
    fs::write(&path, json).map_err(|e| format!("No se pudo guardar config.json: {e}"))?;
    sync_windows_autostart(cfg.start_with_windows);
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn sync_windows_autostart(enable: bool) {
    use winreg::enums::*;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let run_path = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    let Ok((key, _)) = hkcu.create_subkey(run_path) else {
        return;
    };

    if enable {
        if let Ok(exe) = std::env::current_exe() {
            let cmd = format!("\"{}\" --background", exe.display());
            let _ = key.set_value("IgrisCompanion", &cmd);
        }
    } else {
        let _ = key.delete_value("IgrisCompanion");
    }
}

#[cfg(not(target_os = "windows"))]
pub fn sync_windows_autostart(_enable: bool) {}

#[cfg(target_os = "windows")]
fn expand_win_env_vars(raw: &str) -> String {
    let mut out = raw.to_string();
    for var in ["USERPROFILE", "LOCALAPPDATA", "APPDATA", "OneDrive", "OneDriveConsumer"] {
        let token = format!("%{var}%");
        if out.contains(&token) {
            if let Ok(val) = std::env::var(var) {
                out = out.replace(&token, &val);
            }
        }
        let token_ci = token.to_ascii_lowercase();
        if out.to_ascii_lowercase().contains(&token_ci) {
            if let Ok(val) = std::env::var(var) {
                // Case-insensitive replacement for %userprofile%
                let lower = out.to_ascii_lowercase();
                if let Some(idx) = lower.find(&token_ci) {
                    out.replace_range(idx..idx + token.len(), &val);
                }
            }
        }
    }
    out
}

#[cfg(target_os = "windows")]
fn collect_registry_shell_folders(candidates: &mut Vec<PathBuf>) {
    use winreg::enums::*;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let path = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\User Shell Folders";
    let Ok(key) = hkcu.open_subkey(path) else {
        return;
    };

    // Known Folder GUIDs for Screenshots & Captures
    for value_name in [
        "{B7BEDE81-DF94-4682-A7D8-57A52620B86F}", // Screenshots
        "{EDC0FE71-98D8-4F4A-B920-C8DC133CB165}", // Captures / Recordings
    ] {
        if let Ok(raw) = key.get_value::<String, _>(value_name) {
            let expanded = expand_win_env_vars(&raw);
            candidates.push(PathBuf::from(expanded));
        }
    }

    if let Ok(pics) = key.get_value::<String, _>("My Pictures") {
        let base = PathBuf::from(expand_win_env_vars(&pics));
        candidates.push(base.join("Screenshots"));
        candidates.push(base.join("Capturas de pantalla"));
    }

    if let Ok(vids) = key.get_value::<String, _>("My Video") {
        let base = PathBuf::from(expand_win_env_vars(&vids));
        candidates.push(base.join("Screen Recordings"));
        candidates.push(base.join("Grabaciones de pantalla"));
        candidates.push(base.join("Captures"));
    }
}

#[cfg(not(target_os = "windows"))]
fn collect_registry_shell_folders(_candidates: &mut Vec<PathBuf>) {}

/// Descubre automáticamente todas las carpetas donde Windows 11 (`Win + Shift + S` / Recortes / Game Bar)
/// guarda capturas de pantalla y grabaciones de video, incluyendo OneDrive e instalaciones en español/inglés.
pub fn discover_watch_dirs(cfg: &CompanionConfig) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    collect_registry_shell_folders(&mut candidates);

    if let Some(pic) = dirs::picture_dir() {
        candidates.push(pic.join("Screenshots"));
        candidates.push(pic.join("Capturas de pantalla"));
    }

    if let Some(vid) = dirs::video_dir() {
        candidates.push(vid.join("Screen Recordings"));
        candidates.push(vid.join("Grabaciones de pantalla"));
        candidates.push(vid.join("Captures"));
    }

    for env_key in ["USERPROFILE", "OneDrive", "OneDriveConsumer"] {
        if let Ok(root_str) = std::env::var(env_key) {
            let root = PathBuf::from(root_str);
            for pics_name in ["Pictures", "Imágenes"] {
                candidates.push(root.join(pics_name).join("Screenshots"));
                candidates.push(root.join(pics_name).join("Capturas de pantalla"));
            }
            for vids_name in ["Videos", "Vídeos"] {
                candidates.push(root.join(vids_name).join("Screen Recordings"));
                candidates.push(root.join(vids_name).join("Grabaciones de pantalla"));
                candidates.push(root.join(vids_name).join("Captures"));
            }
        }
    }

    // Carpeta interna de Herramienta Recortes (Win + Shift + S en Windows 11) cuando graba video MP4
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let snip_temp = PathBuf::from(local_app_data)
            .join("Packages")
            .join("Microsoft.ScreenSketch_8wekyb3d8bbwe")
            .join("TempState");
        candidates.push(snip_temp.clone());
        candidates.push(snip_temp.join("Recordings"));
        candidates.push(snip_temp.join("Screen Recordings"));
    }

    for extra in &cfg.extra_watch_dirs {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }

    let mut seen = HashSet::new();
    let mut valid_dirs = Vec::new();

    for dir in candidates {
        if dir.is_dir() {
            let key = normalize_dir_key(&dir);
            if seen.insert(key) {
                valid_dirs.push(dir);
            }
        }
    }

    valid_dirs
}

fn normalize_dir_key(path: &Path) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical.to_string_lossy().to_ascii_lowercase()
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn cerrar_sesion_borra_solo_usuario_y_contrasena() {
        let cfg = CompanionConfig {
            username: "luz".into(),
            password: "clave".into(),
            watch_clipboard: true,
            extra_watch_dirs: vec!["D:/Capturas".into()],
            ..CompanionConfig::default()
        };
        assert!(cfg.is_configured());

        let out = cfg.signed_out();
        assert!(!out.is_configured());
        assert!(out.username.is_empty() && out.password.is_empty());
        assert_eq!(out.server_url, cfg.server_url);
        assert!(out.watch_clipboard);
        assert_eq!(out.extra_watch_dirs, cfg.extra_watch_dirs);
    }
}
