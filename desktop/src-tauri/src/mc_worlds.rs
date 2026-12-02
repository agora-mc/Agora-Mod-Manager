use crate::error::{LauncherError, LauncherResult};
use crate::mod_install::exports_folder;
use crate::paths;
use crate::state::LauncherState;

/// Run a blocking world/server operation off the async runtime.
async fn with_worlds<T: Send + 'static>(
    app: &tauri::AppHandle,
    op: impl FnOnce(agora_game_minecraft::worlds::WorldService) -> LauncherResult<T> + Send + 'static,
) -> LauncherResult<T> {
    with_worlds_while_running(app, false, op).await
}

/// As [`with_worlds`], with the user's confirmed answer to a running game.
/// Core still takes the instance lock; only the "game is running" check is
/// overridden.
async fn with_worlds_while_running<T: Send + 'static>(
    app: &tauri::AppHandle,
    while_running: bool,
    op: impl FnOnce(agora_game_minecraft::worlds::WorldService) -> LauncherResult<T> + Send + 'static,
) -> LauncherResult<T> {
    let ctx = crate::core_context(app)?;
    tokio::task::spawn_blocking(move || {
        let service = agora_game_minecraft::worlds::WorldService::new(ctx);
        let service = if while_running {
            service.while_running()
        } else {
            service
        };
        op(service)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Worlds in an instance with name, mode, size and icon, most recent first.
#[tauri::command]
pub async fn list_worlds(
    app: tauri::AppHandle,
    instance_id: String,
) -> LauncherResult<Vec<agora_game_minecraft::worlds::WorldInfo>> {
    with_worlds(&app, move |worlds| worlds.list(&instance_id)).await
}

/// Change the name a world shows in game; its folder is kept.
#[tauri::command]
pub async fn rename_world(
    app: tauri::AppHandle,
    instance_id: String,
    folder: String,
    name: String,
    while_running: Option<bool>,
) -> LauncherResult<()> {
    with_worlds_while_running(&app, while_running.unwrap_or(false), move |worlds| {
        worlds.rename(&instance_id, &folder, &name)
    })
    .await
}

/// Copy a world next to itself; returns the new folder name.
#[tauri::command]
pub async fn copy_world(
    app: tauri::AppHandle,
    instance_id: String,
    folder: String,
    while_running: Option<bool>,
) -> LauncherResult<String> {
    with_worlds_while_running(&app, while_running.unwrap_or(false), move |worlds| {
        worlds.copy(&instance_id, &folder)
    })
    .await
}

/// Move a world to the system recycle bin.
#[tauri::command]
pub async fn delete_world(
    app: tauri::AppHandle,
    instance_id: String,
    folder: String,
    while_running: Option<bool>,
) -> LauncherResult<()> {
    let trash = crate::instances::trash_adapter();
    with_worlds_while_running(&app, while_running.unwrap_or(false), move |worlds| {
        worlds.delete(&instance_id, &folder, &trash)
    })
    .await
}

/// Save a world as a zip the user places with a save dialog. `None` when the
/// dialog was cancelled.
#[tauri::command]
pub async fn export_world(
    app: tauri::AppHandle,
    instance_id: String,
    folder: String,
    while_running: Option<bool>,
) -> LauncherResult<Option<String>> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Export world")
        .set_directory(exports_folder(&app)?)
        .set_file_name(format!("{folder}.zip"))
        .add_filter("Zip archive", &["zip"])
        .save_file()
        .await;
    let Some(handle) = picked else {
        return Ok(None);
    };
    let destination = handle.path().to_path_buf();
    let shown = destination.to_string_lossy().to_string();
    with_worlds_while_running(&app, while_running.unwrap_or(false), move |worlds| {
        worlds.export(&instance_id, &folder, &destination)
    })
    .await?;
    Ok(Some(shown))
}

/// Add a world from a zip the user picks. `None` when the dialog was cancelled.
#[tauri::command]
pub async fn import_world(
    app: tauri::AppHandle,
    instance_id: String,
    while_running: Option<bool>,
) -> LauncherResult<Option<String>> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Import world")
        .add_filter("Zip archive", &["zip"])
        .pick_file()
        .await;
    let Some(handle) = picked else {
        return Ok(None);
    };
    let archive = handle.path().to_path_buf();
    with_worlds_while_running(&app, while_running.unwrap_or(false), move |worlds| {
        worlds.import(&instance_id, &archive)
    })
    .await
    .map(Some)
}

/// Worlds and servers played most recently, for Home.
#[tauri::command]
pub async fn list_recent_play(
    app: tauri::AppHandle,
    limit: usize,
) -> LauncherResult<Vec<agora_game_minecraft::worlds::RecentPlay>> {
    with_worlds(&app, move |worlds| worlds.recent(limit.min(50))).await
}

/// The instance's screenshots, newest first.
#[tauri::command]
pub async fn list_screenshots(
    app: tauri::AppHandle,
    instance_id: String,
) -> LauncherResult<Vec<agora_game_minecraft::worlds::ScreenshotInfo>> {
    with_worlds(&app, move |worlds| worlds.list_screenshots(&instance_id)).await
}

/// One screenshot as a `data:` URL.
#[tauri::command]
pub async fn read_screenshot(
    app: tauri::AppHandle,
    instance_id: String,
    file: String,
) -> LauncherResult<String> {
    with_worlds(&app, move |worlds| {
        worlds.screenshot_data_url(&instance_id, &file)
    })
    .await
}

/// Rename a screenshot, keeping its extension; returns the new name.
#[tauri::command]
pub async fn rename_screenshot(
    app: tauri::AppHandle,
    instance_id: String,
    file: String,
    name: String,
) -> LauncherResult<String> {
    with_worlds(&app, move |worlds| {
        worlds.rename_screenshot(&instance_id, &file, &name)
    })
    .await
}

/// Move a screenshot to the system recycle bin.
#[tauri::command]
pub async fn delete_screenshot(
    app: tauri::AppHandle,
    instance_id: String,
    file: String,
) -> LauncherResult<()> {
    let trash = crate::instances::trash_adapter();
    with_worlds(&app, move |worlds| {
        worlds.delete_screenshot(&instance_id, &file, &trash)
    })
    .await
}

/// The instance's in-game multiplayer server list.
#[tauri::command]
pub async fn list_servers(
    app: tauri::AppHandle,
    instance_id: String,
) -> LauncherResult<Vec<agora_game_minecraft::worlds::ServerEntry>> {
    with_worlds(&app, move |worlds| worlds.list_servers(&instance_id)).await
}

#[tauri::command]
pub async fn add_server(
    app: tauri::AppHandle,
    instance_id: String,
    name: String,
    address: String,
    while_running: Option<bool>,
) -> LauncherResult<()> {
    with_worlds_while_running(&app, while_running.unwrap_or(false), move |worlds| {
        worlds.add_server(&instance_id, &name, &address)
    })
    .await
}

#[tauri::command]
pub async fn update_server(
    app: tauri::AppHandle,
    instance_id: String,
    index: usize,
    name: String,
    address: String,
    while_running: Option<bool>,
) -> LauncherResult<()> {
    with_worlds_while_running(&app, while_running.unwrap_or(false), move |worlds| {
        worlds.update_server(&instance_id, index, &name, &address)
    })
    .await
}

#[tauri::command]
pub async fn remove_server(
    app: tauri::AppHandle,
    instance_id: String,
    index: usize,
    while_running: Option<bool>,
) -> LauncherResult<()> {
    with_worlds_while_running(&app, while_running.unwrap_or(false), move |worlds| {
        worlds.remove_server(&instance_id, index)
    })
    .await
}

/// Ask a server for its status (online, players, version, latency).
#[tauri::command]
pub async fn ping_server(
    address: String,
) -> LauncherResult<agora_game_minecraft::server_ping::ServerStatus> {
    agora_game_minecraft::server_ping::ping(&address).await
}

/// Move a server one place up (`-1`) or down (`1`).
#[tauri::command]
pub async fn move_server(
    app: tauri::AppHandle,
    instance_id: String,
    index: usize,
    offset: i32,
    while_running: Option<bool>,
) -> LauncherResult<()> {
    with_worlds_while_running(&app, while_running.unwrap_or(false), move |worlds| {
        worlds.move_server(&instance_id, index, offset)
    })
    .await
}

// ---------------------------------------------------------------------------
// Shared screenshot folder
// ---------------------------------------------------------------------------

/// Whether this instance's `screenshots/` is linked to the shared folder.
#[derive(serde::Serialize)]
pub struct SharedScreenshotStatus {
    pub linked: bool,
    /// Where the link points, when it is linked somewhere.
    pub target: Option<String>,
    /// The shared folder this instance would be linked to.
    pub shared_root: String,
}

fn screenshots_dir(
    app: &tauri::AppHandle,
    instance_id: &str,
) -> LauncherResult<std::path::PathBuf> {
    Ok(paths::instance_dir(app, instance_id)
        .map_err(|e| LauncherError::Generic {
            code: "ERR_PATH".into(),
            message: e.to_string(),
        })?
        .join("screenshots"))
}

#[tauri::command]
pub async fn get_shared_screenshot_status(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<SharedScreenshotStatus> {
    let sanitized = paths::sanitize_id(&instance_id);
    let dir = screenshots_dir(&app, &sanitized)?;
    let shared = crate::core_context(&app)?.paths.shared_screenshots();
    let linked = agora_core::shared_folder::is_link(&dir);
    Ok(SharedScreenshotStatus {
        linked,
        target: if linked {
            agora_core::shared_folder::link_target(&dir)
                .map(|path| path.to_string_lossy().into_owned())
        } else {
            None
        },
        shared_root: shared.to_string_lossy().into_owned(),
    })
}

/// Point this instance's screenshots at the shared folder.
///
/// Existing screenshots are moved into the shared folder rather than discarded;
/// a name collision refuses instead of overwriting.
#[tauri::command]
pub async fn link_shared_screenshots(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<String> {
    let sanitized = paths::sanitize_id(&instance_id);
    let dir = screenshots_dir(&app, &sanitized)?;
    let shared = crate::core_context(&app)?.paths.shared_screenshots();
    tokio::task::spawn_blocking(move || {
        agora_core::shared_folder::link_shared_folder(&dir, &shared).map(|outcome| match outcome {
            agora_core::shared_folder::LinkOutcome::Linked => "Screenshots are now shared.".into(),
            agora_core::shared_folder::LinkOutcome::AlreadyLinked => {
                "Screenshots were already shared.".into()
            }
            agora_core::shared_folder::LinkOutcome::MigratedThenLinked { moved } => {
                format!("Screenshots are now shared. {moved} existing file(s) moved across.")
            }
        })
    })
    .await
    .map_err(|e| LauncherError::Generic {
        code: "ERR_SHARE_TASK".into(),
        message: format!("Share task failed: {e}"),
    })?
    .map_err(|message| LauncherError::Generic {
        code: "ERR_SHARE".into(),
        message,
    })
}

/// Stop sharing. The shared screenshots themselves are left alone.
#[tauri::command]
pub async fn unlink_shared_screenshots(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<()> {
    let sanitized = paths::sanitize_id(&instance_id);
    let dir = screenshots_dir(&app, &sanitized)?;
    tokio::task::spawn_blocking(move || agora_core::shared_folder::unlink_shared_folder(&dir))
        .await
        .map_err(|e| LauncherError::Generic {
            code: "ERR_SHARE_TASK".into(),
            message: format!("Unshare task failed: {e}"),
        })?
        .map_err(|message| LauncherError::Generic {
            code: "ERR_SHARE".into(),
            message,
        })
}
