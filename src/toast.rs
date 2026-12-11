//! Avisos nativos de Windows (centro de notificaciones) para las actualizaciones.

/// Identificador con el que Windows agrupa y muestra los avisos de la app.
pub const APP_ID: &str = "IGRIS.Companion";
pub const APP_NAME: &str = "IGRIS Companion";

/// Momento de la actualización que se avisa.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateToastKind {
    Downloading,
    Updated,
}

/// Título y texto del aviso para cada momento de la actualización.
pub fn update_toast_text(kind: UpdateToastKind, version: &str) -> (String, String) {
    match kind {
        UpdateToastKind::Downloading => (
            format!("Actualizando a v{version}"),
            "Se está descargando la versión nueva. La app se reinicia sola en unos segundos."
                .to_string(),
        ),
        UpdateToastKind::Updated => (
            format!("{APP_NAME} se actualizó"),
            format!("Ya estás usando la v{version}."),
        ),
    }
}

/// Muestra el aviso de actualización sin bloquear la ventana.
pub fn show_update_toast(kind: UpdateToastKind, version: &str, icon_rgba: Vec<u8>, icon_size: u32) {
    let (title, body) = update_toast_text(kind, version);
    std::thread::spawn(move || show_toast(&title, &body, &icon_rgba, icon_size));
}

#[cfg(target_os = "windows")]
fn show_toast(title: &str, body: &str, icon_rgba: &[u8], icon_size: u32) {
    use tauri_winrt_notification::Toast;

    let icon_path = write_icon(icon_rgba, icon_size);
    register_app_id(icon_path.as_deref());
    let toast = Toast::new(APP_ID).title(title).text1(body);
    if toast.show().is_err() {
        // Si Windows no acepta el identificador propio, el aviso sale igual con el genérico.
        let _ = Toast::new(Toast::POWERSHELL_APP_ID)
            .title(title)
            .text1(body)
            .show();
    }
}

#[cfg(not(target_os = "windows"))]
fn show_toast(_title: &str, _body: &str, _icon_rgba: &[u8], _icon_size: u32) {}

/// Guarda el ícono de la app como PNG junto a la configuración para que el aviso lo muestre.
#[cfg(target_os = "windows")]
fn write_icon(rgba: &[u8], size: u32) -> Option<std::path::PathBuf> {
    let dir = crate::config::config_file_path().parent()?.to_path_buf();
    let path = dir.join("igris-icon.png");
    let img = image::RgbaImage::from_raw(size, size, rgba.to_vec())?;
    img.save(&path).ok()?;
    Some(path)
}

/// Registra el nombre y el ícono de la app para que Windows no muestre "PowerShell" como origen.
#[cfg(target_os = "windows")]
fn register_app_id(icon: Option<&std::path::Path>) {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok((key, _)) = hkcu.create_subkey(format!("Software\\Classes\\AppUserModelId\\{APP_ID}")) {
        let _ = key.set_value("DisplayName", &APP_NAME);
        if let Some(icon) = icon {
            let _ = key.set_value("IconUri", &icon.to_string_lossy().to_string());
        }
    }
}

#[cfg(test)]
mod toast_tests {
    use super::*;

    #[test]
    fn texto_mientras_descarga_y_al_terminar() {
        let (title, body) = update_toast_text(UpdateToastKind::Downloading, "1.0.9");
        assert_eq!(title, "Actualizando a v1.0.9");
        assert!(body.contains("se reinicia sola"));

        let (title, body) = update_toast_text(UpdateToastKind::Updated, "1.0.9");
        assert_eq!(title, "IGRIS Companion se actualizó");
        assert_eq!(body, "Ya estás usando la v1.0.9.");
    }
}
