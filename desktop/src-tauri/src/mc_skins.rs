use crate::error::{LauncherError, LauncherResult};

/// The active account's skin and capes.
#[tauri::command]
pub async fn skin_profile(
    app: tauri::AppHandle,
) -> LauncherResult<agora_game_minecraft::skins::SkinProfile> {
    let ctx = crate::core_context(&app)?;
    agora_game_minecraft::skins::profile(&ctx).await
}

/// Skins saved on this computer.
#[tauri::command]
pub async fn skin_library(
    app: tauri::AppHandle,
) -> LauncherResult<Vec<agora_game_minecraft::skins::SavedSkin>> {
    let ctx = crate::core_context(&app)?;
    Ok(agora_game_minecraft::skins::library(&ctx))
}

/// Pick a skin PNG and save it to the library. `None` when cancelled.
#[tauri::command]
pub async fn add_skin_to_library(
    app: tauri::AppHandle,
    name: String,
    variant: agora_game_minecraft::skins::SkinVariant,
) -> LauncherResult<Option<agora_game_minecraft::skins::SavedSkin>> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Choose a skin")
        .add_filter("Skin image", &["png"])
        .pick_file()
        .await;
    let Some(handle) = picked else {
        return Ok(None);
    };
    let path = handle.path().to_path_buf();
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(&path).map_err(|e| LauncherError::Generic {
            code: "ERR_SKIN_FILE".into(),
            message: format!("Could not read the file: {e}"),
        })?;
        let name = if name.trim().is_empty() {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Skin")
                .to_string()
        } else {
            name
        };
        agora_game_minecraft::skins::save_to_library(&ctx, &name, variant, &bytes).map(Some)
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

#[tauri::command]
pub async fn remove_skin_from_library(app: tauri::AppHandle, id: String) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;
    agora_game_minecraft::skins::remove_from_library(&ctx, &id)
}

/// Upload a saved skin and make it active.
#[tauri::command]
pub async fn wear_saved_skin(app: tauri::AppHandle, id: String) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;
    agora_game_minecraft::skins::use_saved(&ctx, &id).await
}

/// Go back to the default skin.
#[tauri::command]
pub async fn reset_skin(app: tauri::AppHandle) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;
    agora_game_minecraft::skins::reset_skin(&ctx).await
}

/// Show a cape the account owns, or hide capes with `None`.
#[tauri::command]
pub async fn set_cape(app: tauri::AppHandle, cape_id: Option<String>) -> LauncherResult<()> {
    let ctx = crate::core_context(&app)?;
    agora_game_minecraft::skins::set_cape(&ctx, cape_id.as_deref()).await
}
