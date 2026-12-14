//! Grabación de pantalla nativa con Windows Graphics Capture: graba la ventana del juego o una
//! pantalla a los FPS que de verdad entrega el juego (sin el tope de 60 del navegador), codifica
//! en H.264 por GPU con Media Foundation y mezcla el audio del sistema (WASAPI loopback) en AAC.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Segundos de cuenta atrás antes de empezar a grabar.
pub const COUNTDOWN_SECS: u32 = 3;
/// FPS nominales del archivo si no se puede leer la frecuencia del monitor.
pub const FALLBACK_FPS: u32 = 60;
/// Tope de FPS: más allá de esto los codificadores por hardware no siguen el ritmo.
pub const MAX_FPS: u32 = 240;
const AUDIO_TICK: Duration = Duration::from_millis(20);
/// Resultado cuando el usuario cancela (selector cerrado o detenido en la cuenta atrás): no es un error.
pub const CANCELED: &str = "Grabación cancelada.";

/// Qué grabar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordTarget {
    /// Abre el selector de Windows para elegir una ventana o una pantalla.
    Picker,
    /// La ventana que está al frente (el juego); si no hay ninguna, la pantalla bajo el ratón.
    Foreground,
}

/// Avisos que la grabación manda al hilo principal.
#[derive(Debug)]
pub enum RecorderEvent {
    Countdown(u32),
    Started { label: String, fps: u32 },
    Finished(Result<PathBuf, String>),
}

/// Bitrate en bits por segundo según la resolución y los FPS: alto para que el juego se vea
/// nítido en movimiento; el servidor optimiza el archivo después.
pub fn recording_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    let pixels_per_sec = width as u64 * height as u64 * fps.max(1) as u64;
    let bits = pixels_per_sec / 8; // ~0.125 bits por pixel
    bits.clamp(8_000_000, 80_000_000) as u32
}

/// H.264 exige ancho y alto pares: redondea hacia arriba.
pub fn even(n: u32) -> u32 {
    (n.max(2) + 1) & !1
}

/// FPS nominales del archivo: los del monitor, sin pasar del tope.
pub fn target_fps(refresh_rate: Option<u32>) -> u32 {
    match refresh_rate {
        Some(hz) if hz >= 24 => hz.min(MAX_FPS),
        _ => FALLBACK_FPS,
    }
}

/// Nombre del archivo, con la fecha y hora local que da el llamador.
pub fn recording_file_name(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> String {
    format!("Grabacion {year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}.mp4")
}

/// Nombre del archivo con la hora local de esta computadora.
pub fn recording_file_name_now() -> String {
    let (y, mo, d, h, mi, s) = platform::local_time();
    recording_file_name(y, mo, d, h, mi, s)
}

/// `mm:ss`, o `h:mm:ss` desde la primera hora.
pub fn format_elapsed(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Pasa muestras intercaladas de cualquier cantidad de canales a PCM de 16 bits estéreo
/// (little endian), que es lo que espera el codificador.
pub fn to_stereo_i16(samples: &[f32], channels: usize) -> Vec<u8> {
    let channels = channels.max(1);
    let mut out = Vec::with_capacity(samples.len() / channels * 4);
    for frame in samples.chunks_exact(channels) {
        let (l, r) = if channels == 1 { (frame[0], frame[0]) } else { (frame[0], frame[1]) };
        for v in [l, r] {
            let s = (v.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
    out
}

/// Cuadros de silencio que hay que rellenar para que el audio no se atrase respecto al video:
/// WASAPI loopback no entrega nada mientras no suena nada.
pub fn silence_frames(elapsed: Duration, sent_frames: u64, sample_rate: u32) -> u64 {
    let expected = (elapsed.as_secs_f64() * sample_rate as f64) as u64;
    let slack = sample_rate as u64 / 10; // 100 ms de margen antes de rellenar
    if expected > sent_frames + slack {
        expected - sent_frames
    } else {
        0
    }
}

/// Carpeta donde se guardan las grabaciones (fuera de las carpetas que vigila la app).
pub fn recordings_dir() -> PathBuf {
    dirs::video_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("IGRIS Grabaciones")
}

/// Grabación en curso: se detiene con `stop`, y el resultado llega como `RecorderEvent::Finished`.
pub struct ActiveRecording {
    stop: Arc<AtomicBool>,
    thread_id: Arc<AtomicU32>,
    pub started: Instant,
}

impl ActiveRecording {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        platform::quit_thread(self.thread_id.load(Ordering::SeqCst));
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Empieza una grabación en su propio hilo: selector (si aplica), cuenta atrás y captura.
pub fn start<F>(target: RecordTarget, out_path: PathBuf, notify: F) -> ActiveRecording
where
    F: Fn(RecorderEvent) + Send + Sync + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let thread_id = Arc::new(AtomicU32::new(0));
    let rec = ActiveRecording { stop: Arc::clone(&stop), thread_id: Arc::clone(&thread_id), started: Instant::now() };
    thread::spawn(move || {
        let result = platform::run(target, &out_path, &stop, &thread_id, &notify);
        notify(RecorderEvent::Finished(result.map(|_| out_path)));
    });
    rec
}

fn wait_countdown<F: Fn(RecorderEvent)>(stop: &AtomicBool, notify: &F) -> bool {
    for n in (1..=COUNTDOWN_SECS).rev() {
        notify(RecorderEvent::Countdown(n));
        for _ in 0..10 {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    !stop.load(Ordering::SeqCst)
}

/// Audio pendiente de mandar al codificador, compartido entre el callback de WASAPI y el hilo
/// que alimenta al codificador.
type AudioQueue = Arc<Mutex<VecDeque<u8>>>;

fn take_queue(queue: &AudioQueue) -> Vec<u8> {
    queue.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default()
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("No se pudo crear la carpeta de grabaciones: {e}"))?;
    }
    Ok(())
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
    use windows_capture::encoder::{
        AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder, VideoSettingsSubType,
    };
    use windows_capture::frame::Frame;
    use windows_capture::graphics_capture_api::InternalCaptureControl;
    use windows_capture::graphics_capture_picker::GraphicsCapturePicker;
    use windows_capture::monitor::Monitor;
    use windows_capture::settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, GraphicsCaptureItemType,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    };
    use windows_capture::window::Window;
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, PostThreadMessageW, WM_QUIT};

    type SharedEncoder = Arc<Mutex<Option<VideoEncoder>>>;

    pub fn local_time() -> (i32, u32, u32, u32, u32, u32) {
        let mut t: windows_sys::Win32::Foundation::SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
        (t.wYear as i32, t.wMonth as u32, t.wDay as u32, t.wHour as u32, t.wMinute as u32, t.wSecond as u32)
    }

    pub fn quit_thread(thread_id: u32) {
        if thread_id != 0 {
            unsafe {
                PostThreadMessageW(thread_id, WM_QUIT, 0, 0);
            }
        }
    }

    struct Flags {
        encoder: SharedEncoder,
        path: PathBuf,
        fps: u32,
        audio: Option<(u32, AudioQueue)>,
        audio_started: Arc<Mutex<Option<Instant>>>,
        stop: Arc<AtomicBool>,
        thread_id: u32,
    }

    struct Recorder {
        flags: Flags,
    }

    impl GraphicsCaptureApiHandler for Recorder {
        type Flags = Flags;
        type Error = String;

        fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
            Ok(Self { flags: ctx.flags })
        }

        fn on_frame_arrived(&mut self, frame: &mut Frame, control: InternalCaptureControl) -> Result<(), String> {
            if self.flags.stop.load(Ordering::SeqCst) {
                control.stop();
                return Ok(());
            }
            let mut guard = self.flags.encoder.lock().map_err(|_| "codificador bloqueado".to_string())?;
            if guard.is_none() {
                // El tamaño real llega con el primer cuadro: ahí se crea el codificador.
                let (w, h) = (even(frame.width()), even(frame.height()));
                let video = VideoSettingsBuilder::new(w, h)
                    .sub_type(VideoSettingsSubType::H264)
                    .frame_rate(self.flags.fps)
                    .bitrate(recording_bitrate(w, h, self.flags.fps));
                let audio = match &self.flags.audio {
                    Some((rate, _)) => AudioSettingsBuilder::new()
                        .sample_rate(*rate)
                        .channel_count(2)
                        .bit_per_sample(16)
                        .bitrate(192_000),
                    None => AudioSettingsBuilder::new().disabled(true),
                };
                let encoder = VideoEncoder::new(video, audio, ContainerSettingsBuilder::new(), &self.flags.path)
                    .map_err(|e| format!("No se pudo iniciar el codificador de video: {e}"))?;
                *guard = Some(encoder);
                if let Ok(mut started) = self.flags.audio_started.lock() {
                    *started = Some(Instant::now());
                }
            }
            if let Some(encoder) = guard.as_mut() {
                encoder.send_frame(frame).map_err(|e| format!("Falló la codificación: {e}"))?;
            }
            Ok(())
        }

        fn on_closed(&mut self) -> Result<(), String> {
            // La ventana (el juego) se cerró: termina la grabación con lo que haya.
            self.flags.stop.store(true, Ordering::SeqCst);
            quit_thread(self.flags.thread_id);
            Ok(())
        }
    }

    fn monitor_under_cursor() -> Result<Monitor, String> {
        let mut pt = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut pt);
            let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            if hmon.is_null() {
                return Monitor::primary().map_err(|e| e.to_string());
            }
            Ok(Monitor::from_raw_hmonitor(hmon))
        }
    }

    /// Elige qué capturar y devuelve el item, una etiqueta y los FPS del monitor.
    fn resolve_target(target: RecordTarget) -> Result<(GraphicsCaptureItemType, String, Option<u32>), String> {
        match target {
            RecordTarget::Picker => {
                let picked = GraphicsCapturePicker::pick_item()
                    .map_err(|_| CANCELED.to_string())?
                    .ok_or_else(|| CANCELED.to_string())?;
                let item: GraphicsCaptureItemType =
                    picked.try_into().map_err(|_| "No se pudo usar lo que elegiste.".to_string())?;
                let hz = monitor_under_cursor().ok().and_then(|m| m.refresh_rate().ok());
                Ok((item, "Selección".to_string(), hz))
            }
            RecordTarget::Foreground => {
                let own_pid = std::process::id();
                let window = Window::foreground().ok().filter(|w| {
                    w.is_valid()
                        && w.process_id().map(|pid| pid != own_pid).unwrap_or(false)
                        && w.title().map(|t| !t.trim().is_empty()).unwrap_or(false)
                });
                if let Some(window) = window {
                    let label = window.title().unwrap_or_default();
                    let hz = window.monitor().and_then(|m| m.refresh_rate().ok());
                    let item: GraphicsCaptureItemType = window.try_into().map_err(|e| format!("{e}"))?;
                    Ok((item, label, hz))
                } else {
                    let monitor = monitor_under_cursor()?;
                    let hz = monitor.refresh_rate().ok();
                    let item: GraphicsCaptureItemType = monitor.try_into().map_err(|e| format!("{e}"))?;
                    Ok((item, "Pantalla".to_string(), hz))
                }
            }
        }
    }

    /// Abre el audio del sistema (lo que suena por las bocinas o audífonos) en modo loopback.
    fn open_loopback(queue: AudioQueue) -> Option<(cpal::Stream, u32)> {
        let device = cpal::default_host().default_output_device()?;
        let supported = device.default_output_config().ok()?;
        let config = supported.config();
        let channels = config.channels as usize;
        let rate = config.sample_rate;
        let err = |_e| {};
        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => {
                let q = Arc::clone(&queue);
                device.build_input_stream::<f32, _, _>(
                    config,
                    move |data, _| {
                        if let Ok(mut q) = q.lock() {
                            q.extend(to_stereo_i16(data, channels));
                        }
                    },
                    err,
                    None,
                )
            }
            cpal::SampleFormat::I16 => {
                let q = Arc::clone(&queue);
                device.build_input_stream::<i16, _, _>(
                    config,
                    move |data, _| {
                        let f: Vec<f32> = data.iter().map(|s| *s as f32 / i16::MAX as f32).collect();
                        if let Ok(mut q) = q.lock() {
                            q.extend(to_stereo_i16(&f, channels));
                        }
                    },
                    err,
                    None,
                )
            }
            _ => return None,
        }
        .ok()?;
        stream.play().ok()?;
        Some((stream, rate))
    }

    /// Manda el audio acumulado al codificador cada 20 ms y rellena con silencio cuando no suena nada.
    fn pump_audio(
        encoder: SharedEncoder,
        queue: AudioQueue,
        rate: u32,
        started: Arc<Mutex<Option<Instant>>>,
        done: Arc<AtomicBool>,
    ) {
        let mut sent: u64 = 0;
        while !done.load(Ordering::SeqCst) {
            thread::sleep(AUDIO_TICK);
            let Some(t0) = started.lock().ok().and_then(|g| *g) else {
                take_queue(&queue); // sin video todavía: el audio previo se descarta
                continue;
            };
            let mut data = take_queue(&queue);
            let have = sent + data.len() as u64 / 4;
            let pad = silence_frames(t0.elapsed(), have, rate);
            data.resize(data.len() + pad as usize * 4, 0);
            if data.is_empty() {
                continue;
            }
            let Ok(mut guard) = encoder.lock() else { break };
            if let Some(enc) = guard.as_mut() {
                if enc.send_audio_buffer(&data, 0).is_err() {
                    break;
                }
                sent += data.len() as u64 / 4;
            }
        }
    }

    pub fn run<F: Fn(RecorderEvent)>(
        target: RecordTarget,
        out_path: &Path,
        stop: &Arc<AtomicBool>,
        thread_id: &Arc<AtomicU32>,
        notify: &F,
    ) -> Result<(), String> {
        let tid = unsafe { GetCurrentThreadId() };
        thread_id.store(tid, Ordering::SeqCst);
        ensure_parent(out_path)?;

        let (item, label, hz) = resolve_target(target)?;
        if !wait_countdown(stop, notify) {
            return Err(CANCELED.to_string());
        }
        let fps = target_fps(hz);

        let encoder: SharedEncoder = Arc::new(Mutex::new(None));
        let audio_started = Arc::new(Mutex::new(None));
        let queue: AudioQueue = Arc::new(Mutex::new(VecDeque::new()));
        // El audio va en su propio hilo: WASAPI inicializa COM de una forma que choca con WinRT
        // (la captura de video necesita este hilo en modo multihilo).
        let pump_done = Arc::new(AtomicBool::new(false));
        let (rate_tx, rate_rx) = std::sync::mpsc::channel();
        let pump = {
            let (enc, q, st, done) =
                (Arc::clone(&encoder), Arc::clone(&queue), Arc::clone(&audio_started), Arc::clone(&pump_done));
            thread::spawn(move || {
                let loopback = open_loopback(Arc::clone(&q));
                let rate = loopback.as_ref().map(|(_, r)| *r);
                let _ = rate_tx.send(rate);
                if let Some(rate) = rate {
                    pump_audio(enc, q, rate, st, done);
                }
                drop(loopback);
            })
        };
        let audio_rate: Option<u32> = rate_rx.recv().ok().flatten();

        notify(RecorderEvent::Started { label, fps });
        let flags = Flags {
            encoder: Arc::clone(&encoder),
            path: out_path.to_path_buf(),
            fps,
            audio: audio_rate.map(|rate| (rate, Arc::clone(&queue))),
            audio_started,
            stop: Arc::clone(stop),
            thread_id: tid,
        };
        // Sin intervalo mínimo entre cuadros para no topar en 60 FPS, y sin el borde amarillo.
        let settings = Settings::new(
            item,
            CursorCaptureSettings::Default,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(Duration::from_millis(1)),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            flags,
        );
        let captured = Recorder::start(settings).map_err(|e| format!("No se pudo capturar: {e}"));

        pump_done.store(true, Ordering::SeqCst);
        let _ = pump.join();
        let encoder = encoder.lock().ok().and_then(|mut g| g.take());
        match encoder {
            Some(enc) => enc.finish().map_err(|e| format!("No se pudo cerrar el archivo: {e}"))?,
            None => {
                captured?;
                return Err("No llegó ningún cuadro para grabar.".to_string());
            }
        }
        Ok(())
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use super::*;

    pub fn quit_thread(_thread_id: u32) {}

    pub fn local_time() -> (i32, u32, u32, u32, u32, u32) {
        (1970, 1, 1, 0, 0, 0)
    }

    pub fn run<F: Fn(RecorderEvent)>(
        _target: RecordTarget,
        _out_path: &Path,
        _stop: &Arc<AtomicBool>,
        _thread_id: &Arc<AtomicU32>,
        _notify: &F,
    ) -> Result<(), String> {
        Err("La grabación de pantalla solo está disponible en Windows.".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_sube_con_resolucion_y_fps_dentro_de_los_limites() {
        assert_eq!(recording_bitrate(1280, 720, 30), 8_000_000);
        let fhd144 = recording_bitrate(1920, 1080, 144);
        assert!(fhd144 > recording_bitrate(1920, 1080, 60));
        assert_eq!(fhd144, 1920 * 1080 * 144 / 8);
        assert_eq!(recording_bitrate(3840, 2160, 240), 80_000_000);
        assert_eq!(recording_bitrate(1920, 1080, 0), 8_000_000);
    }

    #[test]
    fn dimensiones_pares_para_h264() {
        assert_eq!(even(1920), 1920);
        assert_eq!(even(1365), 1366);
        assert_eq!(even(0), 2);
        assert_eq!(even(1), 2);
    }

    #[test]
    fn fps_del_monitor_con_tope_y_respaldo() {
        assert_eq!(target_fps(Some(144)), 144);
        assert_eq!(target_fps(Some(360)), MAX_FPS);
        assert_eq!(target_fps(Some(1)), FALLBACK_FPS);
        assert_eq!(target_fps(None), FALLBACK_FPS);
    }

    #[test]
    fn nombre_y_tiempo_legibles() {
        assert_eq!(recording_file_name(2026, 12, 4, 9, 5, 7), "Grabacion 2026-12-04 09-05-07.mp4");
        let now = recording_file_name_now();
        assert!(now.starts_with("Grabacion ") && now.ends_with(".mp4") && now.len() == "Grabacion 2026-12-04 09-05-07.mp4".len());
        assert_eq!(format_elapsed(0), "00:00");
        assert_eq!(format_elapsed(75), "01:15");
        assert_eq!(format_elapsed(3725), "1:02:05");
    }

    #[test]
    fn audio_a_estereo_de_16_bits() {
        // Mono se duplica en los dos canales.
        assert_eq!(to_stereo_i16(&[1.0], 1), [0xff, 0x7f, 0xff, 0x7f]);
        // Estéreo pasa tal cual y se recorta fuera de [-1, 1].
        assert_eq!(to_stereo_i16(&[0.0, -2.0], 2), [0, 0, 0x01, 0x80]);
        // 5.1 se queda con los canales frontal izquierdo y derecho.
        let six = [0.5, -0.5, 0.9, 0.9, 0.9, 0.9];
        let out = to_stereo_i16(&six, 6);
        assert_eq!(out.len(), 4);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), (0.5 * i16::MAX as f32) as i16);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), (-0.5 * i16::MAX as f32) as i16);
        // Un cuadro incompleto se ignora.
        assert!(to_stereo_i16(&[0.1], 2).is_empty());
    }

    #[test]
    fn silencio_solo_cuando_el_audio_se_atrasa() {
        let rate = 48_000;
        // Al día o con menos de 100 ms de atraso: nada.
        assert_eq!(silence_frames(Duration::from_secs(1), 48_000, rate), 0);
        assert_eq!(silence_frames(Duration::from_secs(1), 44_000, rate), 0);
        // Un segundo sin audio: rellena el segundo entero.
        assert_eq!(silence_frames(Duration::from_secs(1), 0, rate), 48_000);
        // Adelantado: nada.
        assert_eq!(silence_frames(Duration::from_millis(500), 48_000, rate), 0);
    }

    #[test]
    fn cola_de_audio_se_vacia_al_leerla() {
        let q: AudioQueue = Arc::new(Mutex::new(VecDeque::from(vec![1, 2, 3])));
        assert_eq!(take_queue(&q), vec![1, 2, 3]);
        assert!(take_queue(&q).is_empty());
    }

    #[test]
    fn cuenta_atras_avisa_y_se_puede_cancelar() {
        let seen = Mutex::new(Vec::new());
        let stop = AtomicBool::new(true);
        let ok = wait_countdown(&stop, &|ev| {
            if let RecorderEvent::Countdown(n) = ev {
                seen.lock().unwrap().push(n);
            }
        });
        assert!(!ok);
        assert_eq!(*seen.lock().unwrap(), vec![COUNTDOWN_SECS]);
    }

    #[test]
    fn carpeta_de_grabaciones_y_padres() {
        assert!(recordings_dir().ends_with("IGRIS Grabaciones"));
        let base = std::env::temp_dir().join(format!("igris-rec-test-{}", std::process::id()));
        let file = base.join("a").join("b.mp4");
        ensure_parent(&file).unwrap();
        assert!(base.join("a").is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }
}
