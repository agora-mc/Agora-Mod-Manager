use crate::error::{LauncherError, LauncherResult};
use crate::instances::CreateInstanceRequest;
use crate::mod_install::{exports_folder, InstallActivityGuard, InstallProgressEmitter};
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

/// Repair artifact drift against a validated lockfile through one recovery
/// snapshot and one transaction. Locked instances remain blocked.
#[tauri::command]
pub async fn repair_lockfile(
    app: tauri::AppHandle,
    state: tauri::State<'_, LauncherState>,
    instance_id: String,
    lockfile_json: String,
) -> LauncherResult<agora_game_minecraft::install_pipeline::InstallOutcome> {
    use agora_game_minecraft::install_pipeline::{
        InstallAction, InstallIntent, OptionalDepsPolicy, PlanOverrides, PreparedPlan,
        RequestSource, ResolvedOperation,
    };
    use std::collections::BTreeSet;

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
    let instance_dir = paths::instance_dir(&app, &sanitized)
        .map_err(|error| lockfile_error("ERR_INSTANCE_PATH", error.to_string()))?;

    let repair_dir = instance_dir.clone();
    let repair_lockfile = lockfile.clone();
    let (_manifest, _live_index, operations) = tokio::task::spawn_blocking(move || {
        let manifest_text = std::fs::read_to_string(repair_dir.join("instance_manifest.json"))
            .map_err(|error| lockfile_error("ERR_MANIFEST_READ", error.to_string()))?;
        let manifest: agora_core::models::InstanceManifest = serde_json::from_str(&manifest_text) // allow-raw-instance-manifest
            .map_err(|error| lockfile_error("ERR_MANIFEST_PARSE", error.to_string()))?;
        if manifest.minecraft_version != repair_lockfile.instance.minecraft_version
            || manifest.loader != repair_lockfile.instance.loader
            || manifest.loader_version != repair_lockfile.instance.loader_version
        {
            return Err(lockfile_error(
                "ERR_LOCKFILE_INSTANCE_MISMATCH",
                "Minecraft or loader versions differ; clone the lockfile instead of substituting versions.",
            ));
        }

        let live_index = agora_core::snapshot::live_file_index(&repair_dir, agora_game_minecraft::snapshot_scope::tracked_entries())
            .map_err(|error| lockfile_error("ERR_DRIFT", error))?;
        let live_hashes = live_index
            .iter()
            .map(|entry| (entry.path.clone(), entry.sha256.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let installed = manifest
            .mods
            .iter()
            .chain(manifest.resourcepacks.iter())
            .chain(manifest.shaders.iter())
            .chain(manifest.datapacks.iter())
            .chain(manifest.worlds.iter())
            .collect::<Vec<_>>();
        let mut operations = Vec::new();
        for artifact in &repair_lockfile.artifacts {
            if artifact.unresolved_reason.is_some() || artifact.source_url.is_none() {
                return Err(lockfile_error(
                    "ERR_LOCKFILE_UNRESOLVED",
                    format!("{} has no reproducible verified source.", artifact.filename),
                ));
            }
            let expected_path = agora_game_minecraft::lockfile::artifact_path(artifact);
            let in_sync = live_hashes
                .get(&expected_path)
                .map(|hash| hash.eq_ignore_ascii_case(&artifact.sha256))
                == Some(true);
            if in_sync {
                continue;
            }
            let resolved = resolved_lockfile_artifact(artifact)?;
            let existing = installed.iter().find(|entry| {
                artifact
                    .registry_id
                    .as_ref()
                    .zip(entry.registry_id.as_ref())
                    .map(|(left, right)| left.eq_ignore_ascii_case(right))
                    .unwrap_or(false)
                    || artifact
                        .modrinth_id
                        .as_ref()
                        .zip(entry.modrinth_id.as_ref())
                        .map(|(left, right)| left.eq_ignore_ascii_case(right))
                        .unwrap_or(false)
                    || (entry.filename == artifact.filename
                        && normalize_lock_content_type(&entry.content_type)
                            == normalize_lock_content_type(&artifact.content_type))
            });
            operations.push(if let Some(existing) = existing {
                ResolvedOperation::Update {
                    old_version_id: existing.version.clone().unwrap_or_else(|| "unknown".into()),
                    new_artifact: resolved,
                }
            } else {
                ResolvedOperation::Install { artifact: resolved }
            });
        }

        let expected_identities = repair_lockfile
            .artifacts
            .iter()
            .map(lockfile_identity)
            .collect::<BTreeSet<_>>();
        for entry in &installed {
            let identity = installed_lockfile_identity(entry);
            if !expected_identities.contains(&identity) {
                operations.push(ResolvedOperation::Remove {
                    target_filename: entry.filename.clone(),
                    reverse_dependents: Vec::new(),
                    content_type: Some(entry.content_type.clone()),
                });
            }
        }
        let expected_paths = repair_lockfile
            .artifacts
            .iter()
            .map(agora_game_minecraft::lockfile::artifact_path)
            .collect::<BTreeSet<_>>();
        for entry in &live_index {
            for (prefix, content_type) in &[
                ("mods/", "mod"),
                ("resourcepacks/", "resourcepack"),
                ("shaderpacks/", "shader"),
                ("datapacks/", "datapack"),
                ("saves/", "world"),
            ] {
                if let Some(filename) = entry.path.strip_prefix(prefix) {
                    if !filename.contains('/') && !expected_paths.contains(&entry.path) {
                        operations.push(ResolvedOperation::Remove {
                            target_filename: filename.to_string(),
                            reverse_dependents: Vec::new(),
                            content_type: Some((*content_type).into()),
                        });
                    }
                }
            }
        }
        Ok((manifest, live_index, operations))
    })
    .await
    .map_err(|e| lockfile_error("ERR_LOCKFILE_TASK", e.to_string()))??;

    let intent = InstallIntent {
        action: InstallAction::RepairLockfile {
            content_hash: lockfile.content_hash.clone(),
        },
        target_instance: sanitized.clone(),
        optional_deps: OptionalDepsPolicy::ExcludeAll,
        requested_by: RequestSource::Interactive,
        overrides: PlanOverrides::default(),
    };
    let ctx = crate::core_context(&app)?;
    let service = agora_game_minecraft::install_service::InstallService::new(ctx.clone());
    let reporter = InstallProgressEmitter { app: app.clone() };
    let plan = service
        .resolve_prepared(
            intent,
            PreparedPlan {
                operation: ResolvedOperation::Reconcile { operations },
                dependencies: Vec::new(),
                conflicts: Vec::new(),
                registry_revision: String::new(),
            },
            &reporter,
        )
        .await
        .map_err(|error| lockfile_error("ERR_LOCKFILE_PLAN", error.to_string()))?;

    // Store plan in core operation manager for cancellation tracking.
    let cancellation = ctx.operation_manager.insert_plan(
        plan.fingerprint.clone(),
        &plan.intent.target_instance.clone(),
        plan.clone(),
    );
    {
        let mut shared = state.lock().await;
        if !shared.active_install_instances.insert(sanitized.clone()) {
            return Err(lockfile_error(
                "ERR_INSTALL_ACTIVE",
                "Another install transaction is already active for this instance.",
            ));
        }
    }
    let guard = InstallActivityGuard {
        state: Arc::clone(&state),
        ctx,
        instance_id: sanitized.clone(),
        plan_id: plan.fingerprint.clone(),
    };
    let outcome = service.execute(&plan, &reporter, &cancellation).await;
    {
        let mut shared = state.lock().await;
        shared.active_install_instances.remove(&sanitized);
    }
    guard.disarm();
    if let agora_game_minecraft::install_pipeline::InstallOutcome::Success { snapshot_id, .. } =
        &outcome
    {
        let post_snapshot_id = snapshot_id.clone();
        let post_dir = instance_dir.clone();
        let post_lockfile = lockfile.clone();
        // Resolved out here: the health scan runs on a blocking worker that
        // cannot borrow the AppHandle, and it must use the SAME registry path
        // every other cached_health caller uses (see lockfile_health_report).
        let post_registry_db = paths::registry_db_path(&app).ok();
        let post_result = tokio::task::spawn_blocking(move || {
            if let Err(error) = apply_lockfile_metadata(&post_dir, &post_lockfile) {
                let restored = agora_core::snapshot::restore_snapshot(
                    &post_dir,
                    &post_snapshot_id,
                    agora_game_minecraft::snapshot_scope::tracked_entries(),
                );
                return Err(lockfile_error(
                    "ERR_LOCKFILE_FINALIZE",
                    format!(
                        "Lockfile metadata repair failed ({error}); restore result: {restored:?}"
                    ),
                ));
            }
            let report = lockfile_health_report(&post_dir, post_registry_db.as_deref())?;
            if !report.blockers.is_empty() {
                let restored = agora_core::snapshot::restore_snapshot(
                    &post_dir,
                    &post_snapshot_id,
                    agora_game_minecraft::snapshot_scope::tracked_entries(),
                );
                return match restored {
                    Ok(_) => Ok(
                        agora_game_minecraft::install_pipeline::InstallOutcome::HealthRollback {
                            health_report: report,
                            snapshot_id: post_snapshot_id.clone(),
                            warnings: Vec::new(),
                        },
                    ),
                    Err(error) => Err(lockfile_error(
                        "ERR_LOCKFILE_HEALTH_ROLLBACK",
                        format!("Repaired state has health blockers and rollback failed: {error}"),
                    )),
                };
            }
            crate::snapshots::log_snapshot_retention(&post_dir, "after lockfile repair");
            Ok(outcome.clone())
        })
        .await
        .map_err(|e| lockfile_error("ERR_LOCKFILE_TASK", e.to_string()))??;
        return Ok(post_result);
    }
    Ok(outcome)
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

/// Import a lockfile by creating a fresh instance and applying every artifact
/// through the verified transaction. Any failure removes the partial
/// clone and reports the exact unavailable or invalid artifact.
#[tauri::command]
pub async fn import_lockfile(
    app: tauri::AppHandle,
    lockfile_json: String,
) -> LauncherResult<String> {
    use agora_game_minecraft::install_pipeline::{
        ArtifactMetadata, ArtifactSource, BatchInstallItem, CancellationToken, HashAlgorithm,
        HashSpec, HashedValue, InstallAction, InstallIntent, OptionalDepsPolicy, PlanOverrides,
        PreparedPlan, RequestSource, ResolvedArtifact, ResolvedDownload, ResolvedOperation,
        SourceType,
    };
    use agora_game_minecraft::lockfile::InstanceLockfile;

    let lockfile = InstanceLockfile::parse_and_validate(&lockfile_json)
        .map_err(|error| lockfile_error("ERR_LOCKFILE_INVALID", error))?;
    let unresolved = lockfile
        .artifacts
        .iter()
        .filter_map(|artifact| {
            artifact
                .unresolved_reason
                .as_ref()
                .map(|reason| format!("{}: {}", artifact.filename, reason))
                .or_else(|| {
                    artifact
                        .source_url
                        .is_none()
                        .then(|| format!("{}: source URL is unavailable", artifact.filename))
                })
        })
        .collect::<Vec<_>>();
    if !unresolved.is_empty() {
        return Err(lockfile_error(
            "ERR_LOCKFILE_UNRESOLVED",
            format!(
                "The lockfile cannot be reproduced without substitution:\n{}",
                unresolved.join("\n")
            ),
        ));
    }

    if let Some(expected) = lockfile.loader.sha256.as_deref() {
        let loader = crate::loader_manifests::find_entry(
            &lockfile.instance.loader,
            &lockfile.instance.minecraft_version,
            &lockfile.instance.loader_version,
        )
        .ok_or_else(|| {
            lockfile_error(
                "ERR_LOADER_UNAVAILABLE",
                "The exact pinned loader is not available in this Agora build.",
            )
        })?;
        let actual = crate::loader_manifests::strip_sha_prefix(&loader.sha256);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(lockfile_error(
                "ERR_LOADER_HASH",
                "The pinned loader hash does not match the lockfile.",
            ));
        }
    }

    let base = crate::paths::sanitize_id(&lockfile.instance.name);
    let base = if base.is_empty() {
        "imported-instance"
    } else {
        base.as_str()
    };
    let mut instance_id = None;
    for _ in 0..32 {
        let candidate = format!("{}-{:08x}", base.trim_matches('-'), rand::random::<u32>());
        let candidate_dir = crate::paths::instance_dir(&app, &candidate)
            .map_err(|error| lockfile_error("ERR_INSTANCE_PATH", error.to_string()))?;
        if !candidate_dir.exists() {
            instance_id = Some(candidate);
            break;
        }
    }
    let instance_id = instance_id.ok_or_else(|| {
        lockfile_error(
            "ERR_INSTANCE_COLLISION",
            "Could not allocate a unique instance ID for the lockfile clone.",
        )
    })?;
    let explicit_memory = lockfile
        .instance
        .user_preferences
        .get("memoryMb")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| i64::try_from(value).ok());
    let memory = explicit_memory.unwrap_or(4096);
    let request = CreateInstanceRequest {
        name: lockfile.instance.name.clone(),
        instance_id: instance_id.clone(),
        minecraft_version: lockfile.instance.minecraft_version.clone(),
        loader: lockfile.instance.loader.clone(),
        loader_version: lockfile.instance.loader_version.clone(),
        // Pack-driven creates take the default template too; pack content is
        // written afterwards, so anything the pack ships wins over it.
        template_id: None,
        jvm_memory_mb: Some(memory),
        jvm_memory_mode: Some(
            if explicit_memory.is_some() {
                "manual"
            } else {
                "auto"
            }
            .into(),
        ),
        jvm_gc: None,
        jvm_custom_args: None,
        jvm_always_pre_touch: None,
        is_modpack: None,
        pack_icon_url: None,
    };
    crate::instances::create_instance(app.clone(), request).await?;

    let mut operations = Vec::new();
    let mut request_items = Vec::new();
    for artifact in &lockfile.artifacts {
        let source_type = if artifact.registry_id.is_some() {
            SourceType::Curated
        } else if artifact.modrinth_id.is_some() {
            SourceType::Modrinth
        } else {
            SourceType::Manual
        };
        let item_id = artifact
            .registry_id
            .clone()
            .or_else(|| artifact.modrinth_id.clone())
            .unwrap_or_else(|| artifact.filename.clone());
        let source_url = artifact.source_url.clone().expect("validated above");
        let resolved = ResolvedArtifact::Download(ResolvedDownload {
            item_id: item_id.clone(),
            version_id: artifact
                .version
                .clone()
                .unwrap_or_else(|| artifact.sha256.clone()),
            source: ArtifactSource::Download { url: source_url },
            hashes: HashSpec {
                values: vec![HashedValue {
                    algorithm: HashAlgorithm::Sha256,
                    value: artifact.sha256.clone(),
                }],
                ..Default::default()
            },
            size: 0,
            filename: artifact.filename.clone(),
            metadata: ArtifactMetadata {
                provider: None,
                source_type: source_type.clone(),
                registry_id: artifact.registry_id.clone(),
                modrinth_id: artifact.modrinth_id.clone(),
                content_type: artifact.content_type.clone(),
                version: artifact.version.clone(),
                download_strategy: None,
                pinned_host: None,
            },
        });
        operations.push(ResolvedOperation::Install { artifact: resolved });
        request_items.push(BatchInstallItem {
            source_type,
            item_id,
            candidate_version: artifact.version.clone(),
            content_type: Some(artifact.content_type.clone()),
        });
    }
    let intent = InstallIntent {
        action: InstallAction::BatchInstall {
            items: request_items,
        },
        target_instance: instance_id.clone(),
        optional_deps: OptionalDepsPolicy::ExcludeAll,
        requested_by: RequestSource::Interactive,
        overrides: PlanOverrides::default(),
    };
    let ctx = crate::core_context(&app)?;
    let service = agora_game_minecraft::install_service::InstallService::new(ctx);
    let instance_dir = crate::paths::instance_dir(&app, &instance_id)
        .map_err(|error| lockfile_error("ERR_INSTANCE_PATH", error.to_string()))?;
    let reporter = InstallProgressEmitter { app: app.clone() };
    let plan = match service
        .resolve_prepared(
            intent,
            PreparedPlan {
                operation: ResolvedOperation::BatchInstall { operations },
                dependencies: Vec::new(),
                conflicts: Vec::new(),
                registry_revision: String::new(),
            },
            &reporter,
        )
        .await
    {
        Ok(plan) => plan,
        Err(error) => {
            let _ = crate::instances::delete_instance(&app, &instance_id);
            return Err(lockfile_error("ERR_LOCKFILE_PLAN", error.to_string()));
        }
    };
    let outcome = service
        .execute(&plan, &reporter, &CancellationToken::new())
        .await;
    let snapshot_id = match outcome {
        agora_game_minecraft::install_pipeline::InstallOutcome::Success { snapshot_id, .. } => {
            snapshot_id
        }
        other => {
            let _ = crate::instances::delete_instance(&app, &instance_id);
            return Err(lockfile_error(
                "ERR_LOCKFILE_INSTALL",
                format!("Lockfile transaction did not complete: {other:?}"),
            ));
        }
    };

    let post_import_dir = instance_dir.clone();
    let post_import_lockfile = lockfile.clone();
    let metadata_result = tokio::task::spawn_blocking(move || {
        apply_lockfile_metadata(&post_import_dir, &post_import_lockfile)
    })
    .await
    .map_err(|e| lockfile_error("ERR_LOCKFILE_TASK", e.to_string()))?;

    if let Err(error) = metadata_result {
        let restore_dir = instance_dir.clone();
        let restore_snap = snapshot_id.clone();
        let restore_result = tokio::task::spawn_blocking(move || {
            agora_core::snapshot::restore_snapshot(
                &restore_dir,
                &restore_snap,
                agora_game_minecraft::snapshot_scope::tracked_entries(),
            )
        })
        .await
        .map_err(|e| lockfile_error("ERR_LOCKFILE_RESTORE", e.to_string()));
        let _ = crate::instances::delete_instance(&app, &instance_id);
        let message = match restore_result {
            Ok(Ok(_)) => format!("Could not finalize lockfile metadata; the clone was rolled back: {error}"),
            Ok(Err(restore_error)) => format!(
                "Could not finalize lockfile metadata and rollback failed: {error}; {restore_error}"
            ),
            Err(join_error) => format!(
                "Could not finalize lockfile metadata and restore task failed: {error}; {join_error}"
            ),
        };
        return Err(lockfile_error("ERR_LOCKFILE_FINALIZE", message));
    }

    let health_dir = instance_dir.clone();
    // Same registry path as every other cached_health caller — see
    // lockfile_health_report for why a None here poisoned the durable cache.
    let health_registry_db = paths::registry_db_path(&app).ok();
    let health = tokio::task::spawn_blocking(move || {
        lockfile_health_report(&health_dir, health_registry_db.as_deref())
    })
    .await
    .map_err(|e| lockfile_error("ERR_LOCKFILE_HEALTH_TASK", e.to_string()))??;
    if !health.blockers.is_empty() {
        let restore_dir = instance_dir.clone();
        let restore_snap = snapshot_id.clone();
        let restore_result = tokio::task::spawn_blocking(move || {
            agora_core::snapshot::restore_snapshot(
                &restore_dir,
                &restore_snap,
                agora_game_minecraft::snapshot_scope::tracked_entries(),
            )
        })
        .await
        .map_err(|e| lockfile_error("ERR_LOCKFILE_RESTORE", e.to_string()));
        let _ = crate::instances::delete_instance(&app, &instance_id);
        return Err(lockfile_error(
            "ERR_LOCKFILE_HEALTH",
            format!(
                "The reproduced state has health blockers and was discarded; restore result: {restore_result:?}"
            ),
        ));
    }
    if lockfile.instance.is_locked {
        if let Err(error) = crate::instances::lock_instance(&app, &instance_id).await {
            let restore_dir = instance_dir.clone();
            let restore_snap = snapshot_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                agora_core::snapshot::restore_snapshot(
                    &restore_dir,
                    &restore_snap,
                    agora_game_minecraft::snapshot_scope::tracked_entries(),
                )
            })
            .await;
            let _ = crate::instances::delete_instance(&app, &instance_id);
            return Err(error);
        }
    }
    {
        let retention_dir = instance_dir.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || {
            crate::snapshots::log_snapshot_retention(&retention_dir, "after lockfile import");
        })
        .await
        {
            crate::auth::log_line(&format!("snapshot retention task failed: {error}"));
        }
    }
    Ok(instance_id)
}

fn apply_lockfile_metadata(
    instance_dir: &std::path::Path,
    lockfile: &agora_game_minecraft::lockfile::InstanceLockfile,
) -> Result<(), String> {
    for artifact in lockfile
        .artifacts
        .iter()
        .filter(|artifact| !artifact.enabled)
    {
        let mut enabled = artifact.clone();
        enabled.enabled = true;
        let source = instance_dir.join(agora_game_minecraft::lockfile::artifact_path(&enabled));
        let target = instance_dir.join(agora_game_minecraft::lockfile::artifact_path(artifact));
        if target.is_file() && !source.exists() {
            continue;
        }
        if !source.is_file() {
            return Err(format!(
                "Expected imported artifact is missing: {}",
                source.display()
            ));
        }
        if target.exists() {
            return Err(format!(
                "Disabled target already exists: {}",
                target.display()
            ));
        }
        std::fs::rename(&source, &target)
            .map_err(|error| format!("Could not disable {}: {error}", artifact.filename))?;
    }

    let manifest_path = instance_dir.join("instance_manifest.json");
    let mut manifest = agora_core::helpers::read_manifest(&manifest_path)
        .map_err(|error| format!("Could not parse imported manifest: {error}"))?;
    manifest.is_locked = lockfile.instance.is_locked;
    manifest.user_preferences = lockfile.instance.user_preferences.clone();
    for entry in manifest
        .mods
        .iter_mut()
        .chain(manifest.resourcepacks.iter_mut())
        .chain(manifest.shaders.iter_mut())
        .chain(manifest.datapacks.iter_mut())
        .chain(manifest.worlds.iter_mut())
    {
        if let Some(locked) = lockfile.artifacts.iter().find(|artifact| {
            artifact.filename == entry.filename
                && normalize_lock_content_type(&artifact.content_type)
                    == normalize_lock_content_type(&entry.content_type)
        }) {
            entry.registry_id = locked.registry_id.clone();
            entry.modrinth_id = locked.modrinth_id.clone();
            entry.source = locked.source.clone();
            entry.source_url = locked.source_url.clone();
            entry.version = locked.version.clone();
            entry.sha256 = locked.sha256.clone();
            entry.enabled = locked.enabled;
        }
    }
    agora_core::helpers::atomic_write_manifest(&manifest_path, &manifest)
        .map_err(|error| format!("Could not commit imported manifest: {error}"))
}

/// Health for a lockfile finalize/rollback decision.
///
/// `registry_db_path` MUST be the same value the other `cached_health` callers
/// pass (`paths::registry_db_path(&app).ok()`). Two reasons, one of which is a
/// bug this signature exists to prevent:
///
///  - Correctness: the registry supplies the curated `known_conflicts` a scan
///    reasons about. Passing `None` silently graded a lockfile install against
///    a smaller rule set than a normal health check.
///  - Cache identity: `cached_health` derives its fingerprint from the registry
///    DB's metadata when present and from the literal `<no-registry>` when not,
///    so a `None` caller computes a DIFFERENT token for the same instance. The
///    in-memory cache is keyed by `(instance_dir, registry_db_path)` and hides
///    that, but the durable cache is one file per instance with no key — so the
///    odd caller out overwrote `.agora/health-report.json` with a token nobody
///    else could match, and the next app start paid a full re-scan of every
///    installed jar. Measured on a 136-mod pack: a fresh process went from
///    "durable report cache hit" to "cache miss, running full scan" purely
///    because a lockfile operation had run beforehand.
fn lockfile_health_report(
    instance_dir: &std::path::Path,
    registry_db_path: Option<&std::path::Path>,
) -> LauncherResult<agora_game_minecraft::health::HealthReport> {
    let manifest_path = instance_dir.join("instance_manifest.json");
    let manifest = agora_core::helpers::read_manifest(&manifest_path)
        .map_err(|error| lockfile_error("ERR_MANIFEST_PARSE", error.to_string()))?;
    Ok(agora_game_minecraft::health::cached_health(
        instance_dir,
        &manifest,
        registry_db_path,
        None,
    ))
}

fn resolved_lockfile_artifact(
    artifact: &agora_game_minecraft::lockfile::LockedArtifact,
) -> LauncherResult<agora_game_minecraft::install_pipeline::ResolvedArtifact> {
    use agora_game_minecraft::install_pipeline::{
        ArtifactMetadata, ArtifactSource, HashAlgorithm, HashSpec, HashedValue, ResolvedArtifact,
        ResolvedDownload, SourceType,
    };

    let source_type = if artifact.registry_id.is_some() {
        SourceType::Curated
    } else if artifact.modrinth_id.is_some() {
        SourceType::Modrinth
    } else {
        SourceType::Manual
    };
    let item_id = artifact
        .registry_id
        .clone()
        .or_else(|| artifact.modrinth_id.clone())
        .unwrap_or_else(|| artifact.filename.clone());
    let source_url = artifact.source_url.clone().ok_or_else(|| {
        lockfile_error(
            "ERR_LOCKFILE_UNRESOLVED",
            format!("{} has no reproducible source URL.", artifact.filename),
        )
    })?;
    Ok(ResolvedArtifact::Download(ResolvedDownload {
        item_id,
        version_id: artifact
            .version
            .clone()
            .unwrap_or_else(|| artifact.sha256.clone()),
        source: ArtifactSource::Download { url: source_url },
        hashes: HashSpec {
            values: vec![HashedValue {
                algorithm: HashAlgorithm::Sha256,
                value: artifact.sha256.clone(),
            }],
            ..Default::default()
        },
        size: 0,
        filename: artifact.filename.clone(),
        metadata: ArtifactMetadata {
            provider: None,
            source_type,
            registry_id: artifact.registry_id.clone(),
            modrinth_id: artifact.modrinth_id.clone(),
            content_type: artifact.content_type.clone(),
            version: artifact.version.clone(),
            download_strategy: None,
            pinned_host: None,
        },
    }))
}

fn lockfile_identity(artifact: &agora_game_minecraft::lockfile::LockedArtifact) -> String {
    artifact
        .registry_id
        .as_ref()
        .map(|id| format!("registry:{}", id.to_ascii_lowercase()))
        .or_else(|| {
            artifact
                .modrinth_id
                .as_ref()
                .map(|id| format!("modrinth:{}", id.to_ascii_lowercase()))
        })
        .unwrap_or_else(|| {
            format!(
                "file:{}:{}",
                normalize_lock_content_type(&artifact.content_type),
                artifact.filename.to_ascii_lowercase()
            )
        })
}

fn installed_lockfile_identity(artifact: &crate::models::InstalledMod) -> String {
    artifact
        .registry_id
        .as_ref()
        .map(|id| format!("registry:{}", id.to_ascii_lowercase()))
        .or_else(|| {
            artifact
                .modrinth_id
                .as_ref()
                .map(|id| format!("modrinth:{}", id.to_ascii_lowercase()))
        })
        .unwrap_or_else(|| {
            format!(
                "file:{}:{}",
                normalize_lock_content_type(&artifact.content_type),
                artifact.filename.to_ascii_lowercase()
            )
        })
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

#[cfg(test)]
mod tests {
    use super::{
        apply_lockfile_metadata, installed_lockfile_identity, lockfile_identity,
        normalize_lock_content_type,
    };

    #[test]
    fn lockfile_content_type_normalization_and_identity_are_stable() {
        assert_eq!(normalize_lock_content_type("resourcepacks"), "resourcepack");
        assert_eq!(normalize_lock_content_type("shaderpack"), "shader");
        assert_eq!(normalize_lock_content_type("worlds"), "world");
        let installed = test_installed_mod("example.jar", true);
        assert_eq!(installed_lockfile_identity(&installed), "registry:example");
        let locked = agora_game_minecraft::lockfile::LockedArtifact {
            filename: "example.jar".into(),
            content_type: "mod".into(),
            registry_id: Some("example".into()),
            modrinth_id: None,
            source: "registry".into(),
            source_url: Some("https://example.com/example.jar".into()),
            version: Some("1.0".into()),
            sha256: "ab".repeat(32),
            enabled: true,
            unresolved_reason: None,
        };
        assert_eq!(lockfile_identity(&locked), "registry:example");
    }

    #[test]
    fn apply_lockfile_metadata_disables_artifact_and_is_idempotent() {
        let directory = temp_instance_dir();
        std::fs::write(directory.join("mods/example.jar"), b"example").unwrap();
        let mut manifest: agora_core::models::InstanceManifest = serde_json::from_str(
            // allow-raw-instance-manifest
            &std::fs::read_to_string(directory.join("instance_manifest.json")).unwrap_or_default(),
        )
        .unwrap_or_else(|_| test_manifest());
        manifest.mods = vec![test_installed_mod("example.jar", true)];
        std::fs::write(
            directory.join("instance_manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let lockfile = agora_game_minecraft::lockfile::InstanceLockfile::new(
            agora_game_minecraft::lockfile::LockedInstance {
                name: "Test".into(),
                minecraft_version: "1.21.1".into(),
                loader: "fabric".into(),
                loader_version: "0.16.0".into(),
                is_locked: false,
                user_preferences: serde_json::json!({}),
            },
            vec![agora_game_minecraft::lockfile::LockedArtifact {
                filename: "example.jar".into(),
                content_type: "mod".into(),
                registry_id: Some("example".into()),
                modrinth_id: None,
                source: "registry".into(),
                source_url: Some("https://example.com/example.jar".into()),
                version: Some("1.0".into()),
                sha256: agora_core::download::sha256_hex(b"example"),
                enabled: false,
                unresolved_reason: None,
            }],
            agora_game_minecraft::lockfile::LockedLoader {
                source_url: None,
                sha256: None,
            },
            "cd".repeat(32),
            None,
        )
        .unwrap();

        apply_lockfile_metadata(&directory, &lockfile).unwrap();
        apply_lockfile_metadata(&directory, &lockfile).unwrap();
        assert!(!directory.join("mods/example.jar").exists());
        assert!(directory.join("mods/example.jar.disabled").is_file());
        let updated: agora_core::models::InstanceManifest = serde_json::from_slice(
            // allow-raw-instance-manifest
            &std::fs::read(directory.join("instance_manifest.json")).unwrap(),
        )
        .unwrap();
        assert!(!updated.mods[0].enabled); // allow-raw-instance-manifest
        std::fs::remove_dir_all(directory).unwrap();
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

    fn test_manifest() -> agora_core::models::InstanceManifest {
        agora_core::models::InstanceManifest {
            manifest_version: agora_core::models::CURRENT_MANIFEST_VERSION,
            game_data: Default::default(),
            pack_origin: None,
            instance_id: "test".into(),
            name: "Test".into(),
            created_from_pack: None,
            minecraft_version: "1.21.1".into(),
            loader: "fabric".into(),
            loader_version: "0.16.0".into(),
            is_locked: false,
            mods: vec![],
            resourcepacks: vec![],
            shaders: vec![],
            datapacks: vec![],
            worlds: vec![],
            user_preferences: serde_json::json!({}),
        }
    }

    fn test_installed_mod(filename: &str, enabled: bool) -> agora_core::models::InstalledMod {
        agora_core::models::InstalledMod {
            provider: None,
            update_pinned: false,
            pack_managed: false,
            installed_as_dependency: false,
            filename: filename.into(),
            registry_id: Some("example".into()),
            modrinth_id: None,
            source: "registry".into(),
            source_url: Some("https://example.com/example.jar".into()),
            version: Some("1.0".into()),
            sha256: agora_core::download::sha256_hex(b"example"),
            hash_verified: true,
            installed_at: "2026-07-12T00:00:00Z".into(),
            java_packages: vec![],
            mod_jar_id: Some("example".into()),
            provided_mod_ids: vec![],
            enabled,
            content_type: "mod".into(),
            depends_on: vec![],
            optional_deps: vec![],
            incompatible_deps: vec![],
            content_item_id: None,
            object_sha256: None,
        }
    }
}
