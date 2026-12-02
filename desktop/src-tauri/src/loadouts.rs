use crate::error::{LauncherError, LauncherResult};
use crate::paths;
use crate::state::LauncherState;

fn loadout_error(message: String) -> LauncherError {
    LauncherError::Generic {
        code: "ERR_LOADOUT".into(),
        message,
    }
}

/// The definition of the game an instance belongs to, when it is a game
/// instance. `None` means a Minecraft instance, whose loadouts use the
/// Minecraft service.
fn game_definition_for(
    ctx: &agora_core::ctx::Ctx,
    instance_id: &str,
) -> LauncherResult<Option<agora_game_api::GameDefinition>> {
    let record = agora_core::game_instance::get(ctx, instance_id)
        .map_err(|e| loadout_error(e.to_string()))?;
    match record {
        None => Ok(None),
        Some(record) => ctx
            .games
            .game(&record.game)
            .cloned()
            .map(Some)
            .ok_or_else(|| {
                loadout_error(format!(
                    "The definition for game '{}' is missing",
                    record.game
                ))
            }),
    }
}

#[tauri::command]
pub async fn list_loadout_profiles(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<agora_core::loadout::LoadoutListing> {
    let sanitized = paths::sanitize_id(&instance_id);
    let instance_dir =
        paths::instance_dir(&app, &sanitized).map_err(|e| LauncherError::Generic {
            code: "ERR_PATH".into(),
            message: e.to_string(),
        })?;
    agora_core::loadout::list_profiles(&instance_dir).map_err(|e| LauncherError::Generic {
        code: "ERR_LOADOUT".into(),
        message: e,
    })
}

#[tauri::command]
pub async fn create_loadout_profile(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    name: String,
) -> LauncherResult<agora_core::loadout::LoadoutProfile> {
    let ctx = crate::core_context(&app)?;
    let sanitized = paths::sanitize_id(&instance_id);
    let instance_dir =
        paths::instance_dir(&app, &sanitized).map_err(|e| LauncherError::Generic {
            code: "ERR_PATH".into(),
            message: e.to_string(),
        })?;
    let profile =
        match agora_core::game_instance::get(&ctx, &sanitized).map_err(|e| {
            LauncherError::Generic {
                code: "ERR_LOADOUT".into(),
                message: e.to_string(),
            }
        })? {
            Some(record) => {
                let definition = ctx.games.game(&record.game).cloned().ok_or_else(|| {
                    LauncherError::Generic {
                        code: "ERR_LOADOUT".into(),
                        message: format!("The definition for game '{}' is missing", record.game),
                    }
                })?;
                agora_core::loadout::game::create_game_profile(&ctx, &sanitized, &definition, &name)
            }
            None => agora_core::loadout::create_profile(&instance_dir, &name),
        };
    profile.map_err(|e| LauncherError::Generic {
        code: "ERR_LOADOUT".into(),
        message: e,
    })
}

/// What saving a profile again would change. Writes nothing; the Update flow
/// shows this and asks before it calls `update_loadout_profile`.
#[tauri::command]
pub async fn preview_loadout_update(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    profile_name: String,
) -> LauncherResult<agora_core::loadout::LoadoutUpdate> {
    let ctx = crate::core_context(&app)?;
    let sanitized = paths::sanitize_id(&instance_id);
    tokio::task::spawn_blocking(move || match game_definition_for(&ctx, &sanitized)? {
        Some(definition) => agora_core::loadout::game::plan_game_profile_update(
            &ctx,
            &sanitized,
            &definition,
            &profile_name,
        )
        .map_err(loadout_error),
        None => agora_game_minecraft::loadout_service::LoadoutService::new(ctx)
            .update_preview(&sanitized, &profile_name),
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Save a profile so it records the instance's current setup. Returns the
/// changes it made.
#[tauri::command]
pub async fn update_loadout_profile(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    profile_name: String,
) -> LauncherResult<agora_core::loadout::LoadoutUpdate> {
    let ctx = crate::core_context(&app)?;
    let sanitized = paths::sanitize_id(&instance_id);
    tokio::task::spawn_blocking(move || match game_definition_for(&ctx, &sanitized)? {
        Some(definition) => agora_core::loadout::game::update_game_profile(
            &ctx,
            &sanitized,
            &definition,
            &profile_name,
        )
        .map_err(loadout_error),
        None => agora_game_minecraft::loadout_service::LoadoutService::new(ctx)
            .update(&sanitized, &profile_name),
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Mods that are on but that the profile does not list. The Apply flow asks the
/// user what to do with them before it calls `apply_loadout_profile`.
#[tauri::command]
pub async fn list_loadout_unlisted_mods(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    profile_name: String,
) -> LauncherResult<Vec<String>> {
    let ctx = crate::core_context(&app)?;
    let sanitized = paths::sanitize_id(&instance_id);
    tokio::task::spawn_blocking(move || match game_definition_for(&ctx, &sanitized)? {
        // A game profile records every content layer, so there is no unlisted
        // mod for the player to decide about.
        Some(_) => Ok(Vec::new()),
        None => agora_game_minecraft::loadout_service::LoadoutService::new(ctx)
            .unlisted_mods(&sanitized, &profile_name),
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

#[tauri::command]
pub async fn apply_loadout_profile(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    profile_name: String,
    unlisted_mods: agora_core::loadout::UnlistedMods,
) -> LauncherResult<()> {
    // Core checks the lock and the running game, takes the undo point, and
    // rolls back on failure. The desktop only hands over the request.
    let ctx = crate::core_context(&app)?;
    let sanitized = paths::sanitize_id(&instance_id);
    tokio::task::spawn_blocking(move || match game_definition_for(&ctx, &sanitized)? {
        Some(definition) => agora_core::loadout::game::apply_game_profile_with_undo(
            &ctx,
            &sanitized,
            &definition,
            &profile_name,
            false,
        )
        .map_err(|e| loadout_error(e.to_string())),
        None => agora_game_minecraft::loadout_service::LoadoutService::new(ctx).apply(
            &sanitized,
            &profile_name,
            unlisted_mods,
        ),
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

#[tauri::command]
pub async fn delete_loadout_profile(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    profile_name: String,
) -> LauncherResult<()> {
    let sanitized = paths::sanitize_id(&instance_id);
    let instance_dir =
        paths::instance_dir(&app, &sanitized).map_err(|e| LauncherError::Generic {
            code: "ERR_PATH".into(),
            message: e.to_string(),
        })?;
    agora_core::loadout::delete_profile(&instance_dir, &profile_name).map_err(|e| {
        LauncherError::Generic {
            code: "ERR_LOADOUT".into(),
            message: e,
        }
    })
}
