//! Making an instance match a lockfile, and building an instance from one.
//!
//! One implementation for every adapter: the desktop's lockfile commands and
//! `agora lockfile import` both run [`restore_instance`], and the desktop's
//! create-from-a-lockfile command runs [`import_instance`]. Nothing here knows
//! about Tauri. An adapter supplies what only it has — its `Ctx`, its progress
//! reporter, the registry path its health scans use — and the adapter keeps its
//! own bookkeeping (the desktop reserves the instance against a second
//! install and a launch, the CLI has no other writer to exclude).

use crate::install_pipeline::{
    ArtifactMetadata, ArtifactSource, HashAlgorithm, HashSpec, HashedValue, InstallAction,
    InstallIntent, InstallOutcome, OptionalDepsPolicy, PendingChoice, PlanOverrides, PreparedPlan,
    ProgressReporter, RequestSource, ResolvedArtifact, ResolvedDownload, ResolvedInstallPlan,
    ResolvedOperation, SourceType,
};
use crate::install_service::{ac, InstallService};
use crate::lockfile::{artifact_path, InstanceLockfile, LockedArtifact};
use std::collections::BTreeSet;
use std::path::Path;

// `ac` is the package's one alias for core (see `install_service`), so this
// module adds no new core references to the package's budget.

/// What a restore planned and did, so a caller can say so: the transaction's
/// outcome plus the files the plan added, removed and keeps switched off.
pub struct LockfileRestoreReport {
    pub outcome: InstallOutcome,
    /// Content files the plan installed or replaced.
    pub installed: Vec<String>,
    /// Content files the plan removed because the lockfile does not have them.
    pub removed: Vec<String>,
    /// Files the lockfile keeps switched off (`<file>.disabled`).
    pub disabled: Vec<String>,
    /// The instance already matched the lockfile, so nothing was downloaded.
    pub already_in_sync: bool,
}

/// Restore an existing instance to match `lockfile`: one recovery snapshot,
/// one verified transaction, then the lockfile's own metadata and a health
/// gate that rolls the restore back when the result has blockers.
///
/// A locked instance is refused (`ERR_INSTANCE_LOCKED`) by the plan, as every
/// other change to a locked instance is, and so is an instance whose Minecraft
/// or loader version is not the lockfile's.
pub async fn restore_instance(
    ctx: &ac::ctx::Ctx,
    instance_id: &str,
    lockfile: &InstanceLockfile,
    reporter: &dyn ProgressReporter,
    registry_db_path: Option<&Path>,
    requested_by: RequestSource,
    skip_health_scan: bool,
) -> ac::error::LauncherResult<LockfileRestoreReport> {
    let instance_dir = ctx.paths.instance_dir(instance_id)?;
    let plan_dir = instance_dir.clone();
    let plan_lockfile = lockfile.clone();
    let (operations, already_in_sync) =
        tokio::task::spawn_blocking(move || plan_operations(&plan_dir, &plan_lockfile))
            .await
            .map_err(|error| lockfile_error("ERR_LOCKFILE_TASK", error.to_string()))??;

    let intent = InstallIntent {
        action: InstallAction::RepairLockfile {
            content_hash: lockfile.content_hash.clone(),
        },
        target_instance: instance_id.to_string(),
        optional_deps: OptionalDepsPolicy::ExcludeAll,
        requested_by,
        overrides: PlanOverrides {
            skip_health_scan,
            ..Default::default()
        },
    };
    let service = InstallService::new(ctx.clone());
    let plan = service
        .resolve_prepared(
            intent,
            PreparedPlan {
                operation: ResolvedOperation::Reconcile { operations },
                dependencies: Vec::new(),
                conflicts: Vec::new(),
                registry_revision: String::new(),
            },
            reporter,
        )
        .await
        .map_err(|error| lockfile_error("ERR_LOCKFILE_PLAN", error.to_string()))?;
    refuse_unresolved(&plan)?;

    let report_shape = ReportShape::of(&plan, lockfile, already_in_sync);
    // Cancellation tracking for hosts that show a progress screen; the plan is
    // removed again before this returns, on every path below.
    let cancellation = ctx.operation_manager.insert_plan(
        plan.fingerprint.clone(),
        &plan.intent.target_instance.clone(),
        plan.clone(),
    );
    let outcome = service.execute(&plan, reporter, &cancellation).await;
    ctx.operation_manager.remove_plan(&plan.fingerprint);

    // Only a committed transaction has a snapshot to finalize and gate on.
    let snapshot_id = match &outcome {
        InstallOutcome::Success { snapshot_id, .. } => Some(snapshot_id.clone()),
        _ => None,
    };
    let Some(snapshot_id) = snapshot_id else {
        return Ok(report_shape.into_report(outcome));
    };
    finish_restore(
        instance_dir,
        lockfile,
        &snapshot_id,
        registry_db_path,
        skip_health_scan,
        outcome,
        report_shape,
    )
    .await
}

/// Refuse a plan the pipeline will not stand behind, naming each reason. A
/// recoverable plan is a locked instance, an unsafe file name, or content that
/// conflicts with what is installed; applying it anyway is not a restore.
fn refuse_unresolved(plan: &ResolvedInstallPlan) -> ac::error::LauncherResult<()> {
    if plan.is_fully_resolved() {
        return Ok(());
    }
    let mut reasons = plan
        .blocking_errors
        .iter()
        .map(|error| error.message.clone())
        .collect::<Vec<_>>();
    for choice in &plan.pending_choices {
        reasons.push(match choice {
            PendingChoice::OptionalDependencies { .. } => {
                "A lockfile artifact has optional dependencies, and a restore never adds them."
                    .into()
            }
            PendingChoice::Conflict { .. } => {
                "The lockfile's artifacts conflict with each other; restore them one at a time."
                    .into()
            }
            PendingChoice::LoaderChange { loader, .. } => format!(
                "The lockfile's artifacts need a different {loader} version, which a restore never switches."
            ),
        });
    }
    if reasons.is_empty() {
        reasons.push("The instance cannot be restored to this lockfile.".into());
    }
    Err(lockfile_error(
        "ERR_LOCKFILE_PLAN",
        format!(
            "Nothing was changed. The lockfile cannot be restored to this instance:\n{}",
            reasons.join("\n")
        ),
    ))
}

/// The files a successful restore reports, taken from the plan rather than
/// from the outcome, so each one is named by the name the user sees.
struct ReportShape {
    installed: Vec<String>,
    removed: Vec<String>,
    disabled: Vec<String>,
    already_in_sync: bool,
}

impl ReportShape {
    fn of(plan: &ResolvedInstallPlan, lockfile: &InstanceLockfile, already_in_sync: bool) -> Self {
        Self {
            installed: plan
                .files_to_add
                .iter()
                .map(|file| file.target_filename.clone())
                .collect(),
            removed: plan
                .files_to_remove
                .iter()
                .map(|file| file.filename.clone())
                .collect(),
            disabled: lockfile
                .artifacts
                .iter()
                .filter(|artifact| !artifact.enabled)
                .map(|artifact| artifact.filename.clone())
                .collect(),
            already_in_sync,
        }
    }

    fn into_report(self, outcome: InstallOutcome) -> LockfileRestoreReport {
        LockfileRestoreReport {
            outcome,
            installed: self.installed,
            removed: self.removed,
            disabled: self.disabled,
            already_in_sync: self.already_in_sync,
        }
    }
}

/// The post-apply half of a restore: the lockfile's metadata (switched-off
/// files, locked flag, preference snapshot), then the health gate. A failed
/// finalize or a health blocker restores the pre-restore snapshot, so a
/// restore never leaves the instance half-way between the two states.
async fn finish_restore(
    instance_dir: std::path::PathBuf,
    lockfile: &InstanceLockfile,
    snapshot_id: &str,
    registry_db_path: Option<&Path>,
    skip_health_scan: bool,
    outcome: InstallOutcome,
    report_shape: ReportShape,
) -> ac::error::LauncherResult<LockfileRestoreReport> {
    let post_dir = instance_dir.clone();
    let post_lockfile = lockfile.clone();
    let post_snapshot_id = snapshot_id.to_string();
    let post_registry_db = registry_db_path.map(Path::to_path_buf);
    let post_result = tokio::task::spawn_blocking(move || {
        if let Err(error) = apply_lockfile_metadata(&post_dir, &post_lockfile) {
            let restored = ac::snapshot::restore_snapshot(
                &post_dir,
                &post_snapshot_id,
                crate::snapshot_scope::tracked_entries(),
            );
            return Err(lockfile_error(
                "ERR_LOCKFILE_FINALIZE",
                format!("Lockfile metadata repair failed ({error}); restore result: {restored:?}"),
            ));
        }
        if skip_health_scan {
            return Ok(outcome.clone());
        }
        let report = lockfile_health_report(&post_dir, post_registry_db.as_deref())?;
        if report.blockers.is_empty() {
            return Ok(outcome.clone());
        }
        let restored = ac::snapshot::restore_snapshot(
            &post_dir,
            &post_snapshot_id,
            crate::snapshot_scope::tracked_entries(),
        );
        match restored {
            Ok(_) => Ok(InstallOutcome::HealthRollback {
                health_report: report,
                snapshot_id: post_snapshot_id.clone(),
                warnings: Vec::new(),
            }),
            Err(error) => Err(lockfile_error(
                "ERR_LOCKFILE_HEALTH_ROLLBACK",
                format!("Repaired state has health blockers and rollback failed: {error}"),
            )),
        }
    })
    .await
    .map_err(|error| lockfile_error("ERR_LOCKFILE_TASK", error.to_string()))??;
    Ok(report_shape.into_report(post_result))
}

/// The operations that turn `instance_dir` into the lockfile's state, without
/// touching anything: every artifact that is not already byte-identical is
/// installed or replaced, and every content file the lockfile does not list is
/// removed.
fn plan_operations(
    instance_dir: &Path,
    lockfile: &InstanceLockfile,
) -> ac::error::LauncherResult<(Vec<ResolvedOperation>, bool)> {
    let manifest_path = instance_dir.join("instance_manifest.json");
    let manifest_text = std::fs::read_to_string(&manifest_path)
        .map_err(|error| lockfile_error("ERR_MANIFEST_READ", error.to_string()))?;
    let manifest: ac::models::InstanceManifest =
        serde_json::from_str(&manifest_text) // allow-raw-instance-manifest
            .map_err(|error| lockfile_error("ERR_MANIFEST_PARSE", error.to_string()))?;
    if manifest.minecraft_version != lockfile.instance.minecraft_version
        || manifest.loader != lockfile.instance.loader
        || manifest.loader_version != lockfile.instance.loader_version
    {
        return Err(lockfile_error(
            "ERR_LOCKFILE_INSTANCE_MISMATCH",
            "Minecraft or loader versions differ; clone the lockfile instead of substituting versions.",
        ));
    }

    let live_index =
        ac::snapshot::live_file_index(instance_dir, crate::snapshot_scope::tracked_entries())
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
    for artifact in &lockfile.artifacts {
        // A file that is already exactly what the lockfile describes needs no
        // source: a lockfile exported from an instance whose files came from
        // somewhere Agora cannot fetch again is still restorable while it matches.
        let expected_path = artifact_path(artifact);
        let in_sync = live_hashes
            .get(&expected_path)
            .map(|hash| hash.eq_ignore_ascii_case(&artifact.sha256))
            == Some(true);
        if in_sync {
            continue;
        }
        if artifact.unresolved_reason.is_some() || artifact.source_url.is_none() {
            return Err(lockfile_error(
                "ERR_LOCKFILE_UNRESOLVED",
                format!("{} has no reproducible verified source.", artifact.filename),
            ));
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

    let expected_identities = lockfile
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
    let expected_paths = lockfile
        .artifacts
        .iter()
        .map(artifact_path)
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
    let already_in_sync = operations.is_empty();
    Ok((operations, already_in_sync))
}

/// Create a fresh instance from a lockfile and install exactly its artifacts.
/// Any failure removes the partial clone and names the artifact that failed.
///
/// The candidate id is derived from the lockfile's instance name, and a
/// collision is retried rather than overwriting an existing instance.
///
/// `create_progress` builds the sink the instance's creation reports through.
/// It takes the id the create is for, because an adapter's sink is keyed by it
/// and the id does not exist until here.
pub async fn import_instance(
    ctx: &ac::ctx::Ctx,
    lockfile: &InstanceLockfile,
    reporter: &dyn ProgressReporter,
    registry_db_path: Option<&Path>,
    create_progress: &(dyn Fn(&str) -> std::sync::Arc<dyn ac::event_sink::ProgressSink>
          + Send
          + Sync),
    skip_health_scan: bool,
) -> ac::error::LauncherResult<String> {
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

    let base = agora_game_api::path::sanitize_id(&lockfile.instance.name);
    let base = if base.is_empty() {
        "imported-instance"
    } else {
        base.as_str()
    };
    let mut instance_id = None;
    for _ in 0..32 {
        let candidate = format!("{}-{:08x}", base.trim_matches('-'), rand::random::<u32>());
        let candidate_dir = ctx.paths.instance_dir(&candidate)?;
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
    let request = crate::instance_service::CreateInstanceRequest {
        name: lockfile.instance.name.clone(),
        instance_id: instance_id.clone(),
        minecraft_version: lockfile.instance.minecraft_version.clone(),
        loader: lockfile.instance.loader.clone(),
        loader_version: lockfile.instance.loader_version.clone(),
        // Pack-driven creates take the default template too; pack content is
        // written afterwards, so anything the pack ships wins over it.
        template_id: None,
        jvm_memory_mb: Some(explicit_memory.unwrap_or(4096)),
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
    let create_ctx = ctx
        .clone()
        .with_progress_sink(create_progress(&instance_id));
    let instances = crate::instance_service::InstanceService::new(create_ctx);
    instances.create(request).await?;
    let instances = crate::instance_service::InstanceService::new(ctx.clone());
    let discard = |error: ac::error::LauncherError| -> ac::error::LauncherError {
        let _ = instances.delete(&instance_id);
        error
    };

    let mut operations = Vec::new();
    let mut request_items = Vec::new();
    for artifact in &lockfile.artifacts {
        let source_type = source_type_of(artifact);
        let item_id = artifact_item_id(artifact);
        operations.push(ResolvedOperation::Install {
            artifact: resolved_lockfile_artifact(artifact)?,
        });
        request_items.push(crate::install_pipeline::BatchInstallItem {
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
        overrides: PlanOverrides {
            skip_health_scan,
            ..Default::default()
        },
    };
    let service = InstallService::new(ctx.clone());
    let instance_dir = ctx.paths.instance_dir(&instance_id)?;
    let plan = service
        .resolve_prepared(
            intent,
            PreparedPlan {
                operation: ResolvedOperation::BatchInstall { operations },
                dependencies: Vec::new(),
                conflicts: Vec::new(),
                registry_revision: String::new(),
            },
            reporter,
        )
        .await
        .map_err(|error| discard(lockfile_error("ERR_LOCKFILE_PLAN", error.to_string())))?;
    if let Err(error) = refuse_unresolved(&plan) {
        return Err(discard(error));
    }
    let cancellation = ctx.operation_manager.insert_plan(
        plan.fingerprint.clone(),
        &plan.intent.target_instance.clone(),
        plan.clone(),
    );
    let outcome = service.execute(&plan, reporter, &cancellation).await;
    ctx.operation_manager.remove_plan(&plan.fingerprint);
    let snapshot_id = match outcome {
        InstallOutcome::Success { snapshot_id, .. } => snapshot_id,
        other => {
            return Err(discard(lockfile_error(
                "ERR_LOCKFILE_INSTALL",
                format!("Lockfile transaction did not complete: {other:?}"),
            )))
        }
    };

    let post_import_dir = instance_dir.clone();
    let post_import_lockfile = lockfile.clone();
    let metadata_result = tokio::task::spawn_blocking(move || {
        apply_lockfile_metadata(&post_import_dir, &post_import_lockfile)
    })
    .await
    .map_err(|error| discard(lockfile_error("ERR_LOCKFILE_TASK", error.to_string())))?;
    if let Err(error) = metadata_result {
        let restored = restore(&instance_dir, &snapshot_id).await;
        return Err(discard(lockfile_error(
            "ERR_LOCKFILE_FINALIZE",
            match restored {
                Ok(_) => format!(
                    "Could not finalize lockfile metadata; the clone was rolled back: {error}"
                ),
                Err(restore_error) => format!(
                    "Could not finalize lockfile metadata and rollback failed: {error}; {restore_error}"
                ),
            },
        )));
    }

    if !skip_health_scan {
        let health_dir = instance_dir.clone();
        let health_registry_db = registry_db_path.map(Path::to_path_buf);
        let health = tokio::task::spawn_blocking(move || {
            lockfile_health_report(&health_dir, health_registry_db.as_deref())
        })
        .await
        .map_err(|error| {
            discard(lockfile_error(
                "ERR_LOCKFILE_HEALTH_TASK",
                error.to_string(),
            ))
        })??;
        if !health.blockers.is_empty() {
            let restored = restore(&instance_dir, &snapshot_id).await;
            return Err(discard(lockfile_error(
                "ERR_LOCKFILE_HEALTH",
                format!(
                    "The reproduced state has health blockers and was discarded; restore result: {restored:?}"
                ),
            )));
        }
    }
    if lockfile.instance.is_locked {
        if let Err(error) = instances.lock(&instance_id) {
            let _ = restore(&instance_dir, &snapshot_id).await;
            return Err(discard(error));
        }
    }
    Ok(instance_id)
}

async fn restore(
    instance_dir: &Path,
    snapshot_id: &str,
) -> Result<ac::snapshot::RestoreOutcome, String> {
    let dir = instance_dir.to_path_buf();
    let snapshot = snapshot_id.to_string();
    tokio::task::spawn_blocking(move || {
        ac::snapshot::restore_snapshot(&dir, &snapshot, crate::snapshot_scope::tracked_entries())
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Apply the lockfile's own metadata to a restored or freshly imported
/// instance: switch the files it keeps off, carry its provenance into every
/// matching manifest entry, and carry its locked flag and preference snapshot.
///
/// The switches and the manifest write are one all-or-nothing step
/// ([`ac::loadout::apply_enabled_flags`]), so a failure never leaves files and
/// manifest disagreeing.
fn apply_lockfile_metadata(instance_dir: &Path, lockfile: &InstanceLockfile) -> Result<(), String> {
    let manifest_path = instance_dir.join("instance_manifest.json");
    let mut manifest = ac::helpers::read_manifest(&manifest_path)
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
            // `enabled` is set below, with the file renamed to match it.
        }
    }
    ac::loadout::apply_enabled_flags(instance_dir, &mut manifest, |entry| {
        lockfile
            .artifacts
            .iter()
            .find(|artifact| {
                artifact.filename == entry.filename
                    && normalize_lock_content_type(&artifact.content_type)
                        == normalize_lock_content_type(&entry.content_type)
            })
            .map(|artifact| artifact.enabled)
    })
    .map_err(|error| format!("Could not commit imported manifest: {error}"))
}

/// Health for a lockfile finalize/rollback decision.
///
/// `registry_db_path` MUST be the same value the other `cached_health` callers
/// pass. Two reasons, one of which is a bug this signature exists to prevent:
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
    instance_dir: &Path,
    registry_db_path: Option<&Path>,
) -> ac::error::LauncherResult<crate::health::HealthReport> {
    let manifest_path = instance_dir.join("instance_manifest.json");
    let manifest = ac::helpers::read_manifest(&manifest_path)
        .map_err(|error| lockfile_error("ERR_MANIFEST_PARSE", error.to_string()))?;
    Ok(crate::health::cached_health(
        instance_dir,
        &manifest,
        registry_db_path,
        None,
    ))
}

fn source_type_of(artifact: &LockedArtifact) -> SourceType {
    if artifact.registry_id.is_some() {
        SourceType::Curated
    } else if artifact.modrinth_id.is_some() {
        SourceType::Modrinth
    } else {
        SourceType::Manual
    }
}

fn artifact_item_id(artifact: &LockedArtifact) -> String {
    artifact
        .registry_id
        .clone()
        .or_else(|| artifact.modrinth_id.clone())
        .unwrap_or_else(|| artifact.filename.clone())
}

fn resolved_lockfile_artifact(
    artifact: &LockedArtifact,
) -> ac::error::LauncherResult<ResolvedArtifact> {
    let source_url = artifact.source_url.clone().ok_or_else(|| {
        lockfile_error(
            "ERR_LOCKFILE_UNRESOLVED",
            format!("{} has no reproducible source URL.", artifact.filename),
        )
    })?;
    Ok(ResolvedArtifact::Download(ResolvedDownload {
        item_id: artifact_item_id(artifact),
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
            source_type: source_type_of(artifact),
            registry_id: artifact.registry_id.clone(),
            modrinth_id: artifact.modrinth_id.clone(),
            content_type: artifact.content_type.clone(),
            version: artifact.version.clone(),
            download_strategy: None,
            pinned_host: None,
        },
    }))
}

fn lockfile_identity(artifact: &LockedArtifact) -> String {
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

fn installed_lockfile_identity(artifact: &ac::models::InstalledMod) -> String {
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

fn lockfile_error(code: impl Into<String>, message: impl Into<String>) -> ac::error::LauncherError {
    ac::error::LauncherError::Generic {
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
    use crate::lockfile::{InstanceLockfile, LockedArtifact, LockedInstance, LockedLoader};

    #[test]
    fn lockfile_content_type_normalization_and_identity_are_stable() {
        assert_eq!(normalize_lock_content_type("resourcepacks"), "resourcepack");
        assert_eq!(normalize_lock_content_type("shaderpack"), "shader");
        assert_eq!(normalize_lock_content_type("worlds"), "world");
        let installed = test_installed_mod("example.jar", true);
        assert_eq!(installed_lockfile_identity(&installed), "registry:example");
        let locked = test_locked_artifact(false);
        assert_eq!(lockfile_identity(&locked), "registry:example");
    }

    #[test]
    fn an_artifact_already_in_sync_needs_no_source() {
        let directory = temp_instance_dir();
        std::fs::write(directory.join("mods/example.jar"), b"example").unwrap();
        let mut manifest = test_manifest();
        manifest.mods = vec![test_installed_mod("example.jar", true)];
        std::fs::write(
            directory.join("instance_manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let mut lockfile = test_lockfile();
        // A file installed by hand carries no source Agora could fetch again.
        lockfile.artifacts[0].source_url = None;
        lockfile.artifacts[0].enabled = true;

        let (operations, already_in_sync) = super::plan_operations(&directory, &lockfile).unwrap();
        assert!(operations.is_empty(), "nothing needs doing");
        assert!(already_in_sync);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn apply_lockfile_metadata_disables_artifact_and_is_idempotent() {
        let directory = temp_instance_dir();
        std::fs::write(directory.join("mods/example.jar"), b"example").unwrap();
        let mut manifest = test_manifest();
        manifest.mods = vec![test_installed_mod("example.jar", true)];
        std::fs::write(
            directory.join("instance_manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let lockfile = test_lockfile();

        apply_lockfile_metadata(&directory, &lockfile).unwrap();
        apply_lockfile_metadata(&directory, &lockfile).unwrap();
        assert!(!directory.join("mods/example.jar").exists());
        assert!(directory.join("mods/example.jar.disabled").is_file());
        let updated: super::ac::models::InstanceManifest = serde_json::from_slice(
            // allow-raw-instance-manifest
            &std::fs::read(directory.join("instance_manifest.json")).unwrap(),
        )
        .unwrap();
        assert!(!updated.mods[0].enabled); // allow-raw-instance-manifest
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn temp_instance_dir() -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "agora-lockfile-service-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(directory.join("mods")).unwrap();
        directory
    }

    fn test_lockfile() -> InstanceLockfile {
        InstanceLockfile::new(
            LockedInstance {
                name: "Test".into(),
                minecraft_version: "1.21.1".into(),
                loader: "fabric".into(),
                loader_version: "0.16.0".into(),
                is_locked: false,
                user_preferences: serde_json::json!({}),
            },
            vec![test_locked_artifact(false)],
            LockedLoader {
                source_url: None,
                sha256: None,
            },
            "cd".repeat(32),
            None,
        )
        .unwrap()
    }

    fn test_locked_artifact(enabled: bool) -> LockedArtifact {
        LockedArtifact {
            filename: "example.jar".into(),
            content_type: "mod".into(),
            registry_id: Some("example".into()),
            modrinth_id: None,
            source: "registry".into(),
            source_url: Some("https://example.com/example.jar".into()),
            version: Some("1.0".into()),
            sha256: crate::hash::sha256_hex(b"example"),
            enabled,
            unresolved_reason: None,
        }
    }

    fn test_manifest() -> super::ac::models::InstanceManifest {
        super::ac::models::InstanceManifest {
            manifest_version: super::ac::models::CURRENT_MANIFEST_VERSION,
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

    fn test_installed_mod(filename: &str, enabled: bool) -> super::ac::models::InstalledMod {
        super::ac::models::InstalledMod {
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
            sha256: crate::hash::sha256_hex(b"example"),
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
