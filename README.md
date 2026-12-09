# IGRIS Windows Companion (`Win + Shift + S` + Auto-Updater)

Aplicación nativa ligera en segundo plano para **Windows 11** que detecta automáticamente tus capturas de pantalla y grabaciones de video hechas con **`Win + Shift + S`** (Herramienta Recortes), despliega una ventanita flotante abajo a la derecha preguntándote si quieres subirlas a tu bóveda **IGRIS**, y **se auto-actualiza sola en caliente** cada vez que subes cambios a GitHub.

## Descargar `igris-companion.exe` (Última versión auto-actualizable)
👉 **[Descargar `igris-companion.exe` desde Releases](https://github.com/charlie-schiaffino/igris-companion-releases/releases/latest)**

1. Descarga **`igris-companion.exe`** y guárdalo en una carpeta fija (por ejemplo `Documentos\IGRIS\igris-companion.exe`).
2. Ábrelo con doble clic *(si Windows SmartScreen pregunta por ser un binario propio sin certificado EV, pulsa **Más información → Ejecutar de todas formas**)*.
3. En la pantalla de configuración inicial escribe una sola vez tu dominio (`https://igris.app`), tu ruta secreta, usuario y contraseña, y pulsa **Guardar y probar**.
4. ¡Listo! Quedará viviendo junto al reloj de Windows esperando tus `Win + Shift + S` y auto-actualizándose solo cuando subas mejoras al repositorio.

---

## ¿Cómo funciona el Auto-Updater?
1. Cuando haces `git push` a `windows-companion/` en tu repositorio principal privado (`vault-media-hosting`), GitHub Actions sincroniza automáticamente el código del companion vía SSH Deploy Key hacia el repositorio tracker **`charlie-schiaffino/igris-companion-releases`**.
2. `igris-companion-releases` compila en Windows una nueva versión incremental (`v1.0.<N>`), calcula su hash **`SHA-256`** y publica `igris-companion.exe` + `latest.json`.
3. Si tienes `igris-companion.exe` abierto en Windows, detecta la nueva versión en menos de **60 segundos** (o al instante con el botón **↻ Buscar actualización**), espera si hay alguna subida de video en curso, verifica el checksum `SHA-256`, reemplaza su propio `.exe` en caliente y se reinicia mostrando **`✨ IGRIS Companion auto-actualizado a v1.0.<N>`** conservando toda tu configuración en `%APPDATA%\IgrisCompanion\config.json`.
