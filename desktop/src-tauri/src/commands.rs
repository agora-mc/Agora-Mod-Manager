use crate::error::LauncherResult;
use crate::state::LauncherState;
use tauri::Manager;

/// Bring the launcher window back to the foreground.
///
/// Used by the GitHub device flow: the browser takes focus while the user
/// authorizes, and Agora takes it back once the token lands so the next step
/// is where the user is already looking. Window focus is an OS mechanism, so
/// it lives in the adapter rather than in `agora-core`.
///
/// Best-effort: a compositor may refuse the request, and a missing window is
/// not an error worth surfacing mid-sign-in.
#[tauri::command]
pub async fn focus_main_window(app: tauri::AppHandle) -> LauncherResult<()> {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    Ok(())
}

/// Open a native file picker and return the chosen file path, or `None` if cancelled.
#[tauri::command]
pub async fn pick_open_file(
    _app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    title: String,
    extensions: Vec<String>,
) -> LauncherResult<Option<String>> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title(&title);
    if !extensions.is_empty() {
        let exts: Vec<&str> = extensions.iter().map(|s| s.as_str()).collect();
        dialog = dialog.add_filter("Allowed", &exts);
    }
    let picked = dialog.pick_file().await;
    Ok(picked.map(|h| h.path().to_string_lossy().to_string()))
}

/// Open a native file picker for several files and return the chosen paths, or an empty list if
/// cancelled.
///
/// The single-file picker returns one path, so importing a folder of archives into an instance
/// needs a command of its own rather than a flag that would change its return type under the
/// callers it already has.
#[tauri::command]
pub async fn pick_open_files(
    title: String,
    extensions: Vec<String>,
) -> LauncherResult<Vec<String>> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title(&title);
    if !extensions.is_empty() {
        let exts: Vec<&str> = extensions.iter().map(|s| s.as_str()).collect();
        dialog = dialog.add_filter("Allowed", &exts);
    }
    let picked = dialog.pick_files().await.unwrap_or_default();
    Ok(picked
        .into_iter()
        .map(|handle| handle.path().to_string_lossy().to_string())
        .collect())
}

/// Open a native directory picker for a launcher data root.
#[tauri::command]
pub async fn pick_directory(title: String) -> LauncherResult<Option<String>> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title(&title)
        .pick_folder()
        .await;
    Ok(picked.map(|handle| handle.path().to_string_lossy().to_string()))
}

// ---------------------------------------------------------------------------
// Utilities
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn open_instance_folder(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<(), String> {
    let path = crate::paths::instance_dir(&app, &instance_id)
        .map_err(|e| format!("Failed to resolve instance path: {e}"))?;
    open_path_in_explorer(&path)
}

#[tauri::command]
pub fn is_portable_mode() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
        .and_then(|dir| agora_core::app_paths::AppPaths::portable_root_for(&dir))
        .is_some()
}

/// The `agora` CLI shipped with this app, for handing to an AI assistant.
#[derive(Debug, serde::Serialize)]
pub struct BundledCli {
    pub path: String,
    /// True for an AppImage, which runs from a mount that disappears when the
    /// app closes, so the path only works while Agora is open.
    pub temporary: bool,
}

/// Where the bundled CLI is, or `None` for builds that do not bundle it.
///
/// Installers put it beside the desktop executable: `agora.exe` in the install
/// folder on Windows, `Contents/MacOS/agora` on macOS, `/usr/bin/agora` from a
/// Linux package, and next to `Agora Mod Manager.exe` in the portable ZIP.
#[tauri::command]
pub fn bundled_cli_path() -> Option<BundledCli> {
    let exe = std::env::current_exe().ok()?;
    let cli = bundled_cli_executable(&exe)?;
    Some(BundledCli {
        path: cli.display().to_string(),
        temporary: std::env::var_os("APPIMAGE").is_some(),
    })
}

pub(crate) fn bundled_cli_executable(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let cli = exe
        .parent()?
        .join(format!("agora{}", std::env::consts::EXE_SUFFIX));
    cli.is_file().then_some(cli)
}

#[tauri::command]
pub async fn open_data_folder(app: tauri::AppHandle) -> Result<(), String> {
    let path = crate::paths::app_data_dir(&app)
        .map_err(|e| format!("Failed to resolve application data folder: {e}"))?;
    open_path_in_explorer(&path)
}

/// Relaunch the app.
///
/// Called after the updater has staged a new version. `AppHandle::restart` is
/// part of Tauri core, so this needs no additional plugin — the frontend
/// previously invoked `plugin:process|restart`, which would have failed because
/// `tauri-plugin-process` is not a dependency.
///
/// This never returns: `restart` terminates the current process.
#[tauri::command]
pub async fn restart_app(app: tauri::AppHandle) -> Result<(), String> {
    // Tauri closes this window before it starts the new copy, so Windows no
    // longer counts Agora as the program in front and leaves the new window
    // behind whatever had focus. The new copy inherits this marker and asks for
    // focus itself (`focus_after_restart`). Windows only: there `set_var` is a
    // plain SetEnvironmentVariableW, safe while other threads run.
    #[cfg(target_os = "windows")]
    std::env::set_var(RESTARTED_ENV, "1");
    app.restart()
}

/// Set by `restart_app` for the copy of Agora it starts.
#[cfg(target_os = "windows")]
const RESTARTED_ENV: &str = "AGORA_RESTARTED";

/// Bring the window of a copy started by `restart_app` to the front.
///
/// Only after a restart: a plain launch is already in front, and `set_focus`
/// on Windows may press Alt to get past the foreground lock, which a program
/// started in the background should never do to the app the user is in.
#[cfg(target_os = "windows")]
pub(crate) fn focus_after_restart(app: &tauri::AppHandle) {
    if std::env::var_os(RESTARTED_ENV).is_none() {
        return;
    }
    // Games and helpers started from this copy must not inherit it.
    std::env::remove_var(RESTARTED_ENV);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_focus();
    }
}

#[tauri::command]
pub async fn reveal_path(path: String) -> Result<(), String> {
    reveal_in_explorer(std::path::Path::new(&path))
}

/// Open an external content URL in the user's real browser.
///
/// A plain `<a target="_blank">` does nothing inside the Tauri webview, which is
/// why "View source" never worked on any card. The URL comes from community
/// content (a Modrinth project, a Technic page, a curated `page_url`), so it is
/// validated before being handed to the OS: https only, no embedded
/// credentials, and a host must be present. Without those checks this command
/// would hand arbitrary strings — `file://`, `javascript:`, UNC paths — to the
/// shell.
#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url.trim()).map_err(|_| "Not a valid URL.".to_string())?;
    if parsed.scheme() != "https" {
        return Err("Only https links can be opened.".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Links with embedded credentials are refused.".into());
    }
    if parsed.host_str().is_none() {
        return Err("Link has no host.".into());
    }
    open_url_in_browser(parsed.as_str())
}

pub(crate) fn open_url_in_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(url)
            .spawn()
            .map_err(|e| format!("Failed to open link: {e}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("Failed to open link: {e}"))?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("Failed to open link: {e}"))?;
    }
    Ok(())
}

fn open_path_in_explorer(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(path)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
    }
    Ok(())
}

pub(crate) fn reveal_in_explorer(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let path_str = path.to_string_lossy().to_string();
        // Explorer parses its command line itself and does not treat the path
        // as a separate argv token. `/select,` and the path must be a single
        // argument, or paths containing spaces fail with "Location is not
        // available" while the file actually exists.
        std::process::Command::new("explorer")
            .arg(format!("/select,{path_str}"))
            .spawn()
            .map_err(|e| format!("Failed to reveal file: {e}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map_err(|e| format!("Failed to reveal file: {e}"))?;
    }
    #[cfg(target_os = "linux")]
    {
        // xdg-open cannot select files; open the parent directory instead
        if let Some(parent) = path.parent() {
            std::process::Command::new("xdg-open")
                .arg(parent)
                .spawn()
                .map_err(|e| format!("Failed to open folder: {e}"))?;
        }
    }
    Ok(())
}

/// Take the `--launch <id>` this process was started with, if any.
///
/// Consuming rather than reading: a shortcut click is a one-time instruction,
/// and a webview reload should not re-navigate the user somewhere they have
/// since navigated away from.
#[tauri::command]
pub fn take_pending_cli_launch(state: tauri::State<'_, crate::PendingCliLaunch>) -> Option<String> {
    state.0.lock().ok().and_then(|mut slot| slot.take())
}
