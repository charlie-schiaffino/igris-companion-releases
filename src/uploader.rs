use crate::config::CompanionConfig;
use crate::watcher::{CaptureItem, CaptureKind};
use reqwest::blocking::{multipart, Client};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadOptions {
    pub title: String,
    pub password: String,
    pub optimize_video: bool,
    #[serde(default)]
    pub transcribe_video: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadProgressReport {
    pub percent: u8,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadSuccess {
    pub share_url: String,
    pub slug: String,
    pub kind: CaptureKind,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    error: Option<String>,
}

#[derive(Deserialize)]
struct GalleryCreatedDto {
    slug: String,
}

#[derive(Deserialize)]
struct VideoCreatedDto {
    slug: String,
}

#[derive(Deserialize)]
struct ChunkInitResponse {
    upload_id: String,
    chunk_size: usize,
}

#[derive(Deserialize)]
struct ChunkStatusPayload {
    status: String,
    video: Option<VideoCreatedDto>,
    error: Option<String>,
}

fn build_client() -> Result<Client, String> {
    Client::builder()
        .cookie_store(true)
        .timeout(Duration::from_secs(90))
        .user_agent("IGRIS-Windows-Companion/1.0")
        .build()
        .map_err(|e| format!("No se pudo inicializar cliente HTTPS: {e}"))
}

/// Sin ruta secreta la app entra solo con usuario y contraseña (`/api/auth/app-login`);
/// si alguien la llenó en "Avanzado", se usa el inicio de sesión normal del Studio.
fn login_request(base_url: &str, cfg: &CompanionConfig) -> (String, serde_json::Value) {
    let secret = cfg.normalized_secret_path();
    if secret.is_empty() {
        (
            format!("{base_url}/api/auth/app-login"),
            serde_json::json!({ "username": cfg.username.trim(), "password": cfg.password }),
        )
    } else {
        (
            format!("{base_url}/api/auth/login"),
            serde_json::json!({
                "secret_path": secret,
                "username": cfg.username.trim(),
                "password": cfg.password,
            }),
        )
    }
}

fn authenticate(client: &Client, cfg: &CompanionConfig) -> Result<String, String> {
    if !cfg.is_configured() {
        return Err("Configura tu usuario y contraseña de Studio primero".to_string());
    }

    let base_url = cfg.normalized_server_url();
    let (login_url, body) = login_request(&base_url, cfg);

    let res = client
        .post(&login_url)
        .json(&body)
        .send()
        .map_err(|e| format!("No se pudo conectar a {base_url}: {e}"))?;

    if !res.status().is_success() {
        let status = res.status();
        let detail = res
            .json::<ApiErrorBody>()
            .ok()
            .and_then(|b| b.error)
            .unwrap_or_else(|| format!("Credenciales rechazadas (HTTP {status})"));
        return Err(detail);
    }

    Ok(base_url)
}

pub fn test_connection(cfg: &CompanionConfig) -> Result<String, String> {
    let client = build_client()?;
    let base_url = authenticate(&client, cfg)?;

    let check_url = format!("{base_url}/api/admin/videos");
    let res = client
        .get(&check_url)
        .send()
        .map_err(|e| format!("Error verificando biblioteca en {base_url}: {e}"))?;

    if !res.status().is_success() {
        return Err(format!(
            "Sesión iniciada, pero /api/admin/videos respondió HTTP {}",
            res.status()
        ));
    }

    Ok(format!("Conectado correctamente a {base_url}"))
}

pub fn upload_capture<F>(
    cfg: &CompanionConfig,
    item: &CaptureItem,
    opts: &UploadOptions,
    cancel_flag: &Arc<AtomicBool>,
    on_progress: F,
) -> Result<UploadSuccess, String>
where
    F: Fn(UploadProgressReport),
{
    on_progress(UploadProgressReport {
        percent: 2,
        label: "Autenticando con IGRIS...".to_string(),
    });

    let client = build_client()?;
    let base_url = authenticate(&client, cfg)?;

    if cancel_flag.load(Ordering::Relaxed) {
        return Err("Subida cancelada".to_string());
    }

    match item.kind {
        CaptureKind::Screenshot => upload_screenshot(&client, &base_url, item, opts, &on_progress),
        CaptureKind::Video => {
            upload_video_chunked(&client, &base_url, item, opts, cancel_flag, &on_progress)
        }
    }
}

fn upload_screenshot<F>(
    client: &Client,
    base_url: &str,
    item: &CaptureItem,
    opts: &UploadOptions,
    on_progress: &F,
) -> Result<UploadSuccess, String>
where
    F: Fn(UploadProgressReport),
{
    let bytes = fs::read(&item.path)
        .map_err(|e| format!("No se pudo leer la captura {}: {e}", item.filename))?;

    on_progress(UploadProgressReport {
        percent: 35,
        label: format!("Subiendo captura ({})...", human_bytes(bytes.len() as u64)),
    });

    let mime = guess_mime(&item.path, CaptureKind::Screenshot);
    let file_part = multipart::Part::bytes(bytes)
        .file_name(item.filename.clone())
        .mime_str(mime)
        .map_err(|e| format!("MIME inválido: {e}"))?;

    let mut form = multipart::Form::new().part("files", file_part);
    if !opts.title.trim().is_empty() {
        form = form.text("title", opts.title.trim().to_string());
    }
    if !opts.password.trim().is_empty() {
        form = form.text("password", opts.password.trim().to_string());
    }

    let url = format!("{base_url}/api/admin/galleries");
    let res = client
        .post(&url)
        .multipart(form)
        .send()
        .map_err(|e| format!("Error de red subiendo captura: {e}"))?;

    if !res.status().is_success() {
        let status = res.status();
        let detail = res
            .json::<ApiErrorBody>()
            .ok()
            .and_then(|b| b.error)
            .unwrap_or_else(|| format!("Error subiendo captura (HTTP {status})"));
        return Err(detail);
    }

    let created: GalleryCreatedDto = res
        .json()
        .map_err(|e| format!("Respuesta inválida del servidor: {e}"))?;

    on_progress(UploadProgressReport {
        percent: 100,
        label: "¡Captura subida!".to_string(),
    });

    let share_url = format!("{base_url}/i/{}", created.slug);
    Ok(UploadSuccess {
        share_url,
        slug: created.slug,
        kind: CaptureKind::Screenshot,
    })
}

fn upload_video_chunked<F>(
    client: &Client,
    base_url: &str,
    item: &CaptureItem,
    opts: &UploadOptions,
    cancel_flag: &Arc<AtomicBool>,
    on_progress: &F,
) -> Result<UploadSuccess, String>
where
    F: Fn(UploadProgressReport),
{
    let mut file = File::open(&item.path)
        .map_err(|e| format!("No se pudo abrir el video {}: {e}", item.filename))?;
    let total_bytes = file
        .metadata()
        .map_err(|e| format!("Error leyendo tamaño del video: {e}"))?
        .len();

    if total_bytes == 0 {
        return Err("El archivo de video está vacío".to_string());
    }

    let mime = guess_mime(&item.path, CaptureKind::Video);
    let title_opt = (!opts.title.trim().is_empty()).then(|| opts.title.trim().to_string());
    let pass_opt = (!opts.password.trim().is_empty()).then(|| opts.password.trim().to_string());

    let init_url = format!("{base_url}/api/admin/videos/upload/init");
    let init_res = client
        .post(&init_url)
        .json(&serde_json::json!({
            "filename": item.filename,
            "content_type": mime,
            "total_bytes": total_bytes,
            "title": title_opt,
            "password": pass_opt,
            "optimize": opts.optimize_video,
            "optimize_profile": if opts.optimize_video { Some("screen") } else { None },
            "optimize_codec": if opts.optimize_video { Some("h264") } else { None },
            "transcribe": opts.transcribe_video,
        }))
        .send()
        .map_err(|e| format!("No se pudo iniciar subida por bloques: {e}"))?;

    if !init_res.status().is_success() {
        let status = init_res.status();
        let detail = init_res
            .json::<ApiErrorBody>()
            .ok()
            .and_then(|b| b.error)
            .unwrap_or_else(|| format!("Error iniciando subida (HTTP {status})"));
        return Err(detail);
    }

    let init_data: ChunkInitResponse = init_res
        .json()
        .map_err(|e| format!("Respuesta init inválida: {e}"))?;

    let chunk_size = init_data.chunk_size.max(1024 * 1024);
    let upload_id = init_data.upload_id;
    let mut offset: u64 = 0;

    while offset < total_bytes {
        if cancel_flag.load(Ordering::Relaxed) {
            let abort_url = format!("{base_url}/api/admin/videos/upload/{upload_id}");
            let _ = client.delete(&abort_url).send();
            return Err("Subida cancelada".to_string());
        }

        let to_read = ((total_bytes - offset) as usize).min(chunk_size);
        let mut buf = vec![0u8; to_read];
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("Error leyendo bloque del video: {e}"))?;
        file.read_exact(&mut buf)
            .map_err(|e| format!("Error leyendo bytes del video: {e}"))?;

        let chunk_url = format!(
            "{base_url}/api/admin/videos/upload/{upload_id}/chunk?offset={offset}"
        );

        let mut last_err = None;
        for attempt in 0..3 {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(650 * attempt as u64));
            }
            match client
                .put(&chunk_url)
                .header("Content-Type", "application/octet-stream")
                .body(buf.clone())
                .send()
            {
                Ok(resp) if resp.status().is_success() => {
                    last_err = None;
                    break;
                }
                Ok(resp) => {
                    let status = resp.status();
                    let msg = resp
                        .json::<ApiErrorBody>()
                        .ok()
                        .and_then(|b| b.error)
                        .unwrap_or_else(|| format!("HTTP {status}"));
                    last_err = Some(format!("Error en bloque: {msg}"));
                }
                Err(e) => {
                    last_err = Some(format!("Error de red en bloque: {e}"));
                }
            }
        }

        if let Some(err) = last_err {
            return Err(err);
        }

        offset += to_read as u64;
        let pct = ((offset as f64 / total_bytes as f64) * 90.0).round() as u8;
        on_progress(UploadProgressReport {
            percent: pct.clamp(3, 90),
            label: format!(
                "Subiendo {} / {}",
                human_bytes(offset),
                human_bytes(total_bytes)
            ),
        });
    }

    on_progress(UploadProgressReport {
        percent: 93,
        label: if opts.optimize_video {
            "Optimizando con FFmpeg en IGRIS...".to_string()
        } else {
            "Procesando miniatura y metadatos...".to_string()
        },
    });

    let complete_url = format!("{base_url}/api/admin/videos/upload/{upload_id}/complete");
    let complete_res = client
        .post(&complete_url)
        .send()
        .map_err(|e| format!("Error finalizando subida: {e}"))?;

    if !complete_res.status().is_success() {
        let status = complete_res.status();
        let detail = complete_res
            .json::<ApiErrorBody>()
            .ok()
            .and_then(|b| b.error)
            .unwrap_or_else(|| format!("Error al procesar video (HTTP {status})"));
        return Err(detail);
    }

    let mut payload: ChunkStatusPayload = complete_res
        .json()
        .map_err(|e| format!("Respuesta complete inválida: {e}"))?;

    let status_url = format!("{base_url}/api/admin/videos/upload/{upload_id}/status");
    let mut tick: u8 = 0;

    loop {
        if payload.status == "done" {
            if let Some(video) = payload.video {
                on_progress(UploadProgressReport {
                    percent: 100,
                    label: "¡Video listo!".to_string(),
                });
                let share_url = format!("{base_url}/v/{}", video.slug);
                return Ok(UploadSuccess {
                    share_url,
                    slug: video.slug,
                    kind: CaptureKind::Video,
                });
            }
        }
        if payload.status == "error" {
            return Err(payload
                .error
                .unwrap_or_else(|| "Error procesando el video en el servidor".to_string()));
        }

        if cancel_flag.load(Ordering::Relaxed) {
            return Err("Subida cancelada".to_string());
        }

        thread::sleep(Duration::from_millis(1200));
        tick = tick.saturating_add(1);
        on_progress(UploadProgressReport {
            percent: (93 + (tick / 3)).min(99),
            label: if opts.optimize_video {
                "Optimizando video con FFmpeg en IGRIS...".to_string()
            } else {
                "Finalizando video en IGRIS...".to_string()
            },
        });

        let poll_res = client
            .get(&status_url)
            .send()
            .map_err(|e| format!("Error consultando procesamiento: {e}"))?;

        if !poll_res.status().is_success() {
            return Err(format!(
                "Error consultando estado del video (HTTP {})",
                poll_res.status()
            ));
        }

        payload = poll_res
            .json()
            .map_err(|e| format!("Estado JSON inválido: {e}"))?;
    }
}

pub fn guess_mime(path: &Path, fallback: CaptureKind) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        _ => match fallback {
            CaptureKind::Screenshot => "image/png",
            CaptureKind::Video => "video/mp4",
        },
    }
}

pub fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod login_tests {
    use super::*;

    fn cfg(secret: &str) -> CompanionConfig {
        CompanionConfig {
            secret_path: secret.into(),
            username: " luz ".into(),
            password: "clave".into(),
            ..CompanionConfig::default()
        }
    }

    #[test]
    fn sin_ruta_secreta_usa_app_login_y_basta_usuario_y_contrasena() {
        let c = cfg("");
        assert!(c.is_configured());
        let (url, body) = login_request("https://igris.app", &c);
        assert_eq!(url, "https://igris.app/api/auth/app-login");
        assert_eq!(body, serde_json::json!({ "username": "luz", "password": "clave" }));
    }

    #[test]
    fn con_ruta_secreta_usa_el_login_del_studio() {
        let (url, body) = login_request("https://igris.app", &cfg("/studio/"));
        assert_eq!(url, "https://igris.app/api/auth/login");
        assert_eq!(body["secret_path"], "studio");
        assert_eq!(body["username"], "luz");
    }

    #[test]
    fn sin_usuario_o_contrasena_no_esta_configurada() {
        let mut c = cfg("");
        c.password = "  ".into();
        assert!(!c.is_configured());
        c.password = "x".into();
        c.username = String::new();
        assert!(!c.is_configured());
    }
}
