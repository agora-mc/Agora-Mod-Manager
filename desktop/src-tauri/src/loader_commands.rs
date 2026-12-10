//! Tauri commands for loader versions and manifests (moved from commands.rs).

pub use agora_game_minecraft::loader_manifests::{
    ensure_allowed_domain, find_entry, is_allowed_host, list_loaders, list_mc_versions,
    list_versions, strip_sha_prefix, LoaderEntry,
};

/// List pinned loader versions for a loader + Minecraft version.
#[tauri::command]
pub async fn list_loader_versions(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    loader: String,
    mc_version: String,
) -> crate::error::LauncherResult<Vec<crate::instances::LoaderVersionSummary>> {
    let ctx = crate::core_context(&app)?;
    Ok(
        agora_game_minecraft::loader_service::LoaderService::new(ctx)
            .list_versions(&loader, &mc_version),
    )
}

/// Plan a loader version switch for an instance without mutating anything.
///
/// Locks the instance for the duration, rejects an active core-managed
/// process, re-inventories the enabled mods against the active signed loader
/// catalog, and returns the current tuple, the proven recommendation (when
/// one exists), and the full compatibility report. Committing a selection is
/// a separate [`change_loader_version`] call.
#[tauri::command]
pub async fn plan_loader_change(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: String,
) -> crate::error::LauncherResult<agora_game_minecraft::loader_service::LoaderChangePlan> {
    let ctx = crate::core_context(&app)?;
    let scheduler = ctx.task_scheduler.clone();
    scheduler
        .run_blocking(
            agora_core::task_scheduler::BlockingPriority::UserInitiated,
            move || {
                agora_game_minecraft::loader_service::LoaderService::new(ctx)
                    .plan_loader_change(&instance_id)
            },
        )
        .await
        .map_err(|_| crate::error::LauncherError::LocalStateFailed)?
}

/// Change an instance's loader version in one transactional operation.
///
/// The target must be an exact pinned signed-catalog tuple for the instance's
/// loader + Minecraft version that satisfies every hard loader requirement of
/// the enabled mods. The target is installed first, then the manifest and DB
/// tuple are committed (with rollback on failure), and a fresh post-switch
/// health report is returned with the result.
#[tauri::command]
pub async fn change_loader_version(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: String,
    target_version: String,
    allow_indeterminate: Option<bool>,
) -> crate::error::LauncherResult<agora_game_minecraft::loader_service::LoaderChangeResult> {
    let ctx = crate::core_context(&app)?;
    agora_game_minecraft::loader_service::LoaderService::new(ctx)
        .change_loader_version_with_confirmation(
            &instance_id,
            &target_version,
            allow_indeterminate.unwrap_or(false),
        )
        .await
}

/// Force-reinstall the loader for an instance (repair command).
///
/// Downloads the curated installer again, backs up the existing profile,
/// runs the installer, validates the result, and generates a fresh receipt.
#[tauri::command]
pub async fn repair_instance_loader(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: String,
) -> crate::error::LauncherResult<agora_game_minecraft::installed_profile::InstallReceiptSummary> {
    crate::instances::repair_instance_loader(&app, &instance_id).await
}

/// Distinct loader names present in the embedded loader manifests.
#[tauri::command]
pub async fn list_manifest_loaders(
    _app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
) -> crate::error::LauncherResult<Vec<String>> {
    Ok(list_loaders().iter().map(|s| s.to_string()).collect())
}

/// Distinct Minecraft versions across all loaders (or one loader when supplied).
#[tauri::command]
pub async fn list_manifest_mc_versions(
    _app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    loader: Option<String>,
) -> crate::error::LauncherResult<Vec<String>> {
    Ok(list_mc_versions(loader.as_deref()))
}

/// Minecraft snapshot and pre-release versions for vanilla instances, newest first.
#[tauri::command]
pub async fn list_snapshot_versions(
    app: tauri::AppHandle,
) -> crate::error::LauncherResult<Vec<String>> {
    let ctx = crate::core_context(&app)?;
    let policy = agora_game_api::GameHost::launch_network_policy(&ctx)?;
    agora_game_minecraft::minecraft_metadata::list_snapshot_versions(
        &ctx.paths.minecraft_runtime_root(),
        &policy,
        agora_game_api::GameHost::outbound_gate(&ctx),
    )
    .await
}
