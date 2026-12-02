use crate::error::{LauncherError, LauncherResult};
use crate::models::InstanceRow;
use crate::mojang;
use std::path::Path;

pub use agora_game_minecraft::instance_service::{
    CreateInstanceRequest, InstanceDetail, InstanceHealthScanResult,
};
pub use agora_game_minecraft::loader_service::LoaderVersionSummary;

/// Create an isolated instance directory, persist metadata, and ensure loader install.
///
/// Ordering and rollback:
/// 1. Create dirs + manifest (blocking).
/// 2. Ensure runtime layout + bootstrap base Mojang version metadata (async).
/// 3. Ensure loader installed (async) — skipped for vanilla/empty loader.
///    On failure, clean up the instance dir.
/// 4. Persist DB row + launcher profile (blocking). On failure, clean up the
///    instance dir only (do NOT remove globally shared loader files).
pub async fn create_instance<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    req: CreateInstanceRequest,
) -> LauncherResult<InstanceRow> {
    let instance_id = req.instance_id.clone();
    let ctx =
        crate::core_context(&app)?.with_progress_sink(std::sync::Arc::new(CreateProgressEmitter {
            app: app.clone(),
            instance_id,
        }));
    agora_game_minecraft::instance_service::InstanceService::new(ctx)
        .create(req)
        .await
}

/// The sink that feeds the Create dialog for `instance_id`.
pub fn create_progress_sink<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
) -> std::sync::Arc<dyn agora_core::event_sink::ProgressSink> {
    std::sync::Arc::new(CreateProgressEmitter {
        app: app.clone(),
        instance_id: instance_id.to_string(),
    })
}

/// Forwards the core's create-time progress to the Create dialog, which listens
/// for `instance:create-progress`. Without this sink the dialog sat on
/// "Starting..." for the whole download, because nothing was ever emitted.
struct CreateProgressEmitter<R: tauri::Runtime> {
    app: tauri::AppHandle<R>,
    instance_id: String,
}

impl<R: tauri::Runtime> agora_core::event_sink::ProgressSink for CreateProgressEmitter<R> {
    fn report(&self, event: agora_core::event_sink::ProgressEvent) {
        use tauri::Emitter;
        let _ = self.app.emit(
            "instance:create-progress",
            serde_json::json!({
                "instance_id": self.instance_id,
                "stage": format!("{:?}", event.phase).to_lowercase(),
                "message": event.message,
            }),
        );
    }
}

// ---------------------------------------------------------------------------
// ensure_loader_installed — reusable, shared install-once loader service
// ---------------------------------------------------------------------------

/// Ensure a modloader is installed in the Agora-owned runtime root (not the
/// official `.minecraft`). Returns a summary indicating whether a cached valid
/// install was used or a fresh install ran.
///
/// All loader artifacts (version JSONs, profiles, libraries) are written
/// under `minecraft_root`.  Only receipts and the download cache live under
/// `app_data`.
///
/// # Install-once semantics
///
/// - **Forge/NeoForge**: If the profile exists and a valid receipt adoption
///   succeeds, returns immediately without download/installer execution.
/// - **Fabric/Quilt**: If the profile exists and is valid, returns immediately.
/// - **Cache**: Verified installer/profile bytes are cached under
///   `app_data/loader_cache/<loader>/<mc>/<version>/<file>` with SHA-256
///   verification. Network only on cache miss or hash mismatch.
/// - **Network policy**: `NetworkPolicy::from_db` with `LoaderMetadataAndContent`
///   check before any download or installer execution.
/// - **Concurrency**: The core `LoaderService` serializes Forge/NeoForge
///   installer execution via a process-wide mutex.
pub async fn ensure_loader_installed<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    _instance_id: &str,
    loader: &str,
    mc_version: &str,
    loader_version: &str,
    force_reinstall: bool,
    _minecraft_root: &Path,
) -> LauncherResult<agora_game_minecraft::installed_profile::InstallReceiptSummary> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::loader_service::LoaderService::new(ctx)
        .ensure_installed(loader, mc_version, loader_version, force_reinstall)
        .await
}

// ---------------------------------------------------------------------------
// repair_instance_loader — force reinstall for a specific instance
// ---------------------------------------------------------------------------

/// Repair the loader for an instance by force-reinstalling it. Returns the
/// install receipt summary.
pub async fn repair_instance_loader<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
) -> LauncherResult<agora_game_minecraft::installed_profile::InstallReceiptSummary> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::loader_service::LoaderService::new(ctx)
        .repair(instance_id)
        .await
}

// ---------------------------------------------------------------------------
// Blocking helpers
// ---------------------------------------------------------------------------

/// List all user instances from `local_state.db`.
pub fn list_instances<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> LauncherResult<Vec<InstanceRow>> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::instance_service::InstanceService::new(ctx).list()
}

/// Fetch a single instance and its on-disk manifest.
pub fn get_instance_detail<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
) -> LauncherResult<Option<InstanceDetail>> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::instance_service::InstanceService::new(ctx).get(instance_id)
}

/// Delete an instance: delegates to core `InstanceService::delete`, which
/// moves it into Agora's "Recently deleted" area (restorable for 30 days).
pub fn delete_instance<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    let service = agora_game_minecraft::instance_service::InstanceService::new(ctx);
    service.delete(instance_id)
}

pub fn list_recently_deleted<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> LauncherResult<Vec<agora_game_minecraft::recently_deleted::RecentlyDeletedEntry>> {
    let ctx = crate::core_context(app)?;
    // One window for every game: the setting the games' own Recently deleted reads.
    let days = agora_core::game_instance::trash::retention_days(&ctx);
    agora_game_minecraft::instance_service::InstanceService::new(ctx).list_recently_deleted(days)
}

pub fn restore_deleted_instance<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    entry_id: &str,
) -> LauncherResult<agora_game_minecraft::recently_deleted::RestoreOutcome> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::instance_service::InstanceService::new(ctx).restore_deleted(entry_id)
}

/// "Delete now": hand the entry to the OS trash.
pub fn purge_deleted_instance<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    entry_id: &str,
) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::instance_service::InstanceService::new(ctx)
        .purge_deleted(entry_id, &trash_adapter())
}

/// Build the OS-trash adapter that core calls when an entry leaves
/// "Recently deleted".
pub fn trash_adapter() -> agora_game_minecraft::instance_service::TrashFn {
    std::sync::Arc::new(|path| {
        trash::delete(path).map_err(|e| LauncherError::Generic {
            code: "ERR_INSTANCE_DELETE".into(),
            message: format!("Failed to trash directory: {e}"),
        })
    })
}

/// Unlock a locked pack instance for manual mod management (§6.5).
pub async fn unlock_instance<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::instance_service::InstanceService::new(ctx).unlock(instance_id)
}

/// Lock an unlocked pack instance, discarding the lock snapshot.
pub async fn lock_instance<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::instance_service::InstanceService::new(ctx).lock(instance_id)
}

/// Rename an instance in the local state DB.
pub async fn rename_instance<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
    new_name: &str,
) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::instance_service::InstanceService::new(ctx).rename(instance_id, new_name)
}

/// Revert an unlocked instance to its lock snapshot (§6.5). Restores through
/// core, which takes an undo snapshot first.
pub async fn revert_instance<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    let instance_id = instance_id.to_string();
    tokio::task::spawn_blocking(move || {
        agora_core::snapshot_service::SnapshotService::new(ctx)
            .revert_to_lock(&instance_id)
            .map(|_| ())
    })
    .await
    .map_err(|_| LauncherError::LocalStateFailed)?
}

/// Launch an instance by delegating to the official Mojang launcher.
///
/// The official launcher reads `launcher_profiles.json` and its saved
/// installation selection once, at startup. A handoff into an already-running
/// launcher therefore cannot select the pack — it is single-instance, so the
/// spawn below only focuses the existing window and leaves whatever was
/// selected before in place. Rather than hand off and let the user find the
/// wrong pack loaded, that case is reported as `ERR_MOJANG_LAUNCHER_RUNNING`
/// so the UI can offer to restart it; `restart_launcher` is the confirmed
/// retry.
pub fn launch_instance<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
    restart_launcher: bool,
) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    let service = agora_game_minecraft::instance_service::InstanceService::new(ctx);
    let mut preparation = service.prepare_delegated_launch(instance_id)?;

    if preparation.launcher_running && restart_launcher {
        let resolved = mojang::resolve_launcher_path(preparation.launcher_path.as_deref()).ok();
        if !agora_game_minecraft::official_launcher::close_running(
            resolved.as_deref(),
            std::time::Duration::from_secs(15),
        ) {
            return Err(LauncherError::Generic {
                code: "ERR_MOJANG_LAUNCHER_RUNNING".into(),
                message:
                    "The Minecraft Launcher did not close. Close it yourself, then launch again."
                        .into(),
            });
        }
        // Re-prepare against a closed launcher: only now can Agora write the
        // installation selection the launcher will actually read on startup.
        preparation = service.prepare_delegated_launch(instance_id)?;
    }

    if preparation.launcher_running {
        return Err(LauncherError::Generic {
            code: "ERR_MOJANG_LAUNCHER_RUNNING".into(),
            message:
                "The Minecraft Launcher is already open, so it will not switch to this pack. Restart it to continue."
                    .into(),
        });
    }

    let launcher_path = mojang::resolve_launcher_path(preparation.launcher_path.as_deref())?;
    std::process::Command::new(&launcher_path)
        // Ignored by the current launcher, which restores its own saved
        // selection instead (measured on core 3.39.31); kept for the legacy
        // launcher, which does read it.
        .arg("--profile")
        .arg(&preparation.profile_id)
        .spawn()
        .map_err(|_| LauncherError::LaunchFailed)?;

    // Survival is recorded when the launch ends cleanly, not when it starts:
    // see the delegated monitor and the direct launch's `finished` callback.
    Ok(())
}

/// Load the instance manifest for the given instance_id.
pub(crate) fn load_manifest<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
) -> LauncherResult<crate::models::InstanceManifest> {
    let manifest_path = crate::paths::instance_manifest_path(app, instance_id)
        .map_err(|_| LauncherError::InstanceCreateFailed)?;
    agora_core::helpers::read_manifest(&manifest_path)
}

pub mod commands {
    use super::load_manifest;
    use crate::dependency_ops;
    use crate::error::{LauncherError, LauncherResult};
    use crate::instances::{self, CreateInstanceRequest, InstanceDetail, InstanceHealthScanResult};
    use crate::models::InstanceRow;
    use crate::paths;
    use crate::state::LauncherState;

    /// List all user instances from `local_state.db`.
    #[tauri::command]
    pub async fn list_instances(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
    ) -> LauncherResult<Vec<InstanceRow>> {
        tokio::task::spawn_blocking(move || instances::list_instances(&app))
            .await
            .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Fetch a single instance plus its on-disk manifest.
    #[tauri::command]
    pub async fn get_instance_detail(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<Option<InstanceDetail>> {
        tokio::task::spawn_blocking(move || instances::get_instance_detail(&app, &instance_id))
            .await
            .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Create a custom instance and inject its modloader.
    #[tauri::command]
    pub async fn create_instance(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        request: CreateInstanceRequest,
    ) -> LauncherResult<InstanceRow> {
        instances::create_instance(app, request).await
    }

    /// Delete an instance, moving it to Recently deleted (restorable for 30 days).
    #[tauri::command]
    pub async fn delete_instance(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<()> {
        tokio::task::spawn_blocking(move || instances::delete_instance(&app, &instance_id))
            .await
            .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Instances deleted within the last 30 days, newest first.
    #[tauri::command]
    pub async fn list_recently_deleted(
        app: tauri::AppHandle,
    ) -> LauncherResult<Vec<agora_game_minecraft::recently_deleted::RecentlyDeletedEntry>> {
        tokio::task::spawn_blocking(move || instances::list_recently_deleted(&app))
            .await
            .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Put a deleted instance back (under a free name if its id was reused).
    #[tauri::command]
    pub async fn restore_deleted_instance(
        app: tauri::AppHandle,
        entry_id: String,
    ) -> LauncherResult<agora_game_minecraft::recently_deleted::RestoreOutcome> {
        tokio::task::spawn_blocking(move || instances::restore_deleted_instance(&app, &entry_id))
            .await
            .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// "Delete now": send a deleted instance to the OS trash.
    #[tauri::command]
    pub async fn purge_deleted_instance(
        app: tauri::AppHandle,
        entry_id: String,
    ) -> LauncherResult<()> {
        tokio::task::spawn_blocking(move || instances::purge_deleted_instance(&app, &entry_id))
            .await
            .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Unlock a locked pack instance for manual mod management (§6.5).
    #[tauri::command]
    pub async fn unlock_instance(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<()> {
        instances::unlock_instance(&app, &instance_id).await
    }

    /// Lock an unlocked pack instance, discarding the lock snapshot.
    #[tauri::command]
    pub async fn lock_instance(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<()> {
        instances::lock_instance(&app, &instance_id).await
    }

    /// Rename an instance.
    #[tauri::command]
    pub async fn rename_instance(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        new_name: String,
    ) -> LauncherResult<()> {
        instances::rename_instance(&app, &instance_id, &new_name).await
    }

    /// Revert an unlocked instance to its lock snapshot.
    #[tauri::command]
    pub async fn revert_instance(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<()> {
        instances::revert_instance(&app, &instance_id).await
    }

    /// Run the pre-launch health scan on an instance. Returns a [`HealthReport`]
    /// with blockers (must resolve before launch) and warnings (may override).
    #[tauri::command]
    pub async fn check_instance_health(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<agora_game_minecraft::health::HealthReport> {
        let ctx = crate::core_context(&app)?;
        ctx.task_scheduler
            .run_blocking(
                agora_core::task_scheduler::BlockingPriority::UserInitiated,
                move || {
                    let sanitized = paths::sanitize_id(&instance_id);
                    let instance_dir = paths::instance_dir(&app, &sanitized).map_err(|e| {
                        LauncherError::Generic {
                            code: "ERR_INSTANCE_PATH".into(),
                            message: e.to_string(),
                        }
                    })?;
                    let mut manifest = load_manifest(&app, &sanitized)?;

                    // Parse jar dependency metadata here, where the user already
                    // expects a scan to take a moment, and let it populate the
                    // per-instance cache. Two things follow: the health check itself
                    // reasons about CURRENT jar declarations rather than whatever the
                    // manifest happened to record at install time, and every later
                    // dependency read (graph, disable plan, removal plan) hits a warm
                    // cache instead of re-opening every jar.
                    //
                    // Best-effort: a jar that will not parse is a health finding, not
                    // a reason to fail the whole check.
                    let _ = dependency_ops::refresh_installed_jar_metadata(
                        &app,
                        &sanitized,
                        &mut manifest.mods,
                    );

                    // Registry DB for curated known_conflicts — optional (Phase 3: never required)
                    let reg_path = paths::registry_db_path(&app).ok();

                    Ok(agora_game_minecraft::health::cached_health(
                        &instance_dir,
                        &manifest,
                        reg_path.as_deref(),
                        None,
                    ))
                },
            )
            .await
            .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Scan every local instance at background priority. The desktop shell calls
    /// this periodically to keep instance-card alerts current; pre-launch checks
    /// remain user-initiated and authoritative. The scan itself lives in core.
    #[tauri::command]
    pub async fn check_all_instance_health(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
    ) -> LauncherResult<Vec<InstanceHealthScanResult>> {
        let ctx = crate::core_context(&app)?;
        let worker_ctx = ctx.clone();
        ctx.task_scheduler
            .run_blocking(
                agora_core::task_scheduler::BlockingPriority::Background,
                move || {
                    agora_game_minecraft::instance_service::InstanceService::new(worker_ctx)
                        .health_scan_all()
                },
            )
            .await
            .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Copy a user-selected image into an unlocked modpack instance.
    #[tauri::command]
    pub async fn set_custom_instance_icon(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        source_path: String,
    ) -> LauncherResult<String> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_core::icon::set_instance_icon(
                &ctx,
                &instance_id,
                std::path::Path::new(&source_path),
            )
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Copy a user-selected image into an unlocked instance's installed mod icons.
    #[tauri::command]
    pub async fn set_custom_mod_icon(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        filename: String,
        source_path: String,
    ) -> LauncherResult<String> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_core::icon::set_mod_icon(
                &ctx,
                &instance_id,
                &filename,
                std::path::Path::new(&source_path),
            )
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Read an Agora-owned custom icon as a data URL for the WebView.
    #[tauri::command]
    pub async fn get_custom_icon(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        target: String,
        filename: Option<String>,
    ) -> LauncherResult<Option<String>> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_core::icon::get_custom_icon(&ctx, &instance_id, &target, filename.as_deref())
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    // ---------------------------------------------------------------------------
    // Minecraft version migration report
    // ---------------------------------------------------------------------------

    /// "Can this instance move to the next Minecraft version, and what breaks?"
    ///
    /// Read-only: it classifies every installed item against the target version and
    /// reports. Executing the migration is a normal install transaction and is a
    /// separate, explicit step.
    #[tauri::command]
    pub async fn get_migration_report(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        target_version: String,
    ) -> LauncherResult<agora_game_minecraft::migration_report::MigrationReport> {
        let sanitized = paths::sanitize_id(&instance_id);
        let ctx = crate::core_context(&app)?;
        agora_game_minecraft::migration_report::MigrationService::new(ctx)
            .report_for_instance(&sanitized, &target_version)
            .await
    }

    // ---------------------------------------------------------------------------
    // Launch wrapper command
    // ---------------------------------------------------------------------------

    /// Set (or clear, with an empty string) the command the game is launched under.
    ///
    /// Stored in the manifest's `user_preferences` so it travels with an exported
    /// instance and needs no migration. Validated here by parsing it the same way
    /// the launcher will, so a malformed quote is rejected while the user is
    /// looking at the field rather than at a failed launch.
    #[tauri::command]
    pub async fn set_instance_wrapper_command(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        wrapper: String,
    ) -> LauncherResult<()> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::instance_service::InstanceService::new(ctx)
                .set_wrapper_command(&instance_id, &wrapper)
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Set the commands run around a direct launch and the game's extra
    /// environment variables. Blank values clear them.
    #[tauri::command]
    pub async fn set_instance_launch_hooks(
        app: tauri::AppHandle,
        instance_id: String,
        pre_launch: String,
        post_exit: String,
        env: std::collections::BTreeMap<String, String>,
    ) -> LauncherResult<()> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::instance_service::InstanceService::new(ctx).set_launch_hooks(
                &instance_id,
                &pre_launch,
                &post_exit,
                env,
            )
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Share this instance's game settings and/or server list with other instances.
    #[tauri::command]
    pub async fn set_instance_sharing(
        app: tauri::AppHandle,
        instance_id: String,
        options: bool,
        servers: bool,
    ) -> LauncherResult<()> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::instance_service::InstanceService::new(ctx).set_sharing(
                &instance_id,
                options,
                servers,
            )
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Save this instance's notes; blank clears them.
    #[tauri::command]
    pub async fn set_instance_notes(
        app: tauri::AppHandle,
        instance_id: String,
        notes: String,
    ) -> LauncherResult<()> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::instance_service::InstanceService::new(ctx)
                .set_notes(&instance_id, &notes)
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Instance id to group name, for laying out My Instances.
    #[tauri::command]
    pub async fn list_instance_groups(
        app: tauri::AppHandle,
    ) -> LauncherResult<std::collections::BTreeMap<String, String>> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::instance_service::InstanceService::new(ctx).groups()
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// File an instance under a group, or ungroup it with `None`.
    #[tauri::command]
    pub async fn set_instance_group(
        app: tauri::AppHandle,
        instance_id: String,
        group: Option<String>,
    ) -> LauncherResult<()> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::instance_service::InstanceService::new(ctx)
                .set_group(&instance_id, group.as_deref())
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Set or clear (both `None`) this instance's fixed game window size.
    #[tauri::command]
    pub async fn set_instance_window_size(
        app: tauri::AppHandle,
        instance_id: String,
        width: Option<u32>,
        height: Option<u32>,
    ) -> LauncherResult<()> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::instance_service::InstanceService::new(ctx)
                .set_window_size(&instance_id, width.zip(height))
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    // ---------------------------------------------------------------------------
    // Desktop shortcuts
    // ---------------------------------------------------------------------------

    /// Create a desktop shortcut that launches one instance directly.
    ///
    /// The shortcut targets this executable with `--launch <id>`; the
    /// single-instance plugin forwards that to an already-running Agora, so
    /// clicking it either starts the app on that instance or tells the open app to
    /// launch it. OS mechanism, so it lives in the adapter rather than core.
    #[tauri::command]
    pub async fn create_desktop_shortcut(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        display_name: String,
    ) -> LauncherResult<String> {
        let sanitized = paths::sanitize_id(&instance_id);
        if sanitized.is_empty() {
            return Err(LauncherError::Generic {
                code: "ERR_INVALID_INSTANCE".into(),
                message: "Instance ID is empty or invalid.".into(),
            });
        }
        let exe = std::env::current_exe().map_err(|e| LauncherError::Generic {
            code: "ERR_SHORTCUT".into(),
            message: format!("Cannot locate the Agora executable: {e}"),
        })?;
        let desktop = dirs::desktop_dir().ok_or_else(|| LauncherError::Generic {
            code: "ERR_SHORTCUT".into(),
            message: "Could not find your Desktop folder.".into(),
        })?;
        // The label is user-supplied and becomes a filename; keep it to characters
        // that are safe on every platform rather than trusting it.
        let label: String = display_name
            .chars()
            .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
            .collect();
        let label = label.trim();
        let label = if label.is_empty() { &sanitized } else { label };
        let _ = &app;

        let shortcut = create_shortcut_file(&desktop, label, &exe, &sanitized)?;
        Ok(shortcut.to_string_lossy().into_owned())
    }

    /// Escape a value for interpolation into a PowerShell single-quoted string.
    ///
    /// PowerShell escapes a literal `'` by doubling it. Nothing else is special
    /// inside single quotes — `$`, backticks and backslashes are all literal —
    /// so this is the whole rule.
    #[cfg(windows)]
    fn ps_single_quote(value: &str) -> String {
        value.replace('\'', "''")
    }

    #[cfg(windows)]
    fn create_shortcut_file(
        desktop: &std::path::Path,
        label: &str,
        exe: &std::path::Path,
        instance_id: &str,
    ) -> LauncherResult<std::path::PathBuf> {
        let target = desktop.join(format!("{label}.lnk"));
        // A .lnk is a COM structure, not a text file. Rather than take a COM
        // dependency for one feature, drive the shell's own scripting object.
        //
        // Every interpolated value is escaped for a PowerShell single-quoted
        // string. These are real paths, not constants: a user named O'Brien has an
        // apostrophe in their desktop path, which would otherwise close the quote
        // and leave the rest of their folder name parsed as code.
        let script = format!(
            "$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{}');\
             $s.TargetPath='{}';$s.Arguments='--launch {}';\
             $s.WorkingDirectory='{}';$s.Save()",
            ps_single_quote(&target.display().to_string()),
            ps_single_quote(&exe.display().to_string()),
            ps_single_quote(instance_id),
            ps_single_quote(&exe.parent().unwrap_or(desktop).display().to_string()),
        );
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .map_err(|e| LauncherError::Generic {
                code: "ERR_SHORTCUT".into(),
                message: format!("Could not create the shortcut: {e}"),
            })?;
        if !output.status.success() {
            return Err(LauncherError::Generic {
                code: "ERR_SHORTCUT".into(),
                message: format!(
                    "Could not create the shortcut: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }
        Ok(target)
    }

    #[cfg(not(windows))]
    fn create_shortcut_file(
        desktop: &std::path::Path,
        label: &str,
        exe: &std::path::Path,
        instance_id: &str,
    ) -> LauncherResult<std::path::PathBuf> {
        let target = desktop.join(format!("{label}.desktop"));
        let contents = format!(
            "[Desktop Entry]\nType=Application\nName={label}\nExec=\"{}\" --launch {instance_id}\nTerminal=false\nCategories=Game;\n",
            exe.display()
        );
        std::fs::write(&target, contents).map_err(|e| LauncherError::Generic {
            code: "ERR_SHORTCUT".into(),
            message: format!("Could not write the shortcut: {e}"),
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A .desktop launcher must be executable or the desktop refuses it.
            let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755));
        }
        Ok(target)
    }

    // ---------------------------------------------------------------------------
    // Minecraft version migration — execution
    // ---------------------------------------------------------------------------

    /// Plan a migration without performing it.
    ///
    /// The plan's `blockers` list is what the user is being asked to accept: mods
    /// that will be left at their current version. Nothing is changed here.
    #[tauri::command]
    pub async fn plan_version_migration(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        target_version: String,
    ) -> LauncherResult<agora_game_minecraft::version_migration::MigrationPlan> {
        let sanitized = paths::sanitize_id(&instance_id);
        let ctx = crate::core_context(&app)?;
        agora_game_minecraft::version_migration::VersionMigrationService::new(ctx)
            .plan(&sanitized, &target_version)
            .await
            .map_err(|rejection| LauncherError::Generic {
                code: "ERR_MIGRATION_REJECTED".into(),
                message: rejection
                    .reasons
                    .iter()
                    .map(|reason| reason.message.clone())
                    .collect::<Vec<_>>()
                    .join("; "),
            })
    }

    /// Perform the migration.
    ///
    /// `acceptBlockers` must be the user's actual answer to the planned blockers —
    /// passing it blindly would turn "leave these mods behind" into a silent
    /// default, which is the thing the plan exists to prevent.
    #[tauri::command]
    pub async fn run_version_migration(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        target_version: String,
        accept_blockers: bool,
    ) -> LauncherResult<agora_game_minecraft::version_migration::MigrationOutcome> {
        let sanitized = paths::sanitize_id(&instance_id);
        let ctx = crate::core_context(&app)?;
        Ok(
            agora_game_minecraft::version_migration::VersionMigrationService::new(ctx)
                .migrate(&sanitized, &target_version, accept_blockers)
                .await,
        )
    }

    // ---------------------------------------------------------------------------
    // Instance templates
    // ---------------------------------------------------------------------------

    fn templates_root(app: &tauri::AppHandle) -> LauncherResult<std::path::PathBuf> {
        Ok(crate::core_context(app)?.paths.templates_root())
    }

    fn template_error(message: String) -> LauncherError {
        LauncherError::Generic {
            code: "ERR_TEMPLATE".into(),
            message,
        }
    }

    /// Files in an instance a template is allowed to capture, for the picker.
    #[tauri::command]
    pub async fn list_capturable_template_files(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<Vec<agora_game_minecraft::template_service::CapturableFile>> {
        let sanitized = paths::sanitize_id(&instance_id);
        let instance_dir =
            paths::instance_dir(&app, &sanitized).map_err(|e| LauncherError::Generic {
                code: "ERR_PATH".into(),
                message: e.to_string(),
            })?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::template_service::list_capturable_files(&instance_dir)
        })
        .await
        .map_err(|e| template_error(format!("Template scan task failed: {e}")))?
        .map_err(template_error)
    }

    #[tauri::command]
    pub async fn list_instance_templates(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
    ) -> LauncherResult<Vec<agora_game_minecraft::template_service::InstanceTemplate>> {
        let root = templates_root(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::template_service::list_templates(&root)
        })
        .await
        .map_err(|e| template_error(format!("Template listing task failed: {e}")))?
        .map_err(template_error)
    }

    #[tauri::command]
    pub async fn create_instance_template(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        name: String,
        description: Option<String>,
        jvm: Option<agora_game_minecraft::template_service::TemplateJvm>,
        source_instance_id: Option<String>,
        selected_paths: Vec<String>,
    ) -> LauncherResult<agora_game_minecraft::template_service::InstanceTemplate> {
        let ctx = crate::core_context(&app)?;
        let request = agora_game_minecraft::instance_service::CaptureTemplateRequest {
            name,
            description,
            jvm: jvm.unwrap_or_default(),
            source_instance_id,
            selected_paths,
        };
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::instance_service::InstanceService::new(ctx)
                .capture_template(request)
        })
        .await
        .map_err(|e| template_error(format!("Template capture task failed: {e}")))?
    }

    #[tauri::command]
    pub async fn update_instance_template(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        template_id: String,
        name: Option<String>,
        description: Option<Option<String>>,
        jvm: Option<agora_game_minecraft::template_service::TemplateJvm>,
    ) -> LauncherResult<agora_game_minecraft::template_service::InstanceTemplate> {
        let root = templates_root(&app)?;
        let now = chrono::Utc::now().to_rfc3339();
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::template_service::update_template(
                &root,
                &template_id,
                name.as_deref(),
                description,
                jvm,
                &now,
            )
        })
        .await
        .map_err(|e| template_error(format!("Template update task failed: {e}")))?
        .map_err(template_error)
    }

    #[tauri::command]
    pub async fn delete_instance_template(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        template_id: String,
    ) -> LauncherResult<()> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::instance_service::InstanceService::new(ctx)
                .delete_template(&template_id)
        })
        .await
        .map_err(|e| template_error(format!("Template delete task failed: {e}")))?
    }

    /// Apply a template's captured files onto an existing instance.
    ///
    /// Separate from instance creation so a user can retrofit a template onto an
    /// instance they already have.
    #[tauri::command]
    pub async fn apply_instance_template(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        template_id: String,
    ) -> LauncherResult<agora_game_minecraft::instance_service::TemplateApplyOutcome> {
        let root = templates_root(&app)?;
        let ctx = crate::core_context(&app)?;
        // Core owns the whole operation: the lock, the undo snapshot, the ordering
        // of the file and database halves, and the rollback.
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::instance_service::InstanceService::new(ctx).apply_template(
                &instance_id,
                &root,
                &template_id,
            )
        })
        .await
        .map_err(|e| template_error(format!("Template apply task failed: {e}")))?
    }

    #[tauri::command]
    pub async fn clone_instance_cmd(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        new_name: String,
        prefs: agora_game_minecraft::clone::ClonePrefs,
    ) -> LauncherResult<String> {
        let request = agora_game_minecraft::instance_service::CloneRequest {
            source_instance_id: instance_id,
            new_name,
            prefs,
        };
        let ctx = crate::core_context(&app)?;
        let service = agora_game_minecraft::instance_service::InstanceService::new(ctx);
        let row = service.clone(request).await?;
        Ok(row.instance_id)
    }

    /// The interrupted changes left in an instance folder, read-only (MASTER_SPEC §32.11). An
    /// instance with one refuses changes until it is settled.
    #[tauri::command]
    pub async fn instance_recovery_status(
        app: tauri::AppHandle,
        instance_id: String,
    ) -> LauncherResult<Vec<agora_core::instance_recovery::Pending>> {
        let ctx = crate::core_context(&app)?;
        agora_core::instance_recovery::pending(&ctx, &instance_id)
    }

    /// Settle an instance's interrupted change again, and with `keep_aside`, move what is still
    /// unsettled into the instance's `.agora/moved-aside/` folder (deleting nothing).
    #[tauri::command]
    pub async fn instance_recovery_resolve(
        app: tauri::AppHandle,
        instance_id: String,
        keep_aside: bool,
    ) -> LauncherResult<agora_core::instance_recovery::Resolution> {
        let ctx = crate::core_context(&app)?;
        tauri::async_runtime::spawn_blocking(move || {
            agora_core::instance_recovery::resolve(&ctx, &instance_id, keep_aside)
        })
        .await
        .map_err(|error| {
            agora_core::error::LauncherError::generic(
                agora_core::error_code::ErrorCode::RecoveryRefused,
                format!("resolving the interrupted change stopped: {error}"),
            )
        })?
    }
}
