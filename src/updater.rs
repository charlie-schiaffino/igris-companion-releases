use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const CURRENT_VERSION: &str = match option_env!("IGRIS_COMPANION_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

pub const LATEST_MANIFEST_URL: &str =
    "https://github.com/charlie-schiaffino/igris-companion-releases/releases/latest/download/latest.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    pub tag: String,
    pub sha256: String,
    pub download_url: String,
    #[serde(default)]
    pub notes: String,
}

#[derive(Debug, Clone)]
pub enum UpdateNotification {
    UpToDate(String),
    Downloading(String),
    CheckFailed(String),
    RestartingToNewVersion,
}

/// Al arrancar la nueva versión tras un auto-update, elimina el ejecutable `.old.exe` anterior.
pub fn cleanup_old_binary_on_startup() {
    let Ok(current) = std::env::current_exe() else {
        return;
    };
    let old_path = sibling_with_suffix(&current, ".old.exe");
    let new_path = sibling_with_suffix(&current, ".new.exe");

    thread::spawn(move || {
        for _ in 0..6 {
            if old_path.exists() && fs::remove_file(&old_path).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(450));
        }
        let _ = fs::remove_file(&new_path);
        let trampoline = std::env::temp_dir().join("igris_apply_update.cmd");
        let _ = fs::remove_file(trampoline);
    });
}

/// Inicia el hilo en segundo plano que revisa `igris-companion-releases` cada 60s
/// (y también bajo demanda desde el menú/configuración) y aplica el auto-update en caliente.
pub fn spawn_auto_updater<F>(
    is_uploading: Arc<AtomicBool>,
    manual_rx: Receiver<()>,
    notify: F,
) where
    F: Fn(UpdateNotification, bool) + Send + Sync + 'static,
{
    thread::spawn(move || {
        let Ok(client) = Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent(format!("IGRIS-Companion-Updater/{CURRENT_VERSION}"))
            .build()
        else {
            return;
        };

        // Primera revisión automática a los 10 segundos de abrir el companion
        let mut next_wait = Duration::from_secs(10);

        loop {
            let is_manual = match manual_rx.recv_timeout(next_wait) {
                Ok(()) => {
                    // Drenar clics repetidos acumulados
                    while manual_rx.try_recv().is_ok() {}
                    true
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => false,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };

            next_wait = Duration::from_secs(60);

            match check_and_maybe_install(&client, &is_uploading, &notify, is_manual) {
                Ok(true) => {
                    // Se aplicó la actualización y se lanzó el nuevo proceso; salimos del hilo
                    break;
                }
                Ok(false) => {}
                Err(err) => {
                    if is_manual {
                        notify(UpdateNotification::CheckFailed(err), true);
                    }
                }
            }
        }
    });
}

fn check_and_maybe_install<F>(
    client: &Client,
    is_uploading: &Arc<AtomicBool>,
    notify: &F,
    is_manual: bool,
) -> Result<bool, String>
where
    F: Fn(UpdateNotification, bool),
{
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let url = format!("{LATEST_MANIFEST_URL}?cb={ts}");

    let resp = client
        .get(&url)
        .header("Cache-Control", "no-cache, no-store, must-revalidate")
        .header("Pragma", "no-cache")
        .send()
        .map_err(|e| format!("No se pudo consultar actualizaciones: {e}"))?;

    if resp.status().as_u16() == 404 {
        if is_manual {
            notify(
                UpdateNotification::UpToDate(CURRENT_VERSION.to_string()),
                true,
            );
        }
        return Ok(false);
    }

    if !resp.status().is_success() {
        return Err(format!(
            "Servidor de releases respondió HTTP {}",
            resp.status()
        ));
    }

    let manifest: ReleaseManifest = resp
        .json()
        .map_err(|e| format!("Manifiesto latest.json inválido: {e}"))?;

    let remote_ver = manifest.version.trim().trim_start_matches('v');
    if !is_newer_version(remote_ver, CURRENT_VERSION) {
        if is_manual {
            notify(
                UpdateNotification::UpToDate(CURRENT_VERSION.to_string()),
                true,
            );
        }
        return Ok(false);
    }

    // Esperar a que termine cualquier subida activa de video/foto para no cortarla
    while is_uploading.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_secs(2));
    }

    notify(
        UpdateNotification::Downloading(remote_ver.to_string()),
        is_manual,
    );

    let bin_resp = client
        .get(&manifest.download_url)
        .header("Cache-Control", "no-cache")
        .send()
        .map_err(|e| format!("Error descargando nueva versión v{remote_ver}: {e}"))?;

    if !bin_resp.status().is_success() {
        return Err(format!(
            "No se pudo descargar igris-companion.exe (HTTP {})",
            bin_resp.status()
        ));
    }

    let bytes = bin_resp
        .bytes()
        .map_err(|e| format!("Descarga incompleta: {e}"))?;

    // Validar cabecera PE de Windows ("MZ") y tamaño mínimo razonable
    if bytes.len() < 500_000 || &bytes[0..2] != b"MZ" {
        return Err("El archivo descargado no es un ejecutable Windows válido".to_string());
    }

    // Verificar integridad criptográfica SHA-256 exacta
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let actual_sha = to_hex_lower(&hasher.finalize());
    let expected_sha = manifest.sha256.trim().to_ascii_lowercase();

    if !expected_sha.is_empty() && actual_sha != expected_sha {
        return Err(format!(
            "Checksum SHA-256 no coincide (esperado {}, recibido {})",
            &expected_sha[..expected_sha.len().min(12)],
            &actual_sha[..12]
        ));
    }

    apply_windows_self_update(&bytes, remote_ver)?;
    notify(UpdateNotification::RestartingToNewVersion, is_manual);
    Ok(true)
}

fn apply_windows_self_update(new_exe_bytes: &[u8], new_version: &str) -> Result<(), String> {
    let current_exe = std::env::current_exe()
        .map_err(|e| format!("No se pudo ubicar ejecutable actual: {e}"))?;

    let staged_near = sibling_with_suffix(&current_exe, ".new.exe");
    let old_near = sibling_with_suffix(&current_exe, ".old.exe");

    // Estrategia 1 (Atómica en NTFS): renombrar el .exe en ejecución a .old.exe, colocar el nuevo y relanzar
    if fs::write(&staged_near, new_exe_bytes).is_ok() {
        let _ = fs::remove_file(&old_near);
        if fs::rename(&current_exe, &old_near).is_ok() {
            match fs::rename(&staged_near, &current_exe) {
                Ok(()) => {
                    spawn_updated_instance(&current_exe, new_version)?;
                    return Ok(());
                }
                Err(_) => {
                    // Revertir si algo rarísimo impidió mover staged_near
                    let _ = fs::rename(&old_near, &current_exe);
                }
            }
        }
        let _ = fs::remove_file(&staged_near);
    }

    // Estrategia 2 (Fallback con trampolín silencioso en %TEMP% si la carpeta actual tenía bloqueo transitorio)
    let temp_staged = std::env::temp_dir().join("igris-companion-staged.exe");
    fs::write(&temp_staged, new_exe_bytes)
        .map_err(|e| format!("No se pudo escribir actualización temporal: {e}"))?;

    spawn_windows_trampoline(&temp_staged, &current_exe, new_version)
}

fn spawn_updated_instance(exe_path: &Path, new_version: &str) -> Result<(), String> {
    Command::new(exe_path)
        .arg(format!("--updated-to={new_version}"))
        .spawn()
        .map_err(|e| format!("No se pudo iniciar la versión actualizada: {e}"))?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn spawn_windows_trampoline(
    staged_exe: &Path,
    target_exe: &Path,
    new_version: &str,
) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let script_path = std::env::temp_dir().join("igris_apply_update.cmd");
    let script = format!(
        "@echo off\r\n\
         ping 127.0.0.1 -n 3 > nul\r\n\
         move /Y \"{}\" \"{}\" > nul\r\n\
         start \"\" \"{}\" --updated-to={}\r\n\
         del \"%~f0\"\r\n",
        staged_exe.display(),
        target_exe.display(),
        target_exe.display(),
        new_version
    );

    fs::write(&script_path, script)
        .map_err(|e| format!("No se pudo preparar script de actualización: {e}"))?;

    Command::new("cmd")
        .args(["/C", &script_path.to_string_lossy()])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("No se pudo lanzar aplicador de actualización: {e}"))?;

    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn spawn_windows_trampoline(
    staged_exe: &Path,
    target_exe: &Path,
    new_version: &str,
) -> Result<(), String> {
    fs::copy(staged_exe, target_exe)
        .map_err(|e| format!("Error copiando binario actualizado: {e}"))?;
    let _ = fs::remove_file(staged_exe);
    spawn_updated_instance(target_exe, new_version)
}

fn sibling_with_suffix(exe: &Path, suffix: &str) -> PathBuf {
    let stem = exe
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("igris-companion");
    let parent = exe.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{stem}{suffix}"))
}

pub fn is_newer_version(remote: &str, local: &str) -> bool {
    parse_semver(remote) > parse_semver(local)
}

fn parse_semver(v: &str) -> (u64, u64, u64) {
    let clean = v.trim().trim_start_matches('v');
    let mut parts = clean
        .split(['.', '-', '+'])
        .filter_map(|p| p.parse::<u64>().ok());
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn to_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
