pub use agora_core::crash_export::CrashReportContext;

/// Build a shareable crash report for `context`, including the instance's mod
/// list when the instance is known.
pub fn build_crash_report(app: &tauri::AppHandle, context: &CrashReportContext) -> String {
    match crate::paths::app_paths(app) {
        Ok(paths) => agora_core::crash_export::build_instance_crash_report(&paths, context),
        // No data folder means no manifest to read: the report goes without the mod list.
        Err(_) => agora_core::crash_export::build_crash_report(None, context),
    }
}

/// The instance's latest log and newest crash reports, which can be shared.
#[tauri::command]
pub async fn list_shareable_logs(
    app: tauri::AppHandle,
    instance_id: String,
) -> crate::error::LauncherResult<Vec<agora_game_minecraft::log_share::ShareableLog>> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::log_share::shareable_logs(&ctx, &instance_id)
    })
    .await
    .map_err(|_| crate::error::LauncherError::LocalStateFailed)?
}

/// Exactly the text sharing a log would upload.
#[tauri::command]
pub async fn preview_log_share(
    app: tauri::AppHandle,
    instance_id: String,
    path: String,
) -> crate::error::LauncherResult<agora_game_minecraft::log_share::LogPreview> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::log_share::preview(&ctx, &instance_id, &path)
    })
    .await
    .map_err(|_| crate::error::LauncherError::LocalStateFailed)?
}

/// Upload a log to mclo.gs and return its link.
#[tauri::command]
pub async fn share_log(
    app: tauri::AppHandle,
    instance_id: String,
    path: String,
) -> crate::error::LauncherResult<agora_game_minecraft::log_share::SharedLog> {
    let ctx = crate::core_context(&app)?;
    agora_game_minecraft::log_share::upload(&ctx, &instance_id, &path).await
}

/// Build a shareable crash report the user can paste into an AI assistant or
/// the community Discord.
///
/// Purely local: the report is assembled and redacted in-process and handed
/// back to the caller. Agora does not send it anywhere — where it goes is the
/// user's decision.
#[tauri::command]
pub async fn export_crash_report(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: Option<String>,
    crash_log: Option<String>,
    answer: Option<String>,
    suspects: Option<String>,
) -> crate::error::LauncherResult<String> {
    let context = CrashReportContext {
        instance_id,
        crash_log,
        answer,
        suspects,
    };
    Ok(build_crash_report(&app, &context))
}
