use crate::error::{LauncherError, LauncherResult};
use crate::mod_install::check_not_locked;
use crate::paths;
use crate::state::LauncherState;

// ---------------------------------------------------------------------------
// Surgical pack updates
// ---------------------------------------------------------------------------

fn pack_update_error(message: String) -> LauncherError {
    LauncherError::Generic {
        code: "ERR_PACK_UPDATE".into(),
        message,
    }
}

/// Offline preview of what updating this instance to a new pack file would do.
///
/// Downloads nothing. Mod-content decisions for jars that are not already
/// present locally are estimates, flagged in `unverified`.
#[tauri::command]
pub async fn preview_pack_update(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    mrpack_path: String,
) -> LauncherResult<agora_game_minecraft::pack_update::PackUpdatePreview> {
    let sanitized = paths::sanitize_id(&instance_id);
    let instance_dir =
        paths::instance_dir(&app, &sanitized).map_err(|e| LauncherError::Generic {
            code: "ERR_PATH".into(),
            message: e.to_string(),
        })?;
    let ctx = crate::core_context(&app)?;
    let task_ctx = ctx.clone();
    ctx.task_scheduler
        .run_blocking(
            agora_core::task_scheduler::BlockingPriority::UserInitiated,
            move || {
                let conn = task_ctx.db().map_err(|e| e.to_string())?;
                agora_game_minecraft::pack_update::preview_pack_update(
                    &conn,
                    &sanitized,
                    &instance_dir,
                    std::path::Path::new(&mrpack_path),
                )
            },
        )
        .await
        .map_err(|e| pack_update_error(format!("Pack preview task failed: {e}")))?
        .map_err(pack_update_error)
}

/// Apply a pack update.
///
/// `resolutions` must answer every conflict the preview reported — core refuses
/// otherwise, because picking a side unasked is exactly what this feature
/// exists to avoid.
#[tauri::command]
pub async fn apply_pack_update(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    mrpack_path: String,
    resolutions: std::collections::BTreeMap<
        String,
        agora_game_minecraft::pack_update::ConflictResolution,
    >,
    while_running: Option<bool>,
) -> LauncherResult<agora_game_minecraft::pack_update::PackUpdateOutcome> {
    let sanitized = paths::sanitize_id(&instance_id);
    let instance_dir =
        paths::instance_dir(&app, &sanitized).map_err(|e| LauncherError::Generic {
            code: "ERR_PATH".into(),
            message: e.to_string(),
        })?;
    let ctx = crate::core_context(&app)?;
    let task_ctx = ctx.clone();
    ctx.task_scheduler
        .run_blocking(
            agora_core::task_scheduler::BlockingPriority::UserInitiated,
            move || {
                agora_game_minecraft::pack_update::apply_pack_update(
                    &task_ctx,
                    &sanitized,
                    &instance_dir,
                    std::path::Path::new(&mrpack_path),
                    &resolutions,
                    while_running.unwrap_or(false),
                )
            },
        )
        .await
        .map_err(|e| pack_update_error(format!("Pack update task failed: {e}")))?
        .map_err(pack_update_error)
}

/// Re-export the core `UpdateInfo` so the IPC shape stays identical to the
/// frontend contract at `desktop/src/lib/tauri.ts:633`. The shared
/// definition lives in core (`crates/agora-core/src/update_cache.rs`) and is
/// also the row serialized into `instance_update_cache`.
pub use agora_game_minecraft::update_cache::UpdateInfo;

/// Check for available updates for all tracked content in an instance.
///
/// Thin wrapper over `agora_game_minecraft::update_cache::check_single_instance_updates_with`,
/// which is the single implementation of the matching rules -- the background
/// sweep (`sweep_all_updates`) drives the instance badge from that same code, so
/// the badge and this panel cannot disagree. All this adds is the process-local
/// candidate cache layered over core's persistent one, and the stricter error
/// policy an explicit user action needs: a failed lookup must surface as an
/// error here rather than read as "up to date".
#[tauri::command]
pub async fn check_instance_updates(
    app: tauri::AppHandle,
    state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<Vec<UpdateInfo>> {
    let ctx = crate::core_context(&app)?;
    let shared_state = state.inner().clone();

    let providers = crate::providers::registry(&app)?;
    agora_game_minecraft::update_cache::check_and_cache_instance_updates(
        &ctx,
        &instance_id,
        agora_game_minecraft::update_cache::UpdateCheckOptions {
            memory_cache: Some(&shared_state),
            on_item_error: agora_game_minecraft::update_cache::ItemErrorPolicy::Fail,
            providers: Some(&providers),
        },
    )
    .await
}

/// Read cached update results for a single instance without network.
///
/// Instant, offline-safe read from `instance_update_cache` (db.rs:370-v11).
/// Returns `None` when no sweep or explicit check has been cached yet.
#[tauri::command]
pub async fn get_cached_instance_updates(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<Option<Vec<UpdateInfo>>> {
    let ctx = crate::core_context(&app)?;
    let sanitized = crate::paths::sanitize_id(&instance_id);
    tokio::task::spawn_blocking(move || {
        let conn = ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
        let cached =
            agora_game_minecraft::update_cache::get_cached_instance_updates(&conn, &sanitized)
                .map_err(|_| LauncherError::LocalStateFailed)?;
        Ok(cached.map(|(updates, _checked_at)| updates))
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Cached update envelope for one instance.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CachedInstanceUpdates {
    pub instance_id: String,
    pub updates: Vec<UpdateInfo>,
    pub checked_at: String,
}

/// Read every cached instance row without network (instant hydration).
///
/// The frontend can render the last sweep's results immediately on mount
/// without waiting for a fresh network check; a background refresh can follow.
#[tauri::command]
pub async fn get_cached_all_updates(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
) -> LauncherResult<Vec<CachedInstanceUpdates>> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        let conn = ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
        let rows = agora_game_minecraft::update_cache::get_all_cached_instance_updates(&conn)
            .map_err(|_| LauncherError::LocalStateFailed)?;
        Ok(rows
            .into_iter()
            .map(|(instance_id, updates, checked_at)| CachedInstanceUpdates {
                instance_id,
                updates,
                checked_at,
            })
            .collect())
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Pin or unpin an installed entry against updates.
#[tauri::command]
pub async fn set_mod_update_pinned(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    filename: String,
    pinned: bool,
) -> LauncherResult<bool> {
    check_not_locked(&app, &instance_id)?;
    tokio::task::spawn_blocking(move || {
        let ctx = crate::core_context(&app)?;
        agora_game_minecraft::install_service::InstallService::new(ctx).set_update_pinned(
            &instance_id,
            &filename,
            pinned,
        )
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Changelogs for every release between the installed version and the update.
///
/// Read from the signed `registry.db` — no network call, so this works offline
/// and cannot stall the update dialog. Returns an empty list when the item has
/// no upstream changelogs (curated or self-hosted items), when the registry
/// predates the table, or on a downgrade; callers show a graceful fallback
/// rather than treating empty as an error.
#[tauri::command]
pub async fn get_update_changelogs(
    app: tauri::AppHandle,
    item_id: String,
    from_version: String,
    to_version: String,
) -> LauncherResult<Vec<agora_core::version_changelogs::VersionChangelog>> {
    tokio::task::spawn_blocking(move || {
        let ctx = crate::core_context(&app)?;
        let svc = agora_core::registry::RegistryService::new(ctx);
        svc.get_changelogs_between(&item_id, &from_version, &to_version)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Invalidate the cached update row after a successful install.
///
/// The cache behaves like an invalidated view: the installer never touches it
/// (install_pipeline/install_service remain unaware). The frontend clears
/// optimistically on `InstallFlow` success so the badge does not linger.
#[tauri::command]
pub async fn clear_cached_instance_updates(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;
    let sanitized = crate::paths::sanitize_id(&instance_id);
    tokio::task::spawn_blocking(move || {
        let conn = ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
        agora_game_minecraft::update_cache::delete_cached_instance_updates(&conn, &sanitized)
            .map_err(|_| LauncherError::LocalStateFailed)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}
