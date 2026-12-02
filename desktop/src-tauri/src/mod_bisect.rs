use crate::error::{LauncherError, LauncherResult};
use crate::paths;
use crate::state::LauncherState;

// ---------------------------------------------------------------------------
// Guided mod bisect
//
// The bisect itself (start, trials, answers, step back, cancel, and the locks
// around the JAR renames) lives in `agora_game_minecraft::bisect_service`. These commands
// only resolve the core context and run the call off the async runtime.
// ---------------------------------------------------------------------------

/// Read the session and its next trial. Nothing is changed.
#[tauri::command]
pub async fn get_bisect_session(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<agora_game_minecraft::bisect_service::BisectView> {
    let sanitized = paths::sanitize_id(&instance_id);
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::bisect_service::BisectService::new(ctx).view(&sanitized)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Begin a bisect over the currently enabled mods.
///
/// `prime_suspects` are mod filenames the crash log implicated; they are tested
/// first, which makes the opening split far more likely to be decisive than a
/// blind halving.
#[tauri::command]
pub async fn start_bisect(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    prime_suspects: Vec<String>,
) -> LauncherResult<agora_game_minecraft::bisect_service::BisectView> {
    let sanitized = paths::sanitize_id(&instance_id);
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::bisect_service::BisectService::new(ctx)
            .start(&sanitized, &prime_suspects)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Apply the current trial's enable/disable set to the instance.
///
/// Separate from recording an outcome because the user has to actually launch
/// the game in between.
#[tauri::command]
pub async fn apply_bisect_trial(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<agora_game_minecraft::bisect_service::BisectView> {
    let sanitized = paths::sanitize_id(&instance_id);
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::bisect_service::BisectService::new(ctx).apply_trial(&sanitized)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Record what happened on the last launch and narrow the pool.
#[tauri::command]
pub async fn record_bisect_outcome(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    reproduced: bool,
) -> LauncherResult<agora_game_minecraft::bisect_service::BisectView> {
    let sanitized = paths::sanitize_id(&instance_id);
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::bisect_service::BisectService::new(ctx)
            .record_outcome(&sanitized, reproduced)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Undo the last trial and take the other half next time.
#[tauri::command]
pub async fn step_back_bisect(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<agora_game_minecraft::bisect_service::BisectView> {
    let sanitized = paths::sanitize_id(&instance_id);
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::bisect_service::BisectService::new(ctx).step_back(&sanitized)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// End the bisect and put every mod back the way it was.
///
/// Restoring the baseline before clearing the session is the whole safety
/// story: a bisect must be fully revertible at any point, and the baseline is
/// the only record of what was on when it started. The core service does that.
#[tauri::command]
pub async fn cancel_bisect(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<()> {
    let sanitized = paths::sanitize_id(&instance_id);
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::bisect_service::BisectService::new(ctx).cancel(&sanitized)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}
