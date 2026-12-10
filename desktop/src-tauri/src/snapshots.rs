use crate::error::{LauncherError, LauncherResult};
use crate::paths;
use crate::state::LauncherState;
use std::path::Path;

/// Reuse the current LKG archive when tracked content is unchanged. The
/// snapshot layer reuses hashes for files whose metadata is unchanged and only
/// reads changed files on the reconcile path.
#[allow(dead_code)]
fn create_or_reuse_prelaunch_snapshot(instance_dir: &Path, label: &str) -> Result<String, String> {
    let lkg = agora_core::lkg::read_lkg_state(instance_dir)?;
    if let Some(snapshot_id) = lkg.current_lkg_snapshot_id {
        if agora_core::snapshot::snapshot_matches_live_incremental(
            instance_dir,
            &snapshot_id,
            agora_game_minecraft::snapshot_scope::tracked_entries(),
        )
        .unwrap_or(false)
        {
            return Ok(snapshot_id);
        }
    }
    agora_core::snapshot::create_snapshot(
        instance_dir,
        Some(label),
        agora_game_minecraft::snapshot_scope::tracked_entries(),
    )
    .map(|snapshot| snapshot.id)
}

// ---------------------------------------------------------------------------
// Phase 6: Instance lifecycle — snapshots, loadouts, import, clone, export
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Serialize)]
pub struct SnapshotView {
    #[serde(flatten)]
    pub snapshot: agora_core::snapshot::Snapshot,
    /// The recorded origin, or for older snapshots the one inferred from the
    /// label, so the UI never has to guess.
    pub effective_origin: agora_core::snapshot::SnapshotOrigin,
    pub is_lkg: bool,
    pub is_current_lkg: bool,
    pub is_pre_restore: bool,
}

#[tauri::command]
pub async fn list_snapshots(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
) -> LauncherResult<Vec<SnapshotView>> {
    let sanitized = paths::sanitize_id(&instance_id);
    let instance_dir =
        paths::instance_dir(&app, &sanitized).map_err(|e| LauncherError::Generic {
            code: "ERR_PATH".into(),
            message: e.to_string(),
        })?;
    tokio::task::spawn_blocking(move || {
        let snapshots = agora_core::snapshot::list_snapshots(&instance_dir)?;
        let lkg = agora_core::lkg::read_lkg_state(&instance_dir)?;
        Ok::<_, String>(
            snapshots
                .into_iter()
                .map(|snapshot| {
                    let is_current_lkg = lkg.current_lkg_snapshot_id.as_ref() == Some(&snapshot.id);
                    let is_lkg = is_current_lkg || lkg.promoted_snapshot_ids.contains(&snapshot.id);
                    let is_pre_restore = snapshot
                        .label
                        .as_deref()
                        .is_some_and(|label| label.starts_with("pre-restore-"));
                    SnapshotView {
                        effective_origin: snapshot.effective_origin(),
                        snapshot,
                        is_lkg,
                        is_current_lkg,
                        is_pre_restore,
                    }
                })
                .collect(),
        )
    })
    .await
    .map_err(|e| LauncherError::Generic {
        code: "ERR_SNAPSHOT_TASK".into(),
        message: format!("Snapshot listing task failed: {e}"),
    })?
    .map_err(|e| LauncherError::Generic {
        code: "ERR_SNAPSHOT".into(),
        message: e,
    })
}

#[tauri::command]
pub async fn create_snapshot(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    label: Option<String>,
) -> LauncherResult<agora_core::snapshot::Snapshot> {
    let sanitized = paths::sanitize_id(&instance_id);
    let ctx = crate::core_context(&app)?;
    // Locking, launch exclusion, and retention all live in the core service,
    // so the CLI and MCP adapters get exactly the same guarantees.
    let scheduler = ctx.task_scheduler.clone();
    scheduler
        .run_blocking(
            agora_core::task_scheduler::BlockingPriority::UserInitiated,
            move || {
                agora_core::snapshot_service::SnapshotService::new(ctx.clone())
                    .create(&sanitized, label.as_deref())
            },
        )
        .await
        .map_err(|e| LauncherError::Generic {
            code: "ERR_SNAPSHOT_TASK".into(),
            message: format!("Snapshot creation task failed: {e}"),
        })?
}

#[tauri::command]
pub async fn restore_snapshot(
    app: tauri::AppHandle,
    state: tauri::State<'_, LauncherState>,
    instance_id: String,
    snapshot_id: String,
    // Restore a game instance even though its game is running, after the
    // player confirmed the warning. `None` and `false` both refuse.
    force: Option<bool>,
) -> LauncherResult<agora_core::snapshot::RestoreOutcome> {
    let sanitized = paths::sanitize_id(&instance_id);

    // In-process state gives a faster, friendlier refusal for the common case.
    // It is *not* the authority: it cannot see a game started by another
    // process, and it is released before the work begins. The core service
    // holds the instance lock and checks the durable runtime lease.
    {
        let shared = state.lock().await;
        let direct_active = shared
            .running_processes
            .values()
            .any(|process| process.instance_id == sanitized);
        let launch_active = shared.launch_reservations.contains(&sanitized);
        if !force.unwrap_or(false) && (direct_active || launch_active) {
            return Err(LauncherError::Generic {
                code: "ERR_INSTANCE_RUNNING".into(),
                message: "Stop the running game before restoring this instance.".into(),
            });
        }
    }

    let ctx = crate::core_context(&app)?;
    let scheduler = ctx.task_scheduler.clone();
    scheduler
        .run_blocking(
            agora_core::task_scheduler::BlockingPriority::UserInitiated,
            move || {
                agora_core::snapshot_service::SnapshotService::new(ctx.clone()).restore_forcing(
                    &sanitized,
                    &snapshot_id,
                    force.unwrap_or(false),
                )
            },
        )
        .await
        .map_err(|e| LauncherError::Generic {
            code: "ERR_RESTORE_TASK".into(),
            message: format!("Restore task failed: {e}"),
        })?
}

// ---------------------------------------------------------------------------
// Backup export / import
// ---------------------------------------------------------------------------

/// Write a snapshot out to a directory the user chose.
///
/// This is the $0 answer to cloud saves: the destination is any folder, so
/// pointing it at one Dropbox or OneDrive already syncs gets offsite backups
/// with no service behind them.
#[tauri::command]
pub async fn export_backup(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    snapshot_id: String,
    export_dir: String,
    with_bytes: Option<bool>,
) -> LauncherResult<String> {
    let ctx = crate::core_context(&app)?;
    let is_game = agora_core::game_instance::get(&ctx, &instance_id)
        .map_err(|error| LauncherError::Generic {
            code: "ERR_LOCAL_STATE_FAILED".into(),
            message: format!("cannot read instance '{instance_id}': {error}"),
        })?
        .is_some();
    if is_game {
        agora_core::backup::export_game_instance_backup(
            &ctx,
            &instance_id,
            &snapshot_id,
            std::path::Path::new(&export_dir),
            with_bytes.unwrap_or(false),
        )
        .await
    } else {
        agora_core::backup::export_instance_backup(
            &ctx,
            &instance_id,
            &snapshot_id,
            std::path::Path::new(&export_dir),
            agora_game_minecraft::snapshot_scope::tracked_entries(),
        )
        .await
    }
}

/// The bytes a game backup's content objects would add, so the page can show
/// the cost before the player asks to include them.
#[tauri::command]
pub async fn game_backup_bytes(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    snapshot_id: String,
) -> LauncherResult<u64> {
    let ctx = crate::core_context(&app)?;
    agora_core::backup::game_instance_backup_content_bytes(&ctx, &instance_id, &snapshot_id)
}

/// Read a backup artifact back into an instance.
///
/// The artifact is untrusted input — it may have come from another machine or
/// another person — so core validates the whole thing before a single byte
/// reaches the instance directory.
#[tauri::command]
pub async fn import_backup(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    artifact_path: String,
    fetch_missing: Option<bool>,
) -> LauncherResult<agora_core::snapshot::Snapshot> {
    let ctx = crate::core_context(&app)?;
    agora_core::backup::import_instance_backup_fetching(
        &ctx,
        &instance_id,
        std::path::Path::new(&artifact_path),
        fetch_missing.unwrap_or(false),
    )
    .await
}

/// What a backup import would need before it can be applied, so the page can
/// ask before downloading anything.
#[tauri::command]
pub async fn preview_backup_import(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    artifact_path: String,
) -> LauncherResult<agora_core::backup::BackupImportPreview> {
    let ctx = crate::core_context(&app)?;
    agora_core::backup::preview_backup_import(
        &ctx,
        &instance_id,
        std::path::Path::new(&artifact_path),
    )
}

/// Apply a retention policy, returning the snapshot ids that were removed.
#[tauri::command]
pub async fn apply_backup_retention(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    keep_last: Option<u32>,
    keep_days: Option<u32>,
) -> LauncherResult<Vec<String>> {
    let policy = agora_core::backup::BackupRetentionPolicy {
        keep_last,
        keep_days,
    };
    let ctx = crate::core_context(&app)?;
    let (evicted, collection) =
        agora_core::backup::apply_instance_retention_with_report(&ctx, &instance_id, policy)
            .await?;
    if let Some(report) = collection {
        crate::auth::log_line(&format!(
            "backup retention for {instance_id}: {}",
            report.summary()
        ));
    }
    Ok(evicted)
}

/// Delete a snapshot and run the instance's retention round. The reply says what the delete's own
/// collection did; the retention round is automatic housekeeping, so its report goes to the support
/// log rather than to the person who deleted one snapshot (MASTER_SPEC §32.8).
#[tauri::command]
pub async fn delete_snapshot(
    app: tauri::AppHandle,
    _state: tauri::State<'_, LauncherState>,
    instance_id: String,
    snapshot_id: String,
) -> LauncherResult<agora_core::content_store::collect::CollectOutcome> {
    let sanitized = paths::sanitize_id(&instance_id);
    let instance_dir =
        paths::instance_dir(&app, &sanitized).map_err(|e| LauncherError::Generic {
            code: "ERR_PATH".into(),
            message: e.to_string(),
        })?;
    tokio::task::spawn_blocking(move || -> LauncherResult<_> {
        let snapshot_error = |e: String| LauncherError::Generic {
            code: "ERR_SNAPSHOT".into(),
            message: e,
        };
        // Gone is its own answer, decided by looking (a caller that kept a pointer forgets it).
        if !agora_core::snapshot::snapshot_present(&instance_dir, &snapshot_id)
            .map_err(snapshot_error)?
        {
            return Err(agora_core::snapshot_service::snapshot_not_found(
                &snapshot_id,
            ));
        }
        let report = agora_core::snapshot::delete_snapshot_with_report(&instance_dir, &snapshot_id)
            .map_err(snapshot_error)?;
        log_snapshot_retention(&instance_dir, "after snapshot deletion");
        Ok(report.outcome())
    })
    .await
    .map_err(|e| LauncherError::Generic {
        code: "ERR_SNAPSHOT_TASK".into(),
        message: format!("Snapshot deletion task failed: {e}"),
    })?
}

pub(crate) fn log_snapshot_retention(instance_dir: &std::path::Path, reason: &str) {
    let summary = match agora_core::lkg::run_retention_with_report(instance_dir) {
        Ok(Some(report)) => report.summary(),
        Ok(None) => return,
        Err(error) => format!("failed: {error}"),
    };
    crate::auth::log_line(&format!(
        "snapshot retention {reason} for {}: {summary}",
        instance_dir.display()
    ));
}

/// Read the LKG marker for an instance, if any.
#[tauri::command]
pub async fn get_lkg_marker(
    app: tauri::AppHandle,
    instance_id: String,
) -> LauncherResult<Option<serde_json::Value>> {
    let sanitized = crate::paths::sanitize_id(&instance_id);
    let instance_dir = crate::paths::instance_dir(&app, &sanitized)
        .map_err(|_| LauncherError::LocalStateFailed)?;
    let lkg_path = instance_dir.join("lkg.json");
    if !lkg_path.is_file() {
        return Ok(None);
    }
    match std::fs::read_to_string(&lkg_path) {
        Ok(text) => {
            let value: serde_json::Value =
                serde_json::from_str(&text).map_err(|_| LauncherError::LocalStateFailed)?;
            Ok(Some(value))
        }
        Err(_) => Ok(None),
    }
}

/// Detect drift between a snapshot's file index and the current instance state.
#[tauri::command]
pub async fn detect_drift(
    app: tauri::AppHandle,
    instance_id: String,
    snapshot_id: String,
) -> LauncherResult<serde_json::Value> {
    let sanitized = crate::paths::sanitize_id(&instance_id);
    let ctx = crate::core_context(&app)?;
    // A game instance has no Minecraft folder list: compare its declared state
    // files and rules instead.
    if let Some(record) = agora_core::game_instance::get(&ctx, &sanitized).map_err(|error| {
        LauncherError::Generic {
            code: "ERR_LOCAL_STATE_FAILED".into(),
            message: format!("cannot read instance '{sanitized}': {error}"),
        }
    })? {
        let definition = ctx
            .games
            .game(&record.game)
            .ok_or_else(|| LauncherError::Generic {
                code: "ERR_GAME_DEFINITION".into(),
                message: format!(
                    "the definition for game '{}' is not installed",
                    record.game.as_str()
                ),
            })?;
        let diff = agora_core::game_snapshot::diff_against_snapshot(
            &ctx,
            &sanitized,
            definition,
            &snapshot_id,
        )
        .map_err(|error| LauncherError::Generic {
            code: "ERR_DRIFT".into(),
            message: error,
        })?;
        return Ok(serde_json::to_value(&diff.files).unwrap_or_default());
    }

    let instance_dir = crate::paths::instance_dir(&app, &sanitized)
        .map_err(|_| LauncherError::LocalStateFailed)?;
    let snapshot_id_for_task = snapshot_id.clone();
    let (ref_files, current_files) = tokio::task::spawn_blocking(move || {
        let reference =
            agora_core::snapshot::snapshot_file_index(&instance_dir, &snapshot_id_for_task)?;
        let current = agora_core::snapshot::live_file_index(
            &instance_dir,
            agora_game_minecraft::snapshot_scope::tracked_entries(),
        )?;
        Ok::<_, String>((reference, current))
    })
    .await
    .map_err(|e| LauncherError::Generic {
        code: "ERR_DRIFT_TASK".into(),
        message: format!("Drift scan task failed: {e}"),
    })?
    .map_err(|e| LauncherError::Generic {
        code: "ERR_DRIFT".into(),
        message: e,
    })?;

    let diff = agora_core::lkg::compute_diff(&ref_files, &current_files, Some(snapshot_id), None);
    Ok(serde_json::to_value(&diff).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::create_or_reuse_prelaunch_snapshot;

    #[test]
    fn unchanged_prelaunch_state_reuses_current_lkg_snapshot() {
        let temp = temp_instance_dir();
        let first = create_or_reuse_prelaunch_snapshot(&temp, "first").unwrap();
        agora_core::lkg::record_launch_outcome(
            &temp,
            Some(&first),
            "launch-1",
            agora_core::lkg::LaunchOutcome::Success,
        )
        .unwrap();

        let reused = create_or_reuse_prelaunch_snapshot(&temp, "second").unwrap();
        assert_eq!(reused, first);
        assert_eq!(
            agora_core::snapshot::list_snapshots(&temp).unwrap().len(),
            1
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn changed_prelaunch_state_creates_a_new_snapshot() {
        let temp = temp_instance_dir();
        let first = create_or_reuse_prelaunch_snapshot(&temp, "first").unwrap();
        agora_core::lkg::record_launch_outcome(
            &temp,
            Some(&first),
            "launch-1",
            agora_core::lkg::LaunchOutcome::Success,
        )
        .unwrap();
        std::fs::write(temp.join("mods/changed.jar"), b"changed").unwrap();

        let second = create_or_reuse_prelaunch_snapshot(&temp, "second").unwrap();
        assert_ne!(second, first);
        assert_eq!(
            agora_core::snapshot::list_snapshots(&temp).unwrap().len(),
            2
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    fn temp_instance_dir() -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "agora-command-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(directory.join("mods")).unwrap();
        std::fs::write(directory.join("instance_manifest.json"), "{}").unwrap();
        directory
    }
}
