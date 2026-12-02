//! Thin compat shim: preserves the original `&tauri::AppHandle` signatures
//! so no caller across the desktop crate needs to change.
//!
//! Internally this module resolves Tauri-specific paths from the handle
//! once, then delegates to `agora_core::registry_sync` for actual logic.

pub use agora_core::registry_sync::RegistryStatus;

/// Check GitHub Releases for a newer registry.db and download + verify it.
pub async fn check_and_download_update<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    force: bool,
) -> agora_core::error::LauncherResult<RegistryStatus> {
    let base =
        crate::paths::app_data_dir(app).map_err(|e| agora_core::error::LauncherError::Generic {
            code: "ERR_APP_DATA_DIR".to_string(),
            message: e.to_string(),
        })?;
    let ls_path = crate::paths::local_state_db_path(app).map_err(|e| {
        agora_core::error::LauncherError::Generic {
            code: "ERR_LOCAL_STATE_PATH".to_string(),
            message: e.to_string(),
        }
    })?;
    let token = crate::auth::get_valid_access_token(app).await;
    let repo = agora_core::registry_sync::resolve_registry_repo(None);
    let ctx = crate::core_context(app)?;
    let status = agora_core::registry_sync::check_and_download_update(
        &base,
        &ls_path,
        force,
        token,
        None,
        &repo,
        ctx.lock_manager(),
    )
    .await?;
    for warning in ctx.reload_game_catalogs()? {
        eprintln!("[agora] {warning}");
    }
    // A new registry can revoke an official plugin. Re-verify the installed
    // plugins now, so a revoked one that is running stops in this session rather
    // than at the next launch. (Game packages are loaded once at startup; those
    // stop loading at the next launch.)
    match crate::plugins::service(app) {
        Ok(service) => {
            if let Err(error) = service.reload() {
                eprintln!("[agora] could not re-verify plugins after the catalog update: {error}");
            }
        }
        Err(error) => eprintln!("[agora] could not re-verify plugins: {error}"),
    }
    Ok(status)
}

/// Return the current registry status without performing a network check.
pub fn get_status<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> RegistryStatus {
    let base = crate::paths::app_data_dir(app).ok();
    let ls_path = crate::paths::local_state_db_path(app).ok();
    match (base, ls_path) {
        (Some(b), Some(l)) => agora_core::registry_sync::get_status(&b, &l),
        _ => RegistryStatus {
            has_cached_db: false,
            cached_tag: None,
            cached_schema_version: None,
            latest_tag: None,
            update_available: false,
            checked: false,
            stale: false,
            expires_at: None,
            message: "No catalog found. Click Check for Updates.".to_string(),
        },
    }
}

/// On first run with no cached DB, copy the local registry.db from the repo
/// if it exists. Development convenience for local testing.
#[cfg(debug_assertions)]
pub fn seed_from_local_build<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> agora_core::error::LauncherResult<bool> {
    let base =
        crate::paths::app_data_dir(app).map_err(|e| agora_core::error::LauncherError::Generic {
            code: "ERR_APP_DATA_DIR".to_string(),
            message: e.to_string(),
        })?;
    agora_core::registry_sync::seed_from_local_build(&base)
}

/// Check GitHub Releases for a registry.db update and download + verify it.
#[tauri::command]
pub async fn check_registry_update(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    force: Option<bool>,
) -> agora_core::error::LauncherResult<RegistryStatus> {
    check_and_download_update(&app, force.unwrap_or(false)).await
}

/// Return current registry status without network check.
#[tauri::command]
pub async fn get_registry_status(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
) -> agora_core::error::LauncherResult<RegistryStatus> {
    Ok(get_status(&app))
}

/// What the most recent outbound requests reported: reachable, unreachable, or
/// nothing tried yet. The Privacy page and offline banner show this instead of
/// the browser's `navigator.onLine`, which says nothing about whether requests
/// actually get through.
#[tauri::command]
pub async fn get_connectivity_status(
) -> agora_core::error::LauncherResult<agora_core::connectivity::ConnectivitySnapshot> {
    Ok(agora_core::connectivity::snapshot())
}
