#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod config;
mod recorder;
mod toast;
mod updater;
mod uploader;
mod watcher;

use arboard::Clipboard;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use recorder::{ActiveRecording, RecordTarget, RecorderEvent};
use config::{
    discover_watch_dirs, load_config, save_config, sync_windows_autostart, CompanionConfig,
};
use serde::Deserialize;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tao::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Window, WindowBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use updater::{
    cleanup_old_binary_on_startup, spawn_auto_updater, UpdateNotification, CURRENT_VERSION,
};
use uploader::{
    guess_mime, test_connection, upload_capture, UploadOptions, UploadProgressReport, UploadSuccess,
};
use watcher::{grab_current_clipboard_screenshot, spawn_capture_watchers, CaptureItem, CaptureKind};
use wry::http::{header, Request, Response, StatusCode};
use wry::WebViewBuilder;

const UI_HTML: &str = include_str!("ui.html");
const WINDOW_WIDTH: f64 = 416.0;
const WINDOW_HEIGHT: f64 = 458.0;

#[derive(Debug)]
enum AppEvent {
    CaptureDetected(CaptureItem),
    TrayEvent(TrayIconEvent),
    TrayMenu(MenuEvent),
    IpcMessage(String),
    UploadProgress(UploadProgressReport),
    UploadFinished(Result<UploadSuccess, String>),
    ConfigTested(CompanionConfig, Result<String, String>),
    UpdateStatus(UpdateNotification, bool),
    /// Paso de la animación que desliza la ventana hacia la derecha antes de esconderla.
    SlideStep(u32),
    /// Avisos de la grabación de pantalla (cuenta atrás, inicio, archivo listo).
    Recorder(RecorderEvent),
    /// Atajo global Ctrl+Alt+R: graba la ventana al frente o detiene la grabación.
    HotKey(GlobalHotKeyEvent),
}

/// Atajo para grabar o detener desde el juego, sin salir de la pantalla completa.
const RECORD_HOTKEY_LABEL: &str = "Ctrl+Alt+R";

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum IpcCommand {
    Ready,
    Drag,
    Dismiss,
    /// Esconde la ventana deslizándola hacia la derecha (cierre automático, sin cancelar nada).
    SlideHide,
    GrabClipboard,
    /// Botón GRABAR de la ventanita: abre el selector de ventana o pantalla, o detiene.
    ToggleRecording,
    CheckUpdate,
    Logout,
    CopyUrl {
        url: String,
    },
    Upload {
        title: String,
        password: String,
        optimize_video: bool,
        #[serde(default)]
        transcribe_video: bool,
    },
    SaveConfig {
        server_url: String,
        secret_path: String,
        username: String,
        password: String,
        watch_clipboard: bool,
        optimize_videos: bool,
        #[serde(default)]
        transcribe_videos: bool,
        start_with_windows: bool,
    },
}

fn main() {
    cleanup_old_binary_on_startup();

    let args: Vec<String> = std::env::args().collect();
    let launched_in_background = args.iter().any(|a| a == "--background");
    let just_updated_to: Option<String> = args
        .iter()
        .find_map(|a| a.strip_prefix("--updated-to=").map(str::to_string));
    if let Some(ver) = just_updated_to.as_deref() {
        toast::show_update_toast(toast::UpdateToastKind::Updated, ver, igris_icon_rgba(64), 64);
    }

    let initial_config = load_config();
    sync_windows_autostart(initial_config.start_with_windows);

    let active_capture: Arc<Mutex<Option<CaptureItem>>> = Arc::new(Mutex::new(None));
    let cancel_upload = Arc::new(AtomicBool::new(false));
    let is_uploading = Arc::new(AtomicBool::new(false));
    let manual_seq = Arc::new(Mutex::new(900_000_u64));

    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();

    // Conectar eventos de bandeja del sistema
    {
        let proxy = event_loop.create_proxy();
        TrayIconEvent::set_event_handler(Some(move |ev| {
            let _ = proxy.send_event(AppEvent::TrayEvent(ev));
        }));
    }
    {
        let proxy = event_loop.create_proxy();
        GlobalHotKeyEvent::set_event_handler(Some(move |ev| {
            let _ = proxy.send_event(AppEvent::HotKey(ev));
        }));
    }
    let record_hotkey = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyR);
    let hotkey_manager = GlobalHotKeyManager::new().ok();
    let hotkey_ok = hotkey_manager
        .as_ref()
        .map(|m| m.register(record_hotkey).is_ok())
        .unwrap_or(false);
    {
        let proxy = event_loop.create_proxy();
        MenuEvent::set_event_handler(Some(move |ev| {
            let _ = proxy.send_event(AppEvent::TrayMenu(ev));
        }));
    }

    // Iniciar vigilantes de Win + Shift + S (Portapapeles + Carpetas Windows 11)
    let watcher_proxy = event_loop.create_proxy();
    let watcher_ctrl = spawn_capture_watchers(initial_config.clone(), move |item| {
        let _ = watcher_proxy.send_event(AppEvent::CaptureDetected(item));
    });

    // Iniciar Auto-Updater cada 60 segundos contra charlie-schiaffino/igris-companion-releases
    let (manual_update_tx, manual_update_rx) = mpsc::channel::<()>();
    {
        let update_proxy = event_loop.create_proxy();
        let uploading_ref = Arc::clone(&is_uploading);
        spawn_auto_updater(uploading_ref, manual_update_rx, move |status, manual| {
            let _ = update_proxy.send_event(AppEvent::UpdateStatus(status, manual));
        });
    }

    // Ventana flotante estilo HUD oscuro abajo a la derecha
    let start_visible =
        just_updated_to.is_some() || !launched_in_background || !initial_config.is_configured();
    let window = WindowBuilder::new()
        .with_title("IGRIS Companion")
        .with_window_icon(build_igris_window_icon())
        .with_inner_size(LogicalSize::new(WINDOW_WIDTH, WINDOW_HEIGHT))
        .with_resizable(false)
        .with_decorations(false)
        .with_always_on_top(true)
        .with_visible(false)
        .build(&event_loop)
        .expect("No se pudo crear ventana IGRIS Companion");

    position_bottom_right(&window);

    let protocol_capture = Arc::clone(&active_capture);
    let ipc_proxy = event_loop.create_proxy();

    let webview = WebViewBuilder::new()
        .with_custom_protocol("igris".to_string(), move |_id, request| {
            serve_igris_protocol(&request, &protocol_capture)
        })
        .with_ipc_handler(move |req: Request<String>| {
            let _ = ipc_proxy.send_event(AppEvent::IpcMessage(req.body().clone()));
        })
        .with_url("igris://localhost/")
        .build(&window)
        .expect("No se pudo inicializar WebView2");

    // Construir menú de la bandeja del sistema (System Tray)
    let tray_menu = Menu::new();
    let item_open = MenuItem::new(
        format!("Abrir IGRIS Companion (v{CURRENT_VERSION})"),
        true,
        None,
    );
    let item_clip = MenuItem::new("Subir captura del portapapeles", true, None);
    let item_record = MenuItem::new(record_menu_label(false, hotkey_ok), true, None);
    let item_pause = CheckMenuItem::new("Pausar detección Win+Shift+S", true, false, None);
    let item_check_update = MenuItem::new("Buscar actualización ahora", true, None);
    let item_settings = MenuItem::new("Configuración...", true, None);
    let item_quit = MenuItem::new("Salir de IGRIS", true, None);

    let _ = tray_menu.append_items(&[
        &item_open,
        &item_record,
        &item_clip,
        &PredefinedMenuItem::separator(),
        &item_pause,
        &item_check_update,
        &item_settings,
        &PredefinedMenuItem::separator(),
        &item_quit,
    ]);

    let mut tray_icon = None;
    let mut current_cfg = initial_config;
    // Posición donde empezó el deslizamiento de salida; None si no se está deslizando.
    let mut slide_origin: Option<PhysicalPosition<i32>> = None;
    let loop_proxy = event_loop.create_proxy();
    let mut recording: Option<ActiveRecording> = None;
    let _hotkey_manager = hotkey_manager;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::NewEvents(StartCause::Init) => {
                let icon = build_igris_tray_icon();
                tray_icon = TrayIconBuilder::new()
                    .with_menu(Box::new(tray_menu.clone()))
                    .with_tooltip(format!(
                        "IGRIS Companion v{CURRENT_VERSION} · Win+Shift+S activo"
                    ))
                    .with_icon(icon)
                    .build()
                    .ok();

                if start_visible {
                    position_bottom_right(&window);
                    window.set_visible(true);
                    window.set_focus();
                }
            }

            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                cancel_upload.store(true, Ordering::Relaxed);
                window.set_visible(false);
            }

            Event::UserEvent(app_ev) => match app_ev {
                AppEvent::TrayEvent(TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }) => {
                    show_popup_window(&window);
                }
                AppEvent::TrayEvent(_) => {}

                AppEvent::TrayMenu(menu_ev) => {
                    if menu_ev.id == item_open.id() {
                        let _ =
                            webview.evaluate_script("window.igrisShowIdle && window.igrisShowIdle();");
                        show_popup_window(&window);
                    } else if menu_ev.id == item_record.id() {
                        toggle_recording(&mut recording, RecordTarget::Picker, &loop_proxy);
                    } else if menu_ev.id == item_clip.id() {
                        let next_id = {
                            let mut g = manual_seq.lock().unwrap();
                            *g += 1;
                            *g
                        };
                        if let Ok(item) = grab_current_clipboard_screenshot(next_id) {
                            present_capture(&window, &webview, &active_capture, &current_cfg, item);
                        } else {
                            show_popup_window(&window);
                        }
                    } else if menu_ev.id == item_pause.id() {
                        let now_paused = item_pause.is_checked();
                        watcher_ctrl.paused.store(now_paused, Ordering::Relaxed);
                        if let Some(tray) = tray_icon.as_ref() {
                            let tip = if now_paused {
                                format!("IGRIS Companion v{CURRENT_VERSION} · Detección en pausa")
                            } else {
                                format!("IGRIS Companion v{CURRENT_VERSION} · Win+Shift+S activo")
                            };
                            let _ = tray.set_tooltip(Some(tip));
                        }
                    } else if menu_ev.id == item_check_update.id() {
                        show_popup_window(&window);
                        show_update_banner(
                            &webview,
                            "ok",
                            "Buscando nueva versión en GitHub...",
                            false,
                            BANNER_LONG_MS,
                        );
                        let _ = manual_update_tx.send(());
                    } else if menu_ev.id == item_settings.id() {
                        hydrate_ui_config(&webview, &current_cfg, true);
                        show_popup_window(&window);
                    } else if menu_ev.id == item_quit.id() {
                        tray_icon.take();
                        *control_flow = ControlFlow::Exit;
                    }
                }

                AppEvent::HotKey(ev) => {
                    if ev.id() == record_hotkey.id() && ev.state() == HotKeyState::Pressed {
                        toggle_recording(&mut recording, RecordTarget::Foreground, &loop_proxy);
                    }
                }

                AppEvent::Recorder(rec_ev) => match rec_ev {
                    RecorderEvent::Countdown(n) => {
                        let _ = webview.evaluate_script(&format!(
                            "window.igrisRecCountdown && window.igrisRecCountdown({n}, {});",
                            serde_json::to_string(RECORD_HOTKEY_LABEL).unwrap_or_default()
                        ));
                        show_popup_without_focus(&window);
                    }
                    RecorderEvent::Started { label, fps } => {
                        window.set_visible(false);
                        item_record.set_text(record_menu_label(true, hotkey_ok));
                        if let Some(tray) = tray_icon.as_ref() {
                            let _ = tray.set_tooltip(Some(format!(
                                "IGRIS · Grabando {label} a {fps} FPS · {RECORD_HOTKEY_LABEL} para detener"
                            )));
                        }
                    }
                    RecorderEvent::Finished(result) => {
                        let secs = recording.take().map(|r| r.elapsed().as_secs()).unwrap_or(0);
                        item_record.set_text(record_menu_label(false, hotkey_ok));
                        if let Some(tray) = tray_icon.as_ref() {
                            let _ = tray.set_tooltip(Some(format!(
                                "IGRIS Companion v{CURRENT_VERSION} · Win+Shift+S activo"
                            )));
                        }
                        match result {
                            Ok(path) => {
                                let seq = {
                                    let mut g = manual_seq.lock().unwrap();
                                    *g += 1;
                                    *g
                                };
                                let item = recording_capture_item(seq, path, secs);
                                if let Ok(mut g) = active_capture.lock() {
                                    *g = Some(item.clone());
                                }
                                send_capture_to_js(
                                    &webview,
                                    &item,
                                    current_cfg.optimize_videos,
                                    current_cfg.transcribe_videos,
                                );
                                show_popup_without_focus(&window);
                                // Al cortar se sube sola, como pidió el dueño; sin sesión queda lista para subir.
                                if current_cfg.is_configured() {
                                    let _ = webview.evaluate_script(
                                        "window.igrisAutoUpload && window.igrisAutoUpload();",
                                    );
                                }
                            }
                            Err(msg) => {
                                let _ = webview.evaluate_script(
                                    "window.igrisRecCountdownEnd && window.igrisRecCountdownEnd();",
                                );
                                if msg != recorder::CANCELED {
                                    show_popup_without_focus(&window);
                                    show_update_banner(&webview, "error", &msg, false, BANNER_LONG_MS);
                                } else {
                                    window.set_visible(false);
                                }
                            }
                        }
                    }
                },

                AppEvent::CaptureDetected(item) => {
                    slide_origin = None;
                    present_capture(&window, &webview, &active_capture, &current_cfg, item);
                }

                AppEvent::SlideStep(step) => {
                    if let Some(origin) = slide_origin {
                        if step >= SLIDE_STEPS {
                            slide_origin = None;
                            window.set_visible(false);
                        } else {
                            let width = window.outer_size().width as f64;
                            let dx = slide_offset(step, width);
                            window.set_outer_position(PhysicalPosition::new(origin.x + dx, origin.y));
                        }
                    }
                }

                AppEvent::UpdateStatus(status, manual) => match status {
                    UpdateNotification::UpToDate(ver) => {
                        if manual {
                            show_update_banner(
                                &webview,
                                "ok",
                                &format!("Ya tienes la última versión (v{ver})"),
                                false,
                                BANNER_SHORT_MS,
                            );
                        }
                    }
                    UpdateNotification::Downloading(new_ver) => {
                        toast::show_update_toast(
                            toast::UpdateToastKind::Downloading,
                            &new_ver,
                            igris_icon_rgba(64),
                            64,
                        );
                        if let Some(tray) = tray_icon.as_ref() {
                            let _ = tray.set_tooltip(Some(format!(
                                "IGRIS Companion · Auto-actualizando a v{new_ver}..."
                            )));
                        }
                        show_popup_window(&window);
                        show_update_banner(
                            &webview,
                            "sync",
                            &format!("Hay una versión nueva: descargando v{new_ver}..."),
                            false,
                            BANNER_LONG_MS,
                        );
                    }
                    UpdateNotification::CheckFailed(err) => {
                        if manual {
                            show_update_banner(&webview, "error", &err, false, BANNER_LONG_MS);
                        }
                    }
                    UpdateNotification::RestartingToNewVersion => {
                        // Soltar ícono de bandeja limpio antes de salir para que la nueva versión tome su lugar
                        tray_icon.take();
                        *control_flow = ControlFlow::Exit;
                    }
                },

                AppEvent::IpcMessage(raw) => {
                    let Ok(cmd) = serde_json::from_str::<IpcCommand>(&raw) else {
                        return;
                    };
                    match cmd {
                        IpcCommand::Ready => {
                            let open_settings = !current_cfg.is_configured();
                            hydrate_ui_config(&webview, &current_cfg, open_settings);
                            if let Ok(guard) = active_capture.lock() {
                                if let Some(item) = guard.clone() {
                                    send_capture_to_js(
                                        &webview,
                                        &item,
                                        current_cfg.optimize_videos,
                                        current_cfg.transcribe_videos,
                                    );
                                }
                            }
                            if let Some(ver) = just_updated_to.as_ref() {
                                show_update_banner(
                                    &webview,
                                    "ok",
                                    &format!("Se actualizó a v{ver}. Ya estás usando la versión nueva."),
                                    current_cfg.is_configured(),
                                    BANNER_UPDATED_MS,
                                );
                            }
                        }
                        IpcCommand::Drag => {
                            let _ = window.drag_window();
                        }
                        IpcCommand::Dismiss => {
                            cancel_upload.store(true, Ordering::Relaxed);
                            window.set_visible(false);
                        }
                        IpcCommand::SlideHide => {
                            if slide_origin.is_none() && window.is_visible() {
                                slide_origin = window.outer_position().ok();
                                let proxy = loop_proxy.clone();
                                thread::spawn(move || {
                                    for step in 1..=SLIDE_STEPS {
                                        thread::sleep(Duration::from_millis(16));
                                        if proxy.send_event(AppEvent::SlideStep(step)).is_err() {
                                            break;
                                        }
                                    }
                                });
                            }
                        }
                        IpcCommand::CheckUpdate => {
                            let _ = manual_update_tx.send(());
                        }
                        IpcCommand::ToggleRecording => {
                            window.set_visible(false);
                            toggle_recording(&mut recording, RecordTarget::Picker, &loop_proxy);
                        }
                        IpcCommand::GrabClipboard => {
                            let next_id = {
                                let mut g = manual_seq.lock().unwrap();
                                *g += 1;
                                *g
                            };
                            match grab_current_clipboard_screenshot(next_id) {
                                Ok(item) => {
                                    present_capture(
                                        &window,
                                        &webview,
                                        &active_capture,
                                        &current_cfg,
                                        item,
                                    );
                                }
                                Err(err) => {
                                    show_update_banner(&webview, "error", &err, false, BANNER_LONG_MS);
                                }
                            }
                        }
                        IpcCommand::CopyUrl { url } => {
                            watcher_ctrl.mark_ignore_next_clipboard();
                            if let Ok(mut cb) = Clipboard::new() {
                                let _ = cb.set_text(url);
                            }
                        }
                        IpcCommand::Upload {
                            title,
                            password,
                            optimize_video,
                            transcribe_video,
                        } => {
                            if !current_cfg.is_configured() {
                                hydrate_ui_config(&webview, &current_cfg, true);
                                let _ = webview.evaluate_script(
                                    "window.igrisSettingsResult(false, 'Inicia sesión con tu usuario y contraseña del Vault para subir.');",
                                );
                                return;
                            }

                            let item_opt = active_capture.lock().ok().and_then(|g| g.clone());
                            let Some(item) = item_opt else {
                                return;
                            };

                            cancel_upload.store(false, Ordering::Relaxed);
                            is_uploading.store(true, Ordering::Relaxed);
                            let cancel_ref = Arc::clone(&cancel_upload);
                            let uploading_ref = Arc::clone(&is_uploading);
                            let cfg_clone = current_cfg.clone();
                            let opts = UploadOptions {
                                title,
                                password,
                                optimize_video,
                                transcribe_video,
                            };
                            let progress_proxy = loop_proxy.clone();
                            let done_proxy = loop_proxy.clone();

                            thread::spawn(move || {
                                let outcome = upload_capture(
                                    &cfg_clone,
                                    &item,
                                    &opts,
                                    &cancel_ref,
                                    move |rep| {
                                        let _ = progress_proxy
                                            .send_event(AppEvent::UploadProgress(rep));
                                    },
                                );
                                uploading_ref.store(false, Ordering::Relaxed);
                                let _ = done_proxy.send_event(AppEvent::UploadFinished(outcome));
                            });
                        }
                        IpcCommand::Logout => {
                            // Borra la sesión guardada y vuelve a la pantalla de inicio de sesión
                            let updated = current_cfg.signed_out();
                            let _ = save_config(&updated);
                            current_cfg = updated.clone();
                            if let Ok(mut g) = watcher_ctrl.config.write() {
                                *g = updated;
                            }
                            hydrate_ui_config(&webview, &current_cfg, true);
                        }
                        IpcCommand::SaveConfig {
                            server_url,
                            secret_path,
                            username,
                            password,
                            watch_clipboard,
                            optimize_videos,
                            transcribe_videos,
                            start_with_windows,
                        } => {
                            let mut updated = current_cfg.clone();
                            updated.server_url = server_url;
                            updated.secret_path = secret_path;
                            updated.username = username;
                            updated.password = password;
                            updated.watch_clipboard = watch_clipboard;
                            updated.optimize_videos = optimize_videos;
                            updated.transcribe_videos = transcribe_videos;
                            updated.start_with_windows = start_with_windows;

                            let test_proxy = loop_proxy.clone();
                            thread::spawn(move || {
                                let res = test_connection(&updated);
                                let _ = test_proxy.send_event(AppEvent::ConfigTested(updated, res));
                            });
                        }
                    }
                }

                AppEvent::UploadProgress(rep) => {
                    let label_json = serde_json::to_string(&rep.label).unwrap_or_default();
                    let _ = webview.evaluate_script(&format!(
                        "window.igrisUploadProgress && window.igrisUploadProgress({}, {});",
                        rep.percent, label_json
                    ));
                }

                AppEvent::UploadFinished(result) => match result {
                    Ok(done) => {
                        watcher_ctrl.mark_ignore_next_clipboard();
                        if let Ok(mut cb) = Clipboard::new() {
                            let _ = cb.set_text(done.share_url.clone());
                        }
                        if let Ok(mut g) = active_capture.lock() {
                            *g = None;
                        }
                        let url_json = serde_json::to_string(&done.share_url).unwrap_or_default();
                        let _ = webview.evaluate_script(&format!(
                            "window.igrisUploadSuccess && window.igrisUploadSuccess({});",
                            url_json
                        ));
                    }
                    Err(err) => {
                        if err != "Subida cancelada" {
                            let err_json = serde_json::to_string(&err).unwrap_or_default();
                            let _ = webview.evaluate_script(&format!(
                                "window.igrisUploadError && window.igrisUploadError({});",
                                err_json
                            ));
                        }
                    }
                },

                AppEvent::ConfigTested(new_cfg, result) => match result {
                    Ok(ok_msg) => {
                        let _ = save_config(&new_cfg);
                        current_cfg = new_cfg.clone();
                        if let Ok(mut g) = watcher_ctrl.config.write() {
                            *g = new_cfg;
                        }
                        hydrate_ui_config(&webview, &current_cfg, false);
                        let msg_json = serde_json::to_string(&ok_msg).unwrap_or_default();
                        let _ = webview.evaluate_script(&format!(
                            "window.igrisSettingsResult && window.igrisSettingsResult(true, {});",
                            msg_json
                        ));
                    }
                    Err(err_msg) => {
                        let msg_json = serde_json::to_string(&err_msg).unwrap_or_default();
                        let _ = webview.evaluate_script(&format!(
                            "window.igrisSettingsResult && window.igrisSettingsResult(false, {});",
                            msg_json
                        ));
                    }
                },
            },

            _ => {}
        }
    });
}

/// Cuadros de la animación de salida (unos 16 ms cada uno, ~0.26 s en total).
const SLIDE_STEPS: u32 = 16;

/// Cuánto se ha corrido la ventana hacia la derecha en el paso `step`: arranca lento y acelera,
/// como las notificaciones de Windows, hasta salir del todo (ancho + un margen).
fn slide_offset(step: u32, width: f64) -> i32 {
    let t = (step as f64 / SLIDE_STEPS as f64).clamp(0.0, 1.0);
    ((width + 24.0) * t * t * t).round() as i32
}

/// Duración de los avisos de actualización: el de "se actualizó" se queda más para que se alcance a leer.
const BANNER_SHORT_MS: u32 = 4_200;
const BANNER_LONG_MS: u32 = 8_000;
const BANNER_UPDATED_MS: u32 = 15_000;

/// Muestra el aviso de actualización en la ventana durante `duration_ms`.
fn show_update_banner(
    webview: &wry::WebView,
    kind: &str,
    text: &str,
    auto_hide_window: bool,
    duration_ms: u32,
) {
    let kind_json = serde_json::to_string(kind).unwrap_or_default();
    let text_json = serde_json::to_string(text).unwrap_or_default();
    let _ = webview.evaluate_script(&format!(
        "window.igrisShowUpdateBanner && window.igrisShowUpdateBanner({kind_json}, {text_json}, {auto_hide_window}, {duration_ms});"
    ));
}

fn present_capture(
    window: &Window,
    webview: &wry::WebView,
    active_capture: &Arc<Mutex<Option<CaptureItem>>>,
    cfg: &CompanionConfig,
    item: CaptureItem,
) {
    if let Ok(mut g) = active_capture.lock() {
        *g = Some(item.clone());
    }
    send_capture_to_js(webview, &item, cfg.optimize_videos, cfg.transcribe_videos);
    show_popup_window(window);
}

fn send_capture_to_js(
    webview: &wry::WebView,
    item: &CaptureItem,
    default_optimize: bool,
    default_transcribe: bool,
) {
    if let Ok(item_json) = serde_json::to_string(item) {
        let _ = webview.evaluate_script(&format!(
            "window.igrisShowCapture && window.igrisShowCapture({}, {}, {});",
            item_json, default_optimize, default_transcribe
        ));
    }
}

fn hydrate_ui_config(webview: &wry::WebView, cfg: &CompanionConfig, open_settings: bool) {
    let dirs: Vec<String> = discover_watch_dirs(cfg)
        .into_iter()
        .map(|p| p.display().to_string())
        .collect();
    let ver_json = serde_json::to_string(CURRENT_VERSION).unwrap_or_default();
    if let (Ok(cfg_json), Ok(dirs_json)) =
        (serde_json::to_string(cfg), serde_json::to_string(&dirs))
    {
        let _ = webview.evaluate_script(&format!(
            "window.igrisHydrateConfig && window.igrisHydrateConfig({cfg_json}, {dirs_json}, {open_settings}, {ver_json});"
        ));
    }
}

/// Texto del botón de grabar del menú de la bandeja.
fn record_menu_label(recording: bool, hotkey_ok: bool) -> String {
    match (recording, hotkey_ok) {
        (true, true) => format!("Detener grabación ({RECORD_HOTKEY_LABEL})"),
        (true, false) => "Detener grabación".to_string(),
        (false, true) => format!("Grabar pantalla o ventana... ({RECORD_HOTKEY_LABEL} graba la ventana al frente)"),
        (false, false) => "Grabar pantalla o ventana...".to_string(),
    }
}

/// Empieza a grabar o, si ya se está grabando (o en la cuenta atrás), detiene.
fn toggle_recording(
    recording: &mut Option<ActiveRecording>,
    target: RecordTarget,
    proxy: &tao::event_loop::EventLoopProxy<AppEvent>,
) {
    if let Some(active) = recording.as_ref() {
        active.stop();
        return;
    }
    let proxy = proxy.clone();
    let path = recorder::recordings_dir().join(recorder::recording_file_name_now());
    *recording = Some(recorder::start(target, path, move |ev| {
        let _ = proxy.send_event(AppEvent::Recorder(ev));
    }));
}

/// La grabación terminada, lista para el mismo flujo de subida que las capturas.
fn recording_capture_item(seq: u64, path: std::path::PathBuf, secs: u64) -> CaptureItem {
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "grabacion.mp4".to_string());
    let size_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    CaptureItem {
        seq,
        kind: CaptureKind::Video,
        path,
        filename,
        size_bytes,
        width: None,
        height: None,
        source_label: format!("Grabación de pantalla · {}", recorder::format_elapsed(secs)),
    }
}

/// Muestra la ventanita sin quitarle el foco al juego (no lo saca de pantalla completa).
fn show_popup_without_focus(window: &Window) {
    position_bottom_right(window);
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOWNOACTIVATE};
        unsafe {
            ShowWindow(window.hwnd() as _, SW_SHOWNOACTIVATE);
        }
    }
    #[cfg(not(target_os = "windows"))]
    window.set_visible(true);
    window.set_always_on_top(true);
}

fn show_popup_window(window: &Window) {
    position_bottom_right(window);
    window.set_visible(true);
    window.set_always_on_top(true);
    window.set_focus();
}

/// Posiciona la ventanita en la esquina inferior derecha sobre la barra de tareas de Windows 11.
fn position_bottom_right(window: &Window) {
    let Some(monitor) = window.current_monitor().or_else(|| window.primary_monitor()) else {
        window.set_outer_position(LogicalPosition::new(40.0, 40.0));
        return;
    };

    let scale = monitor.scale_factor();
    let mon_size = monitor.size();
    let mon_pos = monitor.position();

    // Área útil del monitor (sin la barra de tareas, esté donde esté). Si Windows no la da,
    // se usa el monitor completo dejando espacio para una barra abajo.
    let work = monitor_work_area(window).unwrap_or(WorkArea {
        left: mon_pos.x,
        top: mon_pos.y,
        right: mon_pos.x + mon_size.width as i32,
        bottom: mon_pos.y + mon_size.height as i32 - (48.0 * scale).round() as i32,
    });

    let outer = window.outer_size();
    let win_w = (outer.width as i32).max((WINDOW_WIDTH * scale).round() as i32);
    let win_h = (outer.height as i32).max((WINDOW_HEIGHT * scale).round() as i32);
    let margin = (14.0 * scale).round() as i32;

    let (x, y) = bottom_right_in(work, win_w, win_h, margin);
    window.set_outer_position(PhysicalPosition::new(x, y));
}

/// Rectángulo en píxeles físicos (izquierda, arriba, derecha, abajo).
#[derive(Debug, Clone, Copy, PartialEq)]
struct WorkArea {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

/// Esquina inferior derecha del área útil, separada `margin` del borde y de la barra de tareas.
/// Si la ventana no cabe, se pega arriba a la izquierda del área en vez de salirse de ella.
fn bottom_right_in(work: WorkArea, win_w: i32, win_h: i32, margin: i32) -> (i32, i32) {
    let x = (work.right - win_w - margin).max(work.left);
    let y = (work.bottom - win_h - margin).max(work.top);
    (x, y)
}

#[cfg(target_os = "windows")]
fn monitor_work_area(window: &Window) -> Option<WorkArea> {
    use tao::platform::windows::WindowExtWindows;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    let hwnd = window.hwnd() as windows_sys::Win32::Foundation::HWND;
    // SAFETY: hwnd es la ventana viva de tao; MONITORINFO se inicializa con su tamaño.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return None;
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        let r = info.rcWork;
        Some(WorkArea { left: r.left, top: r.top, right: r.right, bottom: r.bottom })
    }
}

#[cfg(not(target_os = "windows"))]
fn monitor_work_area(_window: &Window) -> Option<WorkArea> {
    None
}

#[cfg(test)]
mod position_tests {
    use super::*;

    #[test]
    fn queda_arriba_de_la_barra_de_tareas() {
        // Pantalla 2560x1440 con barra de 72 px abajo: el área útil termina en 1368.
        let work = WorkArea { left: 0, top: 0, right: 2560, bottom: 1368 };
        let (x, y) = bottom_right_in(work, 624, 687, 21);
        assert_eq!((x, y), (2560 - 624 - 21, 1368 - 687 - 21));
        assert!(y + 687 <= 1368);
    }

    #[test]
    fn respeta_barra_a_la_derecha_y_segundo_monitor() {
        let work = WorkArea { left: 1920, top: 0, right: 3792, bottom: 1080 };
        let (x, _) = bottom_right_in(work, 416, 458, 14);
        assert_eq!(x, 3792 - 416 - 14);
    }

    #[test]
    fn si_no_cabe_no_se_sale_del_area() {
        let work = WorkArea { left: 0, top: 0, right: 800, bottom: 400 };
        assert_eq!(bottom_right_in(work, 900, 500, 10), (0, 0));
    }
}

/// Sirve la interfaz HTML embebida y el streaming con soporte HTTP Range para previsualizar fotos y videos MP4.
fn serve_igris_protocol(
    request: &Request<Vec<u8>>,
    active_capture: &Arc<Mutex<Option<CaptureItem>>>,
) -> Response<std::borrow::Cow<'static, [u8]>> {
    let path = request.uri().path();

    if path == "/" || path == "/index.html" {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(std::borrow::Cow::Borrowed(UI_HTML.as_bytes()))
            .unwrap();
    }

    if path == "/media" {
        let item_opt = active_capture.lock().ok().and_then(|g| g.clone());
        let Some(item) = item_opt else {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(std::borrow::Cow::Borrowed(&b"No active capture"[..]))
                .unwrap();
        };

        let Ok(mut file) = File::open(&item.path) else {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(std::borrow::Cow::Borrowed(&b"File missing"[..]))
                .unwrap();
        };

        let Ok(meta) = file.metadata() else {
            return Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(std::borrow::Cow::Borrowed(&b"Metadata error"[..]))
                .unwrap();
        };

        let total_len = meta.len();
        let mime = guess_mime(&item.path, item.kind);

        if let Some(range_val) = request.headers().get(header::RANGE) {
            if let Ok(range_str) = range_val.to_str() {
                if let Some((start, end)) = parse_byte_range(range_str, total_len) {
                    let chunk_len = (end - start + 1) as usize;
                    let mut buf = vec![0u8; chunk_len];
                    if file.seek(SeekFrom::Start(start)).is_ok()
                        && file.read_exact(&mut buf).is_ok()
                    {
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::CONTENT_TYPE, mime)
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(
                                header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total_len}"),
                            )
                            .header(header::CONTENT_LENGTH, chunk_len.to_string())
                            .body(std::borrow::Cow::Owned(buf))
                            .unwrap();
                    }
                }
            }
        }

        let to_read = (total_len as usize).min(32 * 1024 * 1024);
        let mut buf = vec![0u8; to_read];
        let _ = file.read(&mut buf);

        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::CONTENT_LENGTH, to_read.to_string())
            .body(std::borrow::Cow::Owned(buf))
            .unwrap();
    }

    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(std::borrow::Cow::Borrowed(&b"Not Found"[..]))
        .unwrap()
}

fn parse_byte_range(header_val: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let raw = header_val.strip_prefix("bytes=")?;
    let first_range = raw.split(',').next()?.trim();
    let (start_s, end_s) = first_range.split_once('-')?;

    let start: u64 = start_s.parse().ok()?;
    if start >= total_len {
        return None;
    }

    let max_chunk: u64 = 2 * 1024 * 1024;
    let requested_end = if end_s.is_empty() {
        (start + max_chunk - 1).min(total_len - 1)
    } else {
        end_s.parse::<u64>().ok()?.min(total_len - 1)
    };

    if requested_end < start {
        return None;
    }
    Some((start, requested_end.min(start + max_chunk - 1)))
}

fn build_igris_tray_icon() -> Icon {
    Icon::from_rgba(igris_icon_rgba(32), 32, 32).expect("Icono RGBA válido")
}

/// Icono de la ventana (barra de tareas y Alt+Tab): el mismo emblema, más grande para que se vea nítido.
fn build_igris_window_icon() -> Option<tao::window::Icon> {
    tao::window::Icon::from_rgba(igris_icon_rgba(64), 64, 64).ok()
}

/// Dibuja el emblema IGRIS (círculo oscuro, aro verde a morado y centro verde) en RGBA.
/// Las medidas están pensadas para 32 px y se escalan al tamaño pedido.
fn igris_icon_rgba(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let scale = size as f32 / 32.0;
    let center = (size as f32 - 1.0) / 2.0;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt() / scale;
            let idx = ((y * size + x) * 4) as usize;

            if dist <= 14.2 {
                rgba[idx] = 10;
                rgba[idx + 1] = 15;
                rgba[idx + 2] = 24;
                rgba[idx + 3] = 255;

                if (10.6..=13.5).contains(&dist) {
                    let mix = ((x as f32) / (size as f32 - 1.0)).clamp(0.0, 1.0);
                    rgba[idx] = (16.0 * (1.0 - mix) + 99.0 * mix) as u8;
                    rgba[idx + 1] = (185.0 * (1.0 - mix) + 102.0 * mix) as u8;
                    rgba[idx + 2] = (129.0 * (1.0 - mix) + 241.0 * mix) as u8;
                }

                if dist <= 5.4 {
                    rgba[idx] = 16;
                    rgba[idx + 1] = 215;
                    rgba[idx + 2] = 150;
                }
            }
        }
    }

    rgba
}

#[cfg(test)]
mod icon_tests {
    use super::igris_icon_rgba;

    fn px(rgba: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
    }

    #[test]
    fn emblema_tiene_centro_verde_fondo_oscuro_y_esquinas_transparentes() {
        for size in [32u32, 64] {
            let rgba = igris_icon_rgba(size);
            assert_eq!(rgba.len(), (size * size * 4) as usize);
            let c = size / 2;
            assert_eq!(px(&rgba, size, c, c), [16, 215, 150, 255], "centro a {size}px");
            assert_eq!(px(&rgba, size, 0, 0)[3], 0, "esquina transparente a {size}px");
            // Entre el centro y el aro queda el fondo oscuro.
            let dark = c + (8 * size / 32);
            assert_eq!(px(&rgba, size, dark, c), [10, 15, 24, 255], "fondo a {size}px");
        }
    }

    #[test]
    fn el_aro_va_de_verde_a_morado() {
        let size = 64;
        let rgba = igris_icon_rgba(size);
        let c = size / 2;
        let left = px(&rgba, size, c - 24, c);
        let right = px(&rgba, size, c + 24, c);
        assert!(left[1] > left[2], "lado izquierdo verdoso: {left:?}");
        assert!(right[2] > right[1], "lado derecho morado: {right:?}");
    }
}

#[cfg(test)]
mod slide_tests {
    use super::*;

    #[test]
    fn el_deslizamiento_arranca_lento_y_termina_fuera_de_pantalla() {
        assert_eq!(slide_offset(0, 400.0), 0);
        let mitad = slide_offset(SLIDE_STEPS / 2, 400.0);
        assert!(mitad > 0 && mitad < 424 / 4, "a la mitad apenas se ha movido: {mitad}");
        assert_eq!(slide_offset(SLIDE_STEPS, 400.0), 424);
        assert_eq!(slide_offset(SLIDE_STEPS + 5, 400.0), 424);
    }
}
