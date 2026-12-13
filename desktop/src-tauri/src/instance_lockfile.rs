use crate::error::{LauncherError, LauncherResult};
use crate::mod_install::{exports_folder, InstallProgressEmitter};
use crate::paths;
use crate::state::LauncherState;
use std::sync::Arc;

/// Compare a live instance with a lockfile without changing either.
#[tauri::command]
pub async fn verify_lockfile(
    app: tauri::AppHandle,
    instance_id: String,
    lockfile_json: String,
) -> LauncherResult<agora_game_minecraft::lockfile::DriftReport> {
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    let sanitized = crate::paths::sanitize_id(&instance_id);
    if sanitized.is_empty() || sanitized != instance_id {
        return Err(lockfile_error(
            "ERR_INVALID_INSTANCE",
            "The instance ID is invalid.",
        ));
    }
    let lockfile =
        agora_game_minecraft::lockfile::InstanceLockfile::parse_and_validate(&lockfile_json)
            .map_err(|error| lockfile_error("ERR_LOCKFILE_INVALID", error))?;
    let instance_dir = crate::paths::instance_dir(&app, &sanitized)
        .map_err(|error| lockfile_error("ERR_INSTANCE_PATH", error.to_string()))?;
    tokio::task::spawn_blocking(move || {
        let index = agora_core::snapshot::live_file_index(
            &instance_dir,
            agora_game_minecraft::snapshot_scope::tracked_entries(),
        )
        .map_err(|error| lockfile_error("ERR_DRIFT", error))?;
        let live_files = index
            .iter()
            .filter(|entry| {
                [
                    "mods/",
                    "resourcepacks/",
                    "shaderpacks/",
                    "datapacks/",
                    "saves/",
                ]
                .iter()
                .any(|prefix| entry.path.starts_with(prefix))
            })
            .map(|entry| (entry.path.clone(), entry.sha256.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut config = index
            .iter()
            .filter(|entry| entry.path.starts_with("config/"))
            .map(|entry| (entry.path.clone(), entry.sha256.clone()))
            .collect::<Vec<_>>();
        config.sort();
        let config_hash = if config.is_empty() {
            None
        } else {
            let bytes = serde_json::to_vec(&config)
                .map_err(|error| lockfile_error("ERR_CONFIG_HASH", error.to_string()))?;
            Some(hex::encode(Sha256::digest(bytes)))
        };
        Ok(agora_game_minecraft::lockfile::detect_drift(
            &lockfile,
            &live_files,
            config_hash.as_deref(),
        ))
    })
    .await
    .map_err(|error| lockfile_error("ERR_DRIFT_TASK", error.to_string()))?
}

/// Repair artifact drift against a validated lockfile: one recovery snapshot,
/// one transaction, then the lockfile's own metadata and a health gate. The
/// transaction is `agora_game_minecraft::lockfile_service`; this half is what
/// only the desktop has — the reserved instance and its progress events.
#[tauri::command]
pub async fn repair_lockfile(
    app: tauri::AppHandle,
    state: tauri::State<'_, LauncherState>,
    instance_id: String,
    lockfile_json: String,
) -> LauncherResult<agora_game_minecraft::install_pipeline::InstallOutcome> {
    let sanitized = paths::sanitize_id(&instance_id);
    if sanitized.is_empty() || sanitized != instance_id {
        return Err(lockfile_error(
            "ERR_INVALID_INSTANCE",
            "The instance ID is invalid.",
        ));
    }
    let lockfile =
        agora_game_minecraft::lockfile::InstanceLockfile::parse_and_validate(&lockfile_json)
            .map_err(|error| lockfile_error("ERR_LOCKFILE_INVALID", error))?;

    // One install transaction at a time per instance, as every other install
    // does, so a second install or a launch cannot interleave with this one.
    {
        let mut shared = state.lock().await;
        if !shared.active_install_instances.insert(sanitized.clone()) {
            return Err(lockfile_error(
                "ERR_INSTALL_ACTIVE",
                "Another install transaction is already active for this instance.",
            ));
        }
    }
    let reservation = InstallReservation {
        state: Arc::clone(&state),
        instance_id: sanitized.clone(),
        held: true,
    };
    let ctx = crate::core_context(&app)?;
    let reporter = InstallProgressEmitter { app: app.clone() };
    let registry_db = paths::registry_db_path(&app).ok();
    let restored = agora_game_minecraft::lockfile_service::restore_instance(
        &ctx,
        &sanitized,
        &lockfile,
        &reporter,
        registry_db.as_deref(),
        agora_game_minecraft::install_pipeline::RequestSource::Interactive,
        false,
    )
    .await;
    reservation.release().await;
    let report = restored?;
    if matches!(
        report.outcome,
        agora_game_minecraft::install_pipeline::InstallOutcome::Success { .. }
    ) {
        log_retention(app.clone(), sanitized, "after lockfile repair").await;
    }
    Ok(report.outcome)
}

/// Export a content-addressed lockfile for an instance.
#[tauri::command]
pub async fn export_lockfile(
    app: tauri::AppHandle,
    instance_id: String,
) -> LauncherResult<serde_json::Value> {
    let sanitized = crate::paths::sanitize_id(&instance_id);
    if sanitized.is_empty() || sanitized != instance_id {
        return Err(lockfile_error(
            "ERR_INVALID_INSTANCE",
            "The instance ID is invalid.",
        ));
    }
    tokio::task::spawn_blocking(move || export_lockfile_sync(&app, &sanitized))
        .await
        .map_err(|error| lockfile_error("ERR_LOCKFILE_TASK", error.to_string()))?
}

/// Save the lockfile text the user is looking at to a file they pick. `None` means they cancelled.
#[tauri::command]
pub async fn save_lockfile_export(
    app: tauri::AppHandle,
    instance_id: String,
    contents: String,
) -> LauncherResult<Option<String>> {
    let sanitized = crate::paths::sanitize_id(&instance_id);
    if sanitized.is_empty() || sanitized != instance_id {
        return Err(lockfile_error(
            "ERR_INVALID_INSTANCE",
            "The instance ID is invalid.",
        ));
    }
    validate_lockfile_text(&contents)?;
    let exports_dir = exports_folder(&app)?;
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Save lockfile")
        .set_directory(&exports_dir)
        .set_file_name(format!("{sanitized}.lockfile.json"))
        .add_filter("Lockfile", &["json"])
        .save_file()
        .await;
    let Some(handle) = picked else {
        return Ok(None);
    };
    let path = handle.path().to_path_buf();
    // Write beside the target and rename into place, so a failed save never
    // truncates a file the user agreed to replace.
    let tmp_path = agora_game_minecraft::export_service::tmp_sibling_path(&path);
    let written = std::fs::write(&tmp_path, contents.as_bytes()).map_err(|error| {
        lockfile_error(
            "ERR_LOCKFILE_SAVE",
            format!("Could not save the lockfile: {error}"),
        )
    });
    agora_game_minecraft::export_service::commit_tmp_file(&tmp_path, &path, written)?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

/// The text must parse as a JSON object before it reaches disk, so an edit that
/// broke the lockfile cannot be saved as one.
fn validate_lockfile_text(contents: &str) -> LauncherResult<()> {
    match serde_json::from_str::<serde_json::Value>(contents) {
        Ok(serde_json::Value::Object(_)) => Ok(()),
        _ => Err(lockfile_error(
            "ERR_LOCKFILE_INVALID",
            "The lockfile text is not valid. Fix it or export it again, then save.",
        )),
    }
}

#[cfg(test)]
mod lockfile_save_tests {
    use super::validate_lockfile_text;

    #[test]
    fn accepts_a_json_object() {
        assert!(validate_lockfile_text(r#"{"formatVersion":1}"#).is_ok());
    }

    #[test]
    fn rejects_empty_whitespace_and_non_object_json() {
        for hostile in [
            "",
            "   \n",
            "[]",
            "null",
            "\"text\"",
            "42",
            "{",
            "{\"a\":1} trailing",
        ] {
            assert!(
                validate_lockfile_text(hostile).is_err(),
                "accepted {hostile:?}"
            );
        }
    }
}

fn export_lockfile_sync(
    app: &tauri::AppHandle,
    instance_id: &str,
) -> LauncherResult<serde_json::Value> {
    use agora_game_minecraft::lockfile::{
        InstanceLockfile, LockedArtifact, LockedInstance, LockedLoader,
    };
    use sha2::{Digest, Sha256};

    let instance_dir = crate::paths::instance_dir(app, instance_id)
        .map_err(|error| lockfile_error("ERR_INSTANCE_PATH", error.to_string()))?;
    let manifest_path = crate::paths::instance_manifest_path(app, instance_id)
        .map_err(|error| lockfile_error("ERR_INSTANCE_PATH", error.to_string()))?;
    let manifest_bytes = std::fs::read(&manifest_path)
        .map_err(|error| lockfile_error("ERR_MANIFEST_READ", error.to_string()))?;
    let manifest: agora_core::models::InstanceManifest =
        serde_json::from_slice(&manifest_bytes) // allow-raw-instance-manifest
            .map_err(|error| lockfile_error("ERR_MANIFEST_PARSE", error.to_string()))?;
    let manifest_sha256 = hex::encode(Sha256::digest(&manifest_bytes));

    let loader = crate::loader_manifests::find_entry(
        &manifest.loader,
        &manifest.minecraft_version,
        &manifest.loader_version,
    );
    let locked_loader = LockedLoader {
        source_url: loader.as_ref().map(|entry| entry.source_url.clone()),
        sha256: loader.as_ref().map(|entry| {
            crate::loader_manifests::strip_sha_prefix(&entry.sha256).to_ascii_lowercase()
        }),
    };

    let mut artifacts = Vec::new();
    for installed in manifest
        .mods
        .iter()
        .chain(manifest.resourcepacks.iter())
        .chain(manifest.shaders.iter())
        .chain(manifest.datapacks.iter())
        .chain(manifest.worlds.iter())
    {
        let content_type = normalize_lock_content_type(&installed.content_type).to_string();
        let probe = LockedArtifact {
            filename: installed.filename.clone(),
            content_type: content_type.clone(),
            registry_id: installed.registry_id.clone(),
            modrinth_id: installed.modrinth_id.clone(),
            source: installed.source.clone(),
            source_url: installed.source_url.clone(),
            version: installed.version.clone(),
            sha256: installed.sha256.clone(),
            enabled: installed.enabled,
            unresolved_reason: None,
        };
        let live_path = instance_dir.join(agora_game_minecraft::lockfile::artifact_path(&probe));
        let (sha256, missing) = match hash_file_sha256(&live_path) {
            Ok(hash) => (hash, None),
            Err(error) => {
                let fallback = if valid_sha256(&installed.sha256) {
                    installed.sha256.to_ascii_lowercase()
                } else {
                    "0".repeat(64)
                };
                (
                    fallback,
                    Some(format!("Live artifact could not be read: {error}")),
                )
            }
        };
        let unresolved_reason = match (missing, installed.source_url.as_deref()) {
            (Some(reason), _) => Some(reason),
            (None, None) => {
                Some("No reproducible source URL is recorded for this artifact.".into())
            }
            (None, Some(_)) => None,
        };
        artifacts.push(LockedArtifact {
            sha256,
            unresolved_reason,
            ..probe
        });
    }

    let mut config_index = agora_core::snapshot::live_file_index(
        &instance_dir,
        agora_game_minecraft::snapshot_scope::tracked_entries(),
    )
    .map_err(|error| lockfile_error("ERR_CONFIG_HASH", error))?
    .into_iter()
    .filter(|entry| entry.path.starts_with("config/"))
    .map(|entry| (entry.path, entry.sha256))
    .collect::<Vec<_>>();
    config_index.sort();
    let config_hash = if config_index.is_empty() {
        None
    } else {
        let bytes = serde_json::to_vec(&config_index)
            .map_err(|error| lockfile_error("ERR_CONFIG_HASH", error.to_string()))?;
        Some(hex::encode(Sha256::digest(bytes)))
    };

    let lockfile = InstanceLockfile::new(
        LockedInstance {
            name: manifest.name,
            minecraft_version: manifest.minecraft_version,
            loader: manifest.loader,
            loader_version: manifest.loader_version,
            is_locked: manifest.is_locked,
            user_preferences: manifest.user_preferences,
        },
        artifacts,
        locked_loader,
        manifest_sha256,
        config_hash,
    )
    .map_err(|error| lockfile_error("ERR_LOCKFILE_EXPORT", error))?;
    serde_json::to_value(lockfile)
        .map_err(|error| lockfile_error("ERR_LOCKFILE_EXPORT", error.to_string()))
}

/// Import a lockfile by creating a fresh instance and installing exactly its
/// artifacts. The transaction is `agora_game_minecraft::lockfile_service`; a
/// failure there removes the partial clone and names what could not be
/// reproduced.
#[tauri::command]
pub async fn import_lockfile(
    app: tauri::AppHandle,
    lockfile_json: String,
) -> LauncherResult<String> {
    let lockfile =
        agora_game_minecraft::lockfile::InstanceLockfile::parse_and_validate(&lockfile_json)
            .map_err(|error| lockfile_error("ERR_LOCKFILE_INVALID", error))?;
    let ctx = crate::core_context(&app)?;
    let reporter = InstallProgressEmitter { app: app.clone() };
    let registry_db = paths::registry_db_path(&app).ok();
    let instance_id = agora_game_minecraft::lockfile_service::import_instance(
        &ctx,
        &lockfile,
        &reporter,
        registry_db.as_deref(),
        &|instance_id| crate::instances::create_progress_sink(&app, instance_id),
        false,
    )
    .await?;
    log_retention(app.clone(), instance_id.clone(), "after lockfile import").await;
    Ok(instance_id)
}

/// Snapshot retention for an instance a lockfile operation just changed, off
/// the async worker.
async fn log_retention<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    instance_id: String,
    reason: &'static str,
) {
    let Ok(instance_dir) = paths::instance_dir(&app, &instance_id) else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || {
        crate::snapshots::log_snapshot_retention(&instance_dir, reason);
    })
    .await;
}

/// Releases the instance's install reservation even if the transaction panics,
/// which is how the reservation has always been held for a lockfile change.
struct InstallReservation {
    state: Arc<tokio::sync::Mutex<crate::state::AppState>>,
    instance_id: String,
    held: bool,
}

impl InstallReservation {
    async fn release(mut self) {
        self.held = false;
        let mut shared = self.state.lock().await;
        shared.active_install_instances.remove(&self.instance_id);
    }
}

impl Drop for InstallReservation {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        if let Ok(mut shared) = self.state.try_lock() {
            shared.active_install_instances.remove(&self.instance_id);
        }
    }
}

fn normalize_lock_content_type(content_type: &str) -> &str {
    match content_type {
        "resourcepack" | "resourcepacks" => "resourcepack",
        "shader" | "shaderpack" | "shaderpacks" => "shader",
        "datapack" | "datapacks" => "datapack",
        "world" | "worlds" => "world",
        _ => "mod",
    }
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn hash_file_sha256(path: &std::path::Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file =
        std::fs::File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn lockfile_error(code: impl Into<String>, message: impl Into<String>) -> LauncherError {
    LauncherError::Generic {
        code: code.into(),
        message: message.into(),
    }
}
