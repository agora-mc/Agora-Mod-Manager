//! Minecraft-version migration *execution* — the counterpart to the read-only
//! [`crate::migration_report`].
//!
//! The report answers "can this instance move to a newer Minecraft version?".
//! This module answers "move it" — and refuses, loudly, when it cannot.
//!
//! # Why this is not an `InstallAction::BatchUpdate`
//!
//! Reusing [`crate::install_pipeline`] for the content half was considered and
//! rejected. The pipeline's single commit point is the atomic manifest rename
//! ([`crate::install_pipeline::ResolvedInstallPlan`], module docs), and the
//! future manifest it builds can change `loader_version` via
//! `LoaderChangePlan` but *never* `minecraft_version` — there is no field to
//! carry it. A migration whose files land through the pipeline and whose
//! version fields flip in a second write is a migration that can half-commit.
//! Worse, the pipeline's loader-change machinery resolves everything against
//! the instance's *current* Minecraft tuple: `execute_plan` calls
//! `ensure_installed(loader, manifest.minecraft_version /* old */, …)` and the
//! staged-loader validation evaluates the signed catalog for the old version.
//! Threading a changing Minecraft version through would mean bending the
//! pipeline at exactly the points where it is load-bearing.
//!
//! So this module owns a purpose-built transaction that follows the
//! pipeline's *rules* rather than its code:
//!
//! 1. **Plan** (read-only): classification via the shared report, per-entry
//!    target-build resolution carried by
//!    [`TargetBuildInfo`](crate::migration_report::TargetBuildInfo) (no second
//!    lookup pass), loader target chosen from the signed catalog.
//! 2. **Provision the loader** into the shared cache *before* any instance
//!    mutation (same ordering argument as `install_pipeline`: a stray
//!    installed profile is harmless cache material).
//! 3. **Stage** every replacement artifact and verify it against the
//!    published hashes (SHA-512 and/or SHA-1) and size.
//! 4. **Build the future manifest** in full — swapped content entries *and*
//!    `minecraft_version` *and* `loader_version` — and serialize it to disk
//!    before touching live state, so serialization failure is pre-mutation.
//! 5. **Snapshot** (mandatory) the pre-migration instance.
//! 6. **Apply** with a reversible journal; the atomic manifest rename is the
//!    single commit point, so version fields and content flip together.
//! 7. **Commit the DB row** with a guarded compare-and-set (mirroring
//!    `db::update_instance_loader_version`), and if that fails, undo the
//!    committed manifest and every file move.
//! 8. **Health-gate** the committed instance: blockers trigger a full
//!    rollback (snapshot restore + DB revert), because a half-migrated
//!    instance that crash-loops is worse than a refusal.
//!
//! # Failure semantics
//!
//! Every failure path ends in one of two outcomes:
//!
//! * [`MigrationOutcome::Blocked`] / pre-mutation [`MigrationOutcome::Failed`]
//!   — the instance was never touched; it launches exactly as before.
//! * [`MigrationOutcome::RolledBack`] — the instance was mutated and the undo
//!   verifiably restored the pre-migration state (files, manifest, DB row).
//!   A post-commit health failure lands here.
//!
//! Only [`MigrationOutcome::Failed`] with `instance_changed == true` and
//! `rolled_back == false` means "state may need manual recovery"; the recovery
//! snapshot id is always surfaced in that case. `instance_changed == false`
//! is a failure before anything in the instance was touched (precondition,
//! lock, loader-provision, staging, verification, snapshot), so there is
//! nothing to undo.
//!
//! # Refusal rules (no silent skips)
//!
//! * Any content entry that is not `ready` (not-yet, abandoned, superseded,
//!   unknown, unclassifiable, needs-review) blocks the whole migration.
//! * A `ready` entry whose checker could not name a concrete
//!   [`TargetBuildInfo`] blocks the migration — "has a build" is not
//!   "can install the build".
//! * Update-pinned, pack-managed, modpack, and locked instances block.
//! * `saves/` worlds are deliberately *left behind* (with a warning): they
//!   upgrade in place on first launch and are not single-file artifacts, so
//!   they are neither classified nor replaced.
//!
//! # Seams (all offline-testable)
//!
//! Classification reuses [`ModrinthChecker`] exactly like the report does;
//! loader installation goes through [`LoaderProvisioner`] (production:
//! [`LiveLoaderProvisioner`] over [`crate::loader_service::LoaderService`]);
//! artifact bytes come through [`ArtifactFetcher`] (production:
//! [`HttpArtifactFetcher`] over the host-allowlisted Modrinth downloader).

use crate::health::HealthReport;
use crate::migration_report::{
    generate_migration_report, MigrationReport, MigrationStatus, ModrinthChecker, SuccessorLookup,
    TargetBuildInfo,
};
use agora_core::{
    ctx::Ctx,
    db,
    error::{LauncherError, LauncherResult},
    helpers,
    instance_runtime::InstanceGuard,
    models::{InstalledMod, InstanceManifest, PackOwnership},
    snapshot,
    staged_apply::{ApplyReport, Expect, NotApplied, SnapshotParent, Stage},
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

// ---------------------------------------------------------------------------
// Seams
// ---------------------------------------------------------------------------

/// Installs loader material for a `(loader, minecraft_version, loader_version)`
/// tuple into the shared cache. Production wraps
/// [`crate::loader_service::LoaderService::ensure_installed`]; tests inject a
/// recorder that can be made to fail at will.
#[async_trait]
pub trait LoaderProvisioner: Send + Sync {
    async fn ensure_loader(
        &self,
        loader: &str,
        minecraft_version: &str,
        loader_version: &str,
    ) -> Result<(), LauncherError>;
}

/// Live provisioner over the core loader service.
pub struct LiveLoaderProvisioner {
    service: crate::loader_service::LoaderService,
}

impl LiveLoaderProvisioner {
    pub fn new(service: crate::loader_service::LoaderService) -> Self {
        Self { service }
    }
}

#[async_trait]
impl LoaderProvisioner for LiveLoaderProvisioner {
    async fn ensure_loader(
        &self,
        loader: &str,
        minecraft_version: &str,
        loader_version: &str,
    ) -> Result<(), LauncherError> {
        self.service
            .ensure_installed(loader, minecraft_version, loader_version, false)
            .await
            .map(|_receipt| ())
    }
}

/// Fetches raw artifact bytes from a URL. Production wraps the allowlisted
/// download helpers; tests inject canned bytes with matching hashes so staging
/// verification is exercised without a network.
#[async_trait]
pub trait ArtifactFetcher: Send + Sync {
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, LauncherError>;
}

/// Live fetcher through the shared Modrinth-CDN download path.
pub struct HttpArtifactFetcher;

#[async_trait]
impl ArtifactFetcher for HttpArtifactFetcher {
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, LauncherError> {
        Ok(
            agora_core::game_host::download_standalone(agora_game_api::HostDownload::Mod(url))
                .await?,
        )
    }
}

/// The injected dependency bag for [`migrate_instance`].
pub struct MigrationServices<'a> {
    pub checker: &'a dyn ModrinthChecker,
    pub successors: &'a dyn SuccessorLookup,
    pub provisioner: &'a dyn LoaderProvisioner,
    pub fetcher: &'a dyn ArtifactFetcher,
    /// Skip the post-commit health scan (mirrors the install pipeline's
    /// override). The health scan defaults to on.
    pub skip_health_scan: bool,
}

// ---------------------------------------------------------------------------
// Plan types
// ---------------------------------------------------------------------------

/// One installed entry → its concrete replacement build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedSwap {
    /// Filename recorded in the manifest today.
    pub old_filename: String,
    /// Content type of the old entry (`mod`, `resourcepack`, …).
    pub content_type: String,
    /// Whether the old entry was enabled. Disabled entries are replaced
    /// under a `.disabled` live name so the loader keeps ignoring them.
    pub old_enabled: bool,
    /// Filename of the replacement artifact on disk (may carry `.disabled`).
    pub new_filename: String,
    /// The concrete target build (id, filename, URL, published hashes).
    pub target: TargetBuildInfo,
}

/// Explicit `{ minecraft, loader, loader_version }` pin for an exact-target
/// migration (MASTER_SPEC §34.6 (a)).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExactMigrationTarget {
    pub minecraft: String,
    pub loader: String,
    pub loader_version: String,
}

/// Which targeting mode and target a [`MigrationPlan`] was built for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "mode",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum MigrationTarget {
    /// Today's mode: target Minecraft version only; picks the newest
    /// signed-catalog loader build for the instance's current loader.
    Latest { minecraft: String },
    /// Exact-target mode: explicit `{ minecraft, loader, loader_version }` pins.
    Exact {
        minecraft: String,
        loader: String,
        loader_version: String,
    },
}

/// A fully resolved, read-only migration plan. Building one mutates nothing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationPlan {
    pub instance_id: String,
    pub target: MigrationTarget,
    pub source_version: String,
    pub target_version: String,
    pub loader: String,
    pub source_loader_version: String,
    /// Loader build to reinstall for the target version. `None` for vanilla
    /// (no loader step, `loader_version` kept as-is).
    pub target_loader_version: Option<String>,
    pub swaps: Vec<PlannedSwap>,
    /// Entries that will be left at their current version — not ready, pinned,
    /// or unresolvable.
    ///
    /// Reported rather than fatal: one abandoned mod out of forty should not
    /// hold an instance on an old Minecraft version. Execution still refuses
    /// unless the caller acknowledges these, so nothing is skipped silently.
    #[serde(default)]
    pub blockers: Vec<RejectionReason>,
    pub warnings: Vec<String>,
    /// Deterministic fingerprint over the plan content; also names the
    /// staging directory and the recovery snapshot.
    pub fingerprint: String,
    /// Hash of the instance's live file index at plan time. Execution
    /// re-computes it (same rule as the install pipeline's
    /// `instance_state_hash`) so any drift — including files that are not
    /// tracked by the manifest — aborts the migration.
    pub instance_state_hash: String,
    /// Digest of the signed loader catalog entry selected for `target_loader_version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_loader_digest: Option<String>,
    /// Digest of the manifest's lock flag and content entries at planning time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_content_hash: Option<String>,
    /// The full readiness report the plan was derived from.
    pub report: MigrationReport,
}

/// Why a migration was refused. `filename` scopes content-related reasons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RejectionReason {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

/// A read-only planning refusal: nothing was changed, and the reasons (plus
/// the report, once classification had run) explain what would have to move.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationRejection {
    pub reasons: Vec<RejectionReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<MigrationReport>,
}

impl MigrationRejection {
    fn infra(error: LauncherError) -> Self {
        Self {
            reasons: vec![RejectionReason {
                code: error.code(),
                message: error.to_string(),
                filename: None,
            }],
            report: None,
        }
    }
}

fn default_instance_changed() -> bool {
    true
}

/// Typed outcome of a migration attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum MigrationOutcome {
    /// Content, loader, manifest and DB row all moved to the target version.
    Migrated {
        instance_id: String,
        from_version: String,
        to_version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        loader_version: Option<String>,
        replaced: Vec<String>,
        snapshot_id: String,
        warnings: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        health: Option<HealthReport>,
    },
    /// Refused before touching anything. The instance is untouched.
    Blocked {
        reasons: Vec<RejectionReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<MigrationReport>,
    },
    /// Mutated mid-way and verifiably restored to the pre-migration state.
    RolledBack {
        phase: String,
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        health_report: Option<HealthReport>,
    },
    /// Failure. `instance_changed == false` means it stopped before the
    /// instance's files, manifest or database row were touched, so there is
    /// nothing to undo. Otherwise `rolled_back == true` means the undo
    /// completed; `false` means the instance may be mid-state and the
    /// `snapshot_id` (when present) is the recovery point.
    Failed {
        phase: String,
        error: String,
        rolled_back: bool,
        /// Whether anything in the instance was modified before the failure.
        /// Defaults to `true` (the cautious reading) for outcomes recorded
        /// before this field existed.
        #[serde(default = "default_instance_changed")]
        instance_changed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_id: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// Planning (read-only)
// ---------------------------------------------------------------------------

enum TargetSpec<'a> {
    Latest(&'a str),
    Exact(&'a ExactMigrationTarget),
}

/// Plan a version migration for an existing instance. Performs zero mutation.
///
/// Fails closed: every migratable entry must classify `ready` *and* carry a
/// concrete [`TargetBuildInfo`], the loader target must exist in the signed
/// catalog, and the instance must not be locked/pack-managed/busy-with-pins.
// The `Err` is a rich user-facing rejection (reasons plus the classification
// report), not a hot-path error: it is produced at most once per user-initiated
// plan, so its size does not justify boxing a serialized public type.
#[allow(clippy::result_large_err)]
pub async fn plan_migration(
    ctx: &Ctx,
    instance_id: &str,
    target_version: &str,
    checker: &dyn ModrinthChecker,
    successors: &dyn SuccessorLookup,
) -> Result<MigrationPlan, MigrationRejection> {
    plan_migration_for_target(
        ctx,
        instance_id,
        TargetSpec::Latest(target_version),
        checker,
        successors,
    )
    .await
}

/// Plan an exact-target migration for an existing instance. Performs zero mutation.
///
/// Unlike [`plan_migration`], this accepts a same-Minecraft target when the
/// loader build differs, pins the exact `loader_version` from the signed
/// catalog instead of choosing the newest, and refuses cross-loader changes.
#[allow(clippy::result_large_err)]
pub async fn plan_exact_migration(
    ctx: &Ctx,
    instance_id: &str,
    target: &ExactMigrationTarget,
    checker: &dyn ModrinthChecker,
    successors: &dyn SuccessorLookup,
) -> Result<MigrationPlan, MigrationRejection> {
    plan_migration_for_target(
        ctx,
        instance_id,
        TargetSpec::Exact(target),
        checker,
        successors,
    )
    .await
}

#[allow(clippy::result_large_err)]
async fn plan_migration_for_target(
    ctx: &Ctx,
    instance_id: &str,
    target_spec: TargetSpec<'_>,
    checker: &dyn ModrinthChecker,
    successors: &dyn SuccessorLookup,
) -> Result<MigrationPlan, MigrationRejection> {
    let instance_id = sanitize_instance_id(instance_id).map_err(MigrationRejection::infra)?;
    let (target_version, exact_loader, exact_loader_version) = match target_spec {
        TargetSpec::Latest(version) => {
            let version = version.trim().to_string();
            if version.is_empty() {
                return Err(reject(
                    "ERR_MIGRATION_NOOP",
                    "Target Minecraft version must not be empty.",
                    None,
                ));
            }
            (version, None, None)
        }
        TargetSpec::Exact(exact) => {
            let version = exact.minecraft.trim().to_string();
            if version.is_empty() {
                return Err(reject(
                    "ERR_MIGRATION_NOOP",
                    "Target Minecraft version must not be empty.",
                    None,
                ));
            }
            let loader = normalize_exact_loader(&exact.loader);
            if loader.is_empty() {
                return Err(reject(
                    "ERR_MIGRATION_NO_LOADER",
                    "Target loader must not be empty.",
                    None,
                ));
            }
            let loader_version = exact.loader_version.trim().to_string();
            (version, Some(loader), Some(loader_version))
        }
    };

    let (manifest, row) = match load_instance(ctx, &instance_id) {
        Ok(pair) => pair,
        Err(error) => return Err(MigrationRejection::infra(error)),
    };
    let normalized_loader = normalize_manifest_loader(&manifest.loader);
    match target_spec {
        TargetSpec::Latest(_) => {
            if target_version == manifest.minecraft_version {
                return Err(reject(
                    "ERR_MIGRATION_NOOP",
                    format!(
                        "Instance is already on Minecraft {target_version}; nothing to migrate."
                    ),
                    None,
                ));
            }
        }
        TargetSpec::Exact(_) => {
            let target_loader = exact_loader.as_deref().unwrap_or_default();
            if !loaders_match(&normalized_loader, target_loader) {
                return Err(reject(
                    "ERR_MIGRATION_LOADER_CHANGE_UNSUPPORTED",
                    format!(
                        "Changing loader from {} to {target_loader} is not supported by migration yet.",
                        manifest.loader
                    ),
                    None,
                ));
            }
            let target_lv = exact_loader_version.as_deref().unwrap_or_default();
            if is_exact_noop(&manifest, &target_version, target_lv) {
                return Err(reject(
                    "ERR_MIGRATION_NOOP",
                    if is_vanilla(&normalized_loader) {
                        format!(
                            "Instance is already on Minecraft {target_version} (vanilla); nothing to migrate."
                        )
                    } else {
                        format!(
                            "Instance is already on Minecraft {target_version} with {normalized_loader} {target_lv}; nothing to migrate."
                        )
                    },
                    None,
                ));
            }
        }
    }

    let mut warnings = Vec::new();

    // Instance-level refusal. The lock is the *only* consent gate, and it is
    // deliberately the same one for every kind of deviation: modpack instances
    // are locked on install, so unlocking one is already an explicit "I accept
    // that this will diverge from the pack author's build". Refusing packs a
    // second time here would just block the case this feature exists for.
    if manifest.is_locked || row.is_locked {
        return Err(reject(
            "ERR_INSTANCE_LOCKED",
            "This instance is locked. Unlock it explicitly before migrating.".to_string(),
            None,
        ));
    }
    if row.is_modpack || manifest.pack_origin.is_some() || manifest.created_from_pack.is_some() {
        warnings.push(
            "This instance came from a modpack. Migrating it moves away from the version the pack \
             author published, which most authors do not support; a later pack update may overwrite \
             mod versions and configuration changes."
                .to_string(),
        );
    }
    // Validate an exact loader target before querying Modrinth so an unknown
    // catalog build fails immediately without hitting the network.
    let prechecked_exact_loader = match target_spec {
        TargetSpec::Exact(_) => Some(resolve_target_loader_version(
            exact_loader.as_deref().unwrap_or(&normalized_loader),
            &target_version,
            exact_loader_version.as_deref(),
        )?),
        TargetSpec::Latest(_) => None,
    };

    let instance_dir = ctx
        .paths
        .instance_dir(&instance_id)
        .map_err(MigrationRejection::infra)?;

    // Worlds are left behind: saves upgrade in place on first launch and are
    // directories (or archive+folder pairs), not single-file content
    // artifacts the swap machinery understands.
    let migratable: Vec<InstalledMod> = manifest
        .mods
        .iter()
        .chain(manifest.resourcepacks.iter())
        .chain(manifest.shaders.iter())
        .chain(manifest.datapacks.iter())
        .cloned()
        .collect();
    if !manifest.worlds.is_empty() {
        warnings.push(format!(
            "{} installed world(s) are left behind and will upgrade in place on first launch.",
            manifest.worlds.len()
        ));
    }
    // Pinning is durable user intent, so a pinned entry is never swapped — but
    // it is reported rather than fatal, so one pinned mod cannot hold the whole
    // instance on an old Minecraft version.
    let mut blockers: Vec<RejectionReason> = Vec::new();
    let pinned: BTreeSet<(String, String)> = migratable
        .iter()
        .filter(|entry| entry.update_pinned)
        .map(|entry| {
            (
                normalized_content_type(&entry.content_type).to_string(),
                entry.filename.clone(),
            )
        })
        .collect();
    for (_bucket, filename) in &pinned {
        blockers.push(RejectionReason {
            code: "ERR_MIGRATION_PINNED".into(),
            message: format!(
                "{filename} is pinned to its installed version and will be left as it is."
            ),
            filename: Some(filename.clone()),
        });
    }

    let mut entries = migratable;
    crate::migration_report::enrich_with_registry(ctx, &mut entries);

    let report = generate_migration_report(
        &instance_id,
        &manifest.minecraft_version,
        &target_version,
        &normalized_loader,
        &entries,
        checker,
        successors,
    )
    .await;
    blockers.extend(classify_rejection(&report));
    // Integrity problems that no user decision can make safe stay fatal.
    let mut rejection: Vec<RejectionReason> = Vec::new();

    // Build swaps from the ready entries; any ready-but-unresolvable entry is
    // a hard stop, never a silent skip.
    let mut swaps: Vec<PlannedSwap> = Vec::new();
    let mut seen_targets: BTreeSet<(String, String)> = BTreeSet::new();
    for entry in &report.mods {
        if entry.status != MigrationStatus::Ready {
            continue;
        }
        let entry_bucket = normalized_content_type(&entry.content_type).to_string();
        if pinned.contains(&(entry_bucket.clone(), entry.filename.clone())) {
            continue;
        }
        let Some(target) = entry.target_build.clone() else {
            blockers.push(RejectionReason {
                code: "ERR_MIGRATION_UNRESOLVABLE".into(),
                message: format!(
                    "{} has a build for the target version but Agora could not resolve which one; it will be left as it is.",
                    entry.filename
                ),
                filename: Some(entry.filename.clone()),
            });
            continue;
        };
        if validate_filename(&target.filename).is_err()
            || target.download_url.trim().is_empty()
            || !has_verifiable_hash(&target)
        {
            // Unsafe filename / no URL / no hash is an integrity problem, not
            // a preference — there is no version of this the user can consent
            // to, so it stays fatal.
            rejection.push(RejectionReason {
                code: "ERR_MIGRATION_UNRESOLVABLE".into(),
                message: format!(
                    "{} resolves to a target build with an unsafe filename, no download URL, or no published hash to verify against.",
                    entry.filename
                ),
                filename: Some(entry.filename.clone()),
            });
            continue;
        }
        let old = entries.iter().find(|m| {
            m.filename == entry.filename && normalized_content_type(&m.content_type) == entry_bucket
        });
        let Some(old) = old else { continue };
        if is_already_at_target_build(&manifest.minecraft_version, &target_version, old, &target)
            && live_file_matches_target_build(&instance_dir, old, &target)
        {
            continue;
        }
        let old_enabled = old.enabled;
        let new_filename = if old_enabled {
            target.filename.clone()
        } else {
            format!("{}.disabled", target.filename)
        };
        let bucket = entry_bucket;
        if !seen_targets.insert((bucket.clone(), new_filename.clone())) {
            rejection.push(RejectionReason {
                code: "ERR_MIGRATION_DUPLICATE_TARGET".into(),
                message: format!(
                    "{} and another entry both resolve to {new_filename}; refusing an ambiguous swap.",
                    old.filename
                ),
                filename: Some(old.filename.clone()),
            });
            continue;
        }
        if target.is_prerelease {
            warnings.push(format!(
                "{} will migrate to prerelease build {} ({}).",
                entry.filename, target.version_number, target.filename
            ));
        }
        swaps.push(PlannedSwap {
            old_filename: old.filename.clone(),
            content_type: bucket,
            old_enabled,
            new_filename,
            target,
        });
    }
    let swapped_sources: BTreeSet<(String, String)> = swaps
        .iter()
        .map(|s| (s.content_type.clone(), s.old_filename.clone()))
        .collect();
    let unswapped_targets: BTreeSet<(String, String)> = entries
        .iter()
        .filter_map(|m| {
            let bucket = normalized_content_type(&m.content_type).to_string();
            let key = (bucket.clone(), m.filename.clone());
            (!swapped_sources.contains(&key)).then_some(key)
        })
        .collect();
    for swap in &swaps {
        let target_base = base_filename(&swap.new_filename).to_string();
        if unswapped_targets.contains(&(swap.content_type.clone(), target_base.clone())) {
            rejection.push(RejectionReason {
                code: "ERR_MIGRATION_DUPLICATE_TARGET".into(),
                message: format!(
                    "{} resolves to {}, which collides with an unswapped entry.",
                    swap.old_filename, swap.new_filename
                ),
                filename: Some(swap.old_filename.clone()),
            });
        }
    }
    swaps.sort_by(|a, b| {
        (&a.content_type, &a.old_filename).cmp(&(&b.content_type, &b.old_filename))
    });

    if !rejection.is_empty() {
        return Err(MigrationRejection {
            reasons: rejection,
            report: Some(report),
        });
    }

    // Loader target from the signed catalog (never from the network).
    let target_loader_version = match prechecked_exact_loader {
        Some(resolved) => resolved,
        None => resolve_target_loader_version(&normalized_loader, &target_version, None)?,
    };
    let target_loader_digest = if is_vanilla(&normalized_loader) {
        None
    } else if let Some(lv) = target_loader_version.as_deref() {
        crate::loader_manifests::active_catalog()
            .find_entry(&normalized_loader, &target_version, lv)
            .map(hash_serializable)
    } else {
        None
    };
    let same_mc_exact =
        matches!(target_spec, TargetSpec::Exact(_)) && target_version == manifest.minecraft_version;
    if same_mc_exact && swaps.is_empty() {
        warnings.push(format!(
            "Minecraft version stays on {target_version}; no content swaps are needed for this loader build change."
        ));
    }
    let recorded_target = match target_spec {
        TargetSpec::Latest(_) => MigrationTarget::Latest {
            minecraft: target_version.clone(),
        },
        TargetSpec::Exact(_) => MigrationTarget::Exact {
            minecraft: target_version.clone(),
            loader: exact_loader.unwrap_or_else(|| normalized_loader.clone()),
            loader_version: exact_loader_version.unwrap_or_default(),
        },
    };
    let manifest_content_hash = Some(manifest_content_digest(&manifest));

    let mut plan = MigrationPlan {
        instance_id,
        target: recorded_target,
        source_version: manifest.minecraft_version,
        target_version,
        loader: manifest.loader,
        source_loader_version: manifest.loader_version,
        target_loader_version,
        swaps,
        blockers,
        warnings,
        fingerprint: String::new(),
        instance_state_hash: String::new(),
        target_loader_digest,
        manifest_content_hash,
        report,
    };
    let noop_report_warning = format!(
        "Source and target are both {}; report is a no-op check.",
        plan.source_version
    );
    plan.warnings.extend(
        plan.report
            .warnings
            .iter()
            .filter(|w| !(same_mc_exact && **w == noop_report_warning))
            .cloned(),
    );
    let live_index = agora_core::snapshot::live_file_index(
        &instance_dir,
        crate::snapshot_scope::tracked_entries(),
    )
    .map_err(|error| reject("ERR_MIGRATION_STATE", error, None))?;
    plan.instance_state_hash = hash_serializable(&live_index);
    plan.fingerprint = plan_fingerprint(&plan);
    Ok(plan)
}

fn classify_rejection(report: &MigrationReport) -> Vec<RejectionReason> {
    let mut reasons = Vec::new();
    for entry in &report.mods {
        let (code, detail) = match entry.status {
            MigrationStatus::Ready => continue,
            MigrationStatus::NotYet => (
                "ERR_MIGRATION_NOT_READY",
                "has no build for the target version yet",
            ),
            MigrationStatus::Abandoned => (
                "ERR_MIGRATION_NOT_READY",
                "appears abandoned upstream and has no target build",
            ),
            MigrationStatus::Superseded => (
                "ERR_MIGRATION_NOT_READY",
                "is superseded and will not move on its own",
            ),
            MigrationStatus::Unknown => (
                "ERR_MIGRATION_NOT_READY",
                "could not be checked (network or privacy gate); the report is incomplete",
            ),
            MigrationStatus::Unclassifiable => (
                "ERR_MIGRATION_NEEDS_REVIEW",
                "has no Modrinth identity and cannot be checked automatically",
            ),
        };
        reasons.push(RejectionReason {
            code: code.into(),
            message: format!("{} {}.", entry.filename, detail),
            filename: Some(entry.filename.clone()),
        });
    }
    reasons
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

/// Execute a previously planned migration. All-or-nothing with the rollback
/// semantics documented at the module head.
pub async fn execute_migration(
    ctx: &Ctx,
    plan: &MigrationPlan,
    provisioner: &dyn LoaderProvisioner,
    fetcher: &dyn ArtifactFetcher,
    skip_health_scan: bool,
    accept_blockers: bool,
) -> MigrationOutcome {
    // The plan lists what will be left behind; proceeding past it has to be a
    // decision the user actually made, not a default.
    if !plan.blockers.is_empty() && !accept_blockers {
        return MigrationOutcome::Blocked {
            reasons: plan.blockers.clone(),
            report: Some(plan.report.clone()),
        };
    }
    // Every `failed(..)` return below happens before the instance's files,
    // manifest or DB row are touched (staging lives under `.agora/staging`
    // and is cleaned up), so the instance is unchanged.
    let failed = |phase: &str, error: String| MigrationOutcome::Failed {
        phase: phase.to_string(),
        error,
        rolled_back: false,
        instance_changed: false,
        snapshot_id: None,
    };

    let instance_id = match sanitize_instance_id(&plan.instance_id) {
        Ok(id) => id,
        Err(error) => return failed("precondition", error.to_string()),
    };
    // The instance lock, as the guard staged apply takes. The running-session check below stays
    // this migration's own answer to "is the game using it".
    let guard = match InstanceGuard::for_mutation_while_running_async(
        ctx,
        &instance_id,
        "version-migration",
    )
    .await
    {
        Ok(guard) => guard,
        Err(error) => return failed("lock", error.to_string()),
    };
    if ctx
        .process_session_manager
        .list()
        .iter()
        .any(|session| session.instance_id == instance_id)
    {
        return failed(
            "precondition",
            format!("Instance '{instance_id}' is running; stop it before migrating."),
        );
    }

    let instance_dir = match ctx.paths.instance_dir(&instance_id) {
        Ok(dir) => dir,
        Err(error) => return failed("precondition", error.to_string()),
    };

    match agora_core::snapshot::snapshot_readiness(&instance_dir) {
        agora_core::snapshot::SnapshotReadiness::Ready => {}
        agora_core::snapshot::SnapshotReadiness::Pending => {
            return failed(
                "precondition",
                "The instance is still finalizing its initial recovery snapshot. Try again shortly."
                    .into(),
            );
        }
        agora_core::snapshot::SnapshotReadiness::Failed => {
            return failed(
                "precondition",
                agora_core::snapshot::snapshot_readiness_error(&instance_dir)
                    .unwrap_or_else(|| "The initial recovery snapshot failed.".into()),
            );
        }
    }

    // Precondition revalidation: the plan must still describe reality.
    let (manifest, row) = match load_instance(ctx, &instance_id) {
        Ok(pair) => pair,
        Err(error) => return failed("precondition", error.to_string()),
    };
    // The lock is the only consent gate, as in `plan_migration`: an unlocked pack instance was
    // planned with a warning and migrates.
    if manifest.is_locked || row.is_locked {
        return failed(
            "precondition",
            "The instance became locked after planning.".into(),
        );
    }
    if let Some(reason) = plan_is_stale(plan, &manifest) {
        return failed("precondition", reason);
    }
    // Same freshness rule the install pipeline applies: the live file index
    // must match what the plan reviewed, so untracked drift (a file dropped
    // into mods/ without a manifest entry) aborts the migration too.
    let live_index = match agora_core::snapshot::live_file_index(
        &instance_dir,
        crate::snapshot_scope::tracked_entries(),
    ) {
        Ok(index) => index,
        Err(error) => return failed("precondition", error),
    };
    if hash_serializable(&live_index) != plan.instance_state_hash {
        return failed(
            "precondition",
            "The instance changed after planning. Re-plan the migration.".into(),
        );
    }

    // 1. Loader material first: shared cache, harmless residue, zero instance
    //    risk (same ordering rule the install pipeline uses).
    if let Some(loader_version) = &plan.target_loader_version {
        let normalized_loader = normalize_manifest_loader(&plan.loader);
        if let Err(error) = provisioner
            .ensure_loader(&normalized_loader, &plan.target_version, loader_version)
            .await
        {
            return failed("loader-provision", error.to_string());
        }
    }

    let staging_dir = instance_dir
        .join(".agora")
        .join("staging")
        .join(format!("migration-{}", plan.fingerprint));
    let artifacts_dir = staging_dir.join("artifacts");
    let mut stored_artifacts: BTreeMap<String, crate::content_bridge::StoredFile> = BTreeMap::new();

    // 2. Stage + verify every replacement artifact.
    if let Err(error) = std::fs::create_dir_all(&artifacts_dir) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return failed(
            "staging",
            format!("failed to create staging directory: {error}"),
        );
    }
    for swap in &plan.swaps {
        let bytes = match fetcher.fetch(&swap.target.download_url).await {
            Ok(bytes) => bytes,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return failed(
                    "staging",
                    format!("failed to download {}: {error}", swap.old_filename),
                );
            }
        };
        if let Err(error) = verify_artifact_bytes(&bytes, &swap.target) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return failed(
                "staging",
                format!("verification failed for {}: {error}", swap.old_filename),
            );
        }
        if let Err(error) = write_staged(&artifacts_dir.join(staging_artifact_name(swap)), &bytes) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return failed("staging", error);
        }
        let stored = match crate::content_bridge::store_bytes(
            ctx,
            &format!(
                "{}/{}",
                content_subdir(&swap.content_type),
                swap.new_filename
            ),
            &bytes,
            Some(swap.target.version_number.as_str()),
            Some(swap.target.download_url.as_str()),
        ) {
            Ok(stored) => stored,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return failed("staging", error.to_string());
            }
        };
        if let Some(stored) = stored {
            stored_artifacts.insert(staging_artifact_name(swap), stored);
        }
    }

    // 3. Build the future manifest (content + version fields) and serialize
    //    it before any mutation, so serialization/disk failures are free.
    let (future_manifest, future_manifest_bytes) =
        match build_future_manifest(plan, &manifest, &artifacts_dir, &stored_artifacts) {
            Ok(pair) => pair,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return failed("prepare", error);
            }
        };
    let prepared_path = staging_dir.join("instance_manifest.next.json");
    if let Err(error) = write_staged(&prepared_path, &future_manifest_bytes) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return failed("prepare", error);
    }

    // 4. Mandatory recovery snapshot of the pre-migration state.
    if let Err(error) =
        crate::pack_inventory::pack_state::materialize_legacy_baseline(ctx, &guard, &instance_dir)
    {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return failed("snapshot", error.to_string());
    }
    let snapshot = match agora_core::snapshot::create_snapshot_with_origin(
        &instance_dir,
        Some(&format!(
            "migration-{}",
            &plan.fingerprint[..16.min(plan.fingerprint.len())]
        )),
        crate::snapshot_scope::tracked_entries(),
        agora_core::snapshot::SnapshotOrigin::Migration,
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return failed("snapshot", format!("Snapshot failed before apply: {error}"));
        }
    };
    let snapshot_id = snapshot.id.clone();

    // 5. Apply the swaps, the manifest and the instance row together (MASTER_SPEC §32.4): the files
    //    are staged and moved, then the row's compare-and-set and this apply's receipt commit in one
    //    transaction, which is the commit point. A crash before it leaves the old files and the old
    //    row; a crash after it is finished by the startup pass. Never old files with a new row.
    let mut conn = match ctx.db() {
        Ok(conn) => conn,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return failed("apply", format!("local state failed: {error}"));
        }
    };
    // The staging and the commit are blocking file work under the guard the stage borrows: the
    // runtime's worker hands its other tasks off first.
    let mut stage = match crate::install_pipeline::blocking_in_place(|| {
        Stage::begin_with_receipts(&guard, &instance_dir, &conn)
    }) {
        Ok(stage) => stage,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return failed("apply", error.to_string());
        }
    };
    if let Err(error) = crate::install_pipeline::blocking_in_place(|| {
        stage_migration(
            plan,
            ctx,
            &mut stage,
            &instance_dir,
            &staging_dir,
            &stored_artifacts,
            None,
        )
    }) {
        // Nothing in the instance changed yet: dropping the stage removes it.
        drop(stage);
        let _ = std::fs::remove_dir_all(&staging_dir);
        return MigrationOutcome::RolledBack {
            phase: "apply".into(),
            error: format!("Apply failed before commit; every change was reversed: {error}"),
            snapshot_id: Some(snapshot_id),
            health_report: None,
        };
    }
    #[cfg(test)]
    if let Some(boundary) = MIGRATION_TEST_CRASH.with(|slot| slot.take()) {
        stage.crash_at(boundary);
    }
    let row_failed = std::cell::Cell::new(false);
    let committed = crate::install_pipeline::blocking_in_place(|| {
        stage.commit_with_receipt(&mut conn, |tx| {
            update_migration_row(
                tx,
                &instance_id,
                &plan.loader,
                &plan.source_version,
                &plan.source_loader_version,
                &plan.target_version,
                &new_loader_version(plan),
            )
            .map(|_| ())
            .map_err(|error| {
                row_failed.set(true);
                LauncherError::Generic {
                    code: "ERR_STAGED_APPLY".into(),
                    message: error,
                }
            })
        })
    });
    let report = match committed {
        Ok(report) => report,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            let phase = if row_failed.get() {
                "db-commit"
            } else {
                "apply"
            };
            let message = error.to_string();
            // What the instance is now comes from the commit's own answer, never from its text.
            return match error.state {
                NotApplied::Unchanged => MigrationOutcome::Failed {
                    phase: phase.into(),
                    error: format!(
                        "The migration was refused before anything was changed: {message}"
                    ),
                    rolled_back: false,
                    instance_changed: false,
                    snapshot_id: Some(snapshot_id),
                },
                NotApplied::RolledBack => MigrationOutcome::RolledBack {
                    phase: phase.into(),
                    error: if row_failed.get() {
                        format!("The instance row could not be committed; files and manifest were restored: {message}")
                    } else {
                        format!("Apply failed before commit; every change was reversed: {message}")
                    },
                    snapshot_id: Some(snapshot_id),
                    health_report: None,
                },
                NotApplied::RecoveryPending => MigrationOutcome::Failed {
                    phase: phase.into(),
                    error: format!("{message}; restore snapshot {snapshot_id} to recover"),
                    rolled_back: false,
                    instance_changed: true,
                    snapshot_id: Some(snapshot_id),
                },
            };
        }
    };
    // A file the user had changed was kept, not replaced: say where, so it can be found.
    let kept_aside: Vec<String> = report
        .kept_aside
        .iter()
        .map(|kept| {
            format!(
                "{} was changed outside Agora, so it was kept at {} instead of being replaced.",
                kept.path.as_str(),
                kept.kept_at.display()
            )
        })
        .collect();

    // 7. Post-commit cache invalidation (advisory), then the health gate.
    let _ = agora_core::snapshot::mark_instance_mutated(&instance_dir);
    let _ = crate::health::invalidate_health_cache(&instance_dir);
    let _ = std::fs::remove_dir_all(&staging_dir);

    let health = if skip_health_scan {
        None
    } else {
        let registry_db = ctx
            .paths
            .registry_db()
            .exists()
            .then(|| ctx.paths.registry_db());
        Some(crate::health::cached_health(
            &instance_dir,
            &future_manifest,
            registry_db.as_deref(),
            None,
        ))
    };
    if let Some(report) = &health {
        if !report.blockers.is_empty() {
            // A committed migration that health-checks red is exactly the
            // crash-loop case: undo it completely, snapshot restore + DB
            // revert, rather than hand the user a broken instance.
            let restore = agora_core::snapshot::restore_snapshot(
                &instance_dir,
                &snapshot_id,
                crate::snapshot_scope::tracked_entries(),
            );
            if let Err(error) = restore {
                return MigrationOutcome::Failed {
                    phase: "health".into(),
                    error: format!(
                        "Post-migration health found blockers ({}) but automatic restore failed ({error}); restore snapshot {snapshot_id} to recover",
                        report.blockers.iter().map(|b| b.message.clone()).collect::<Vec<_>>().join("; ")
                    ),
                    rolled_back: false,
                    instance_changed: true,
                    snapshot_id: Some(snapshot_id),
                };
            }
            let revert = commit_migration_db(
                ctx,
                &instance_id,
                &plan.loader,
                &plan.target_version,
                &new_loader_version(plan),
                &plan.source_version,
                &plan.source_loader_version,
            );
            let _ = agora_core::snapshot::mark_instance_mutated(&instance_dir);
            let _ = crate::health::invalidate_health_cache(&instance_dir);
            return match revert {
                Ok(1) => MigrationOutcome::RolledBack {
                    phase: "health".into(),
                    error: format!(
                        "Post-migration health found blockers; the instance was fully restored to {}: {}",
                        plan.source_version,
                        report.blockers.iter().map(|b| b.message.clone()).collect::<Vec<_>>().join("; ")
                    ),
                    snapshot_id: Some(snapshot_id),
                    health_report: Some(report.clone()),
                },
                other => MigrationOutcome::Failed {
                    phase: "health-db-revert".into(),
                    error: format!(
                        "Instance files were restored but the database row could not be reverted ({other:?}); repair the instance tuple before launching"
                    ),
                    rolled_back: true,
                    instance_changed: true,
                    snapshot_id: Some(snapshot_id),
                },
            };
        }
    }

    MigrationOutcome::Migrated {
        instance_id,
        from_version: plan.source_version.clone(),
        to_version: plan.target_version.clone(),
        loader_version: plan.target_loader_version.clone(),
        replaced: plan
            .swaps
            .iter()
            .map(|swap| swap.old_filename.clone())
            .collect(),
        snapshot_id,
        warnings: plan.warnings.iter().cloned().chain(kept_aside).collect(),
        health,
    }
}

/// Plan + execute in one call — the entry point adapters reach for.
pub async fn migrate_instance(
    ctx: &Ctx,
    instance_id: &str,
    target_version: &str,
    services: &MigrationServices<'_>,
    accept_blockers: bool,
) -> MigrationOutcome {
    migrate_instance_for_target(
        ctx,
        instance_id,
        TargetSpec::Latest(target_version),
        services,
        accept_blockers,
    )
    .await
}

/// Plan + execute an exact-target migration in one call.
pub async fn migrate_instance_exact(
    ctx: &Ctx,
    instance_id: &str,
    target: &ExactMigrationTarget,
    services: &MigrationServices<'_>,
    accept_blockers: bool,
) -> MigrationOutcome {
    migrate_instance_for_target(
        ctx,
        instance_id,
        TargetSpec::Exact(target),
        services,
        accept_blockers,
    )
    .await
}

async fn migrate_instance_for_target(
    ctx: &Ctx,
    instance_id: &str,
    target_spec: TargetSpec<'_>,
    services: &MigrationServices<'_>,
    accept_blockers: bool,
) -> MigrationOutcome {
    let plan = match plan_migration_for_target(
        ctx,
        instance_id,
        target_spec,
        services.checker,
        services.successors,
    )
    .await
    {
        Ok(plan) => plan,
        Err(rejection) => {
            return MigrationOutcome::Blocked {
                reasons: rejection.reasons,
                report: rejection.report,
            }
        }
    };
    execute_migration(
        ctx,
        &plan,
        services.provisioner,
        services.fetcher,
        services.skip_health_scan,
        accept_blockers,
    )
    .await
}

// ---------------------------------------------------------------------------
// Ctx-owned facade for the desktop/CLI adapters
// ---------------------------------------------------------------------------

/// Convenience wrapper wiring the live seams. The pure entry points above
/// remain available for hosts that want their own provisioner/fetcher.
#[derive(Clone)]
pub struct VersionMigrationService {
    ctx: Ctx,
    successors: std::sync::Arc<dyn SuccessorLookup>,
}

impl VersionMigrationService {
    pub fn new(ctx: Ctx) -> Self {
        Self {
            ctx,
            successors: std::sync::Arc::new(crate::migration_report::NoopSuccessorLookup),
        }
    }

    pub fn with_successor_lookup(mut self, lookup: std::sync::Arc<dyn SuccessorLookup>) -> Self {
        self.successors = lookup;
        self
    }

    #[allow(clippy::result_large_err)]
    pub async fn plan(
        &self,
        instance_id: &str,
        target_version: &str,
    ) -> Result<MigrationPlan, MigrationRejection> {
        let checker = crate::migration_report::LiveModrinthChecker::new(self.ctx.clone());
        let mut plan = plan_migration(
            &self.ctx,
            instance_id,
            target_version,
            &checker,
            self.successors.as_ref(),
        )
        .await?;
        self.apply_friendly_names_to_plan(&mut plan).await;
        Ok(plan)
    }

    /// Plan an exact-target migration for `{ minecraft, loader, loader_version }`.
    #[allow(clippy::result_large_err)]
    pub async fn plan_exact(
        &self,
        instance_id: &str,
        target: &ExactMigrationTarget,
    ) -> Result<MigrationPlan, MigrationRejection> {
        let checker = crate::migration_report::LiveModrinthChecker::new(self.ctx.clone());
        let mut plan = plan_exact_migration(
            &self.ctx,
            instance_id,
            target,
            &checker,
            self.successors.as_ref(),
        )
        .await?;
        self.apply_friendly_names_to_plan(&mut plan).await;
        Ok(plan)
    }

    async fn apply_friendly_names_to_plan(&self, plan: &mut MigrationPlan) {
        // Display-only (the fingerprint excludes the report), so it is done
        // here rather than inside the pure planner.
        if let Ok(manifest) = self
            .ctx
            .paths
            .instance_manifest(&plan.instance_id)
            .and_then(|path| agora_core::helpers::read_manifest(&path))
        {
            let installed: Vec<InstalledMod> = manifest
                .mods
                .iter()
                .chain(manifest.resourcepacks.iter())
                .chain(manifest.shaders.iter())
                .chain(manifest.datapacks.iter())
                .cloned()
                .collect();
            crate::migration_report::apply_friendly_names(&self.ctx, &installed, &mut plan.report)
                .await;
        }
    }

    /// `accept_blockers` is the user's answer to the plan's `blockers` list:
    /// proceed and leave those entries at their current version, or stop.
    pub async fn migrate(
        &self,
        instance_id: &str,
        target_version: &str,
        accept_blockers: bool,
    ) -> MigrationOutcome {
        let checker = crate::migration_report::LiveModrinthChecker::new(self.ctx.clone());
        let provisioner =
            LiveLoaderProvisioner::new(crate::loader_service::LoaderService::new(self.ctx.clone()));
        let services = MigrationServices {
            checker: &checker,
            successors: self.successors.as_ref(),
            provisioner: &provisioner,
            fetcher: &HttpArtifactFetcher,
            skip_health_scan: false,
        };
        migrate_instance(
            &self.ctx,
            instance_id,
            target_version,
            &services,
            accept_blockers,
        )
        .await
    }

    /// Plan and execute an exact-target migration for `{ minecraft, loader, loader_version }`.
    pub async fn migrate_exact(
        &self,
        instance_id: &str,
        target: &ExactMigrationTarget,
        accept_blockers: bool,
    ) -> MigrationOutcome {
        let checker = crate::migration_report::LiveModrinthChecker::new(self.ctx.clone());
        let provisioner =
            LiveLoaderProvisioner::new(crate::loader_service::LoaderService::new(self.ctx.clone()));
        let services = MigrationServices {
            checker: &checker,
            successors: self.successors.as_ref(),
            provisioner: &provisioner,
            fetcher: &HttpArtifactFetcher,
            skip_health_scan: false,
        };
        migrate_instance_exact(&self.ctx, instance_id, target, &services, accept_blockers).await
    }
}

// ---------------------------------------------------------------------------
// Internals
// ---------------------------------------------------------------------------

fn reject(code: &str, message: impl Into<String>, filename: Option<String>) -> MigrationRejection {
    MigrationRejection {
        reasons: vec![RejectionReason {
            code: code.into(),
            message: message.into(),
            filename,
        }],
        report: None,
    }
}

fn sanitize_instance_id(instance_id: &str) -> LauncherResult<String> {
    let sanitized = agora_game_api::path::sanitize_id(instance_id);
    agora_game_api::path::validate_path_component(&sanitized)?;
    Ok(sanitized)
}

/// Manifest + DB row, with the same tuple-consistency rule the loader service
/// enforces: a mismatched DB/manifest pair must be repaired before we move it.
fn load_instance(
    ctx: &Ctx,
    instance_id: &str,
) -> LauncherResult<(InstanceManifest, agora_core::models::InstanceRow)> {
    let manifest_path = ctx.paths.instance_manifest(instance_id)?;
    let manifest = agora_core::helpers::read_manifest(&manifest_path)?;
    let conn = ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
    let row = agora_core::db::get_instance(&conn, instance_id)
        .map_err(|_| LauncherError::LocalStateFailed)?
        .ok_or_else(|| LauncherError::Generic {
            code: "ERR_INSTANCE_NOT_FOUND".into(),
            message: format!("Instance '{instance_id}' not found"),
        })?;
    if row.loader != manifest.loader
        || row.minecraft_version != manifest.minecraft_version
        || row.loader_version != manifest.loader_version
    {
        return Err(LauncherError::Generic {
            code: "ERR_LOADER_TUPLE_MISMATCH".into(),
            message: format!(
                "Instance '{instance_id}' has a mismatched loader tuple between the database and its manifest; repair the instance before migrating."
            ),
        });
    }
    Ok((manifest, row))
}

fn is_vanilla(loader: &str) -> bool {
    matches!(loader.trim().to_ascii_lowercase().as_str(), "" | "vanilla")
}

/// Normalize a manifest loader name once at the input boundary.
/// Legacy manifests use `""` for vanilla (`models.rs`, `health.rs`, etc.).
fn normalize_manifest_loader(loader: &str) -> String {
    if is_vanilla(loader) {
        "vanilla".to_string()
    } else {
        loader.trim().to_ascii_lowercase()
    }
}

/// Normalize an explicit caller-supplied exact-target loader.
/// An empty string stays empty so the caller is forced to name `"vanilla"` explicitly.
fn normalize_exact_loader(loader: &str) -> String {
    loader.trim().to_ascii_lowercase()
}

pub(crate) fn loaders_match(a: &str, b: &str) -> bool {
    if is_vanilla(a) && is_vanilla(b) {
        return true;
    }
    if is_vanilla(a) || is_vanilla(b) {
        return false;
    }
    a.trim().eq_ignore_ascii_case(b.trim())
}

fn is_exact_noop(
    manifest: &InstanceManifest,
    target_mc: &str,
    target_loader_version: &str,
) -> bool {
    let current_mc = manifest.minecraft_version.trim();
    let target_mc = target_mc.trim();
    if current_mc.is_empty() || target_mc.is_empty() || current_mc != target_mc {
        return false;
    }
    if is_vanilla(&manifest.loader) {
        return target_loader_version.trim().is_empty()
            && manifest.loader_version.trim().is_empty();
    }
    let current_lv = manifest.loader_version.trim();
    let target_lv = target_loader_version.trim();
    !current_lv.is_empty() && !target_lv.is_empty() && current_lv == target_lv
}

pub(crate) fn is_already_at_target_build(
    source_mc: &str,
    target_mc: &str,
    old: &InstalledMod,
    target: &TargetBuildInfo,
) -> bool {
    let source_mc = source_mc.trim();
    let target_mc = target_mc.trim();
    let Some(old_ver) = old
        .version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let target_ver = target.version_number.trim();
    if source_mc.is_empty()
        || target_mc.is_empty()
        || target_ver.is_empty()
        || target.filename.trim().is_empty()
    {
        return false;
    }
    source_mc == target_mc
        && base_filename(&old.filename) == target.filename
        && old_ver == target_ver
        && old.hash_verified
        && has_verifiable_hash(target)
}

fn live_file_matches_target_build(
    instance_dir: &Path,
    old: &InstalledMod,
    target: &TargetBuildInfo,
) -> bool {
    let live = instance_dir
        .join(content_subdir(&old.content_type))
        .join(effective_installed_filename(old));
    let Ok(bytes) = std::fs::read(&live) else {
        return false;
    };
    if verify_artifact_bytes(&bytes, target).is_err() {
        return false;
    }
    let recorded = old.sha256.trim();
    !recorded.is_empty() && crate::hash::sha256_hex(&bytes).eq_ignore_ascii_case(recorded)
}

#[allow(clippy::result_large_err)]
fn resolve_target_loader_version(
    loader: &str,
    target_version: &str,
    exact_loader_version: Option<&str>,
) -> Result<Option<String>, MigrationRejection> {
    if exact_loader_version.is_some() && loader.trim().is_empty() {
        return Err(reject(
            "ERR_MIGRATION_NO_LOADER",
            "Target loader must not be empty.",
            None,
        ));
    }
    let normalized_loader = normalize_manifest_loader(loader);
    if is_vanilla(&normalized_loader) {
        if let Some(requested) = exact_loader_version {
            if !requested.trim().is_empty() {
                return Err(reject(
                    "ERR_MIGRATION_LOADER_VERSION_MISSING",
                    format!("Vanilla does not use a loader version (got '{requested}')."),
                    None,
                ));
            }
        }
        return Ok(None);
    }
    let catalog = crate::loader_manifests::active_catalog();
    let candidates = catalog.list_versions(&normalized_loader, target_version);
    match exact_loader_version {
        None => {
            let best = candidates
                .iter()
                .map(|entry| entry.loader_version.as_str())
                .max_by(|a, b| agora_core::version_match::compare_versions(a, b));
            match best {
                Some(version) => Ok(Some(version.to_string())),
                None => Err(reject(
                    "ERR_MIGRATION_NO_LOADER",
                    format!(
                        "The signed loader catalog has no {normalized_loader} build for Minecraft {target_version}; the loader cannot be reinstalled."
                    ),
                    None,
                )),
            }
        }
        Some(requested) => {
            let requested = requested.trim();
            if requested.is_empty() {
                return Err(reject(
                    "ERR_MIGRATION_LOADER_VERSION_MISSING",
                    format!(
                        "Exact migration target for {normalized_loader} on Minecraft {target_version} requires a non-empty loader version."
                    ),
                    None,
                ));
            }
            if candidates
                .iter()
                .any(|entry| entry.loader_version == requested)
            {
                Ok(Some(requested.to_string()))
            } else {
                Err(reject(
                    "ERR_MIGRATION_LOADER_VERSION_MISSING",
                    format!(
                        "The signed loader catalog has no {normalized_loader} build '{requested}' for Minecraft {target_version}."
                    ),
                    None,
                ))
            }
        }
    }
}

fn manifest_content_digest(manifest: &InstanceManifest) -> String {
    #[derive(Serialize)]
    struct EntryDigest<'a> {
        bucket: &'a str,
        filename: &'a str,
        enabled: bool,
        update_pinned: bool,
        sha256: &'a str,
        object_sha256: Option<&'a str>,
        version: Option<&'a str>,
        modrinth_id: Option<&'a str>,
        registry_id: Option<&'a str>,
        hash_verified: bool,
    }
    #[derive(Serialize)]
    struct ManifestDigest<'a> {
        is_locked: bool,
        entries: Vec<EntryDigest<'a>>,
        worlds: Vec<&'a str>,
    }
    let entries: Vec<EntryDigest<'_>> = manifest
        .mods
        .iter()
        .chain(manifest.resourcepacks.iter())
        .chain(manifest.shaders.iter())
        .chain(manifest.datapacks.iter())
        .map(|entry| EntryDigest {
            bucket: normalized_content_type(&entry.content_type),
            filename: &entry.filename,
            enabled: entry.enabled,
            update_pinned: entry.update_pinned,
            sha256: &entry.sha256,
            object_sha256: entry.object_sha256.as_deref(),
            version: entry.version.as_deref(),
            modrinth_id: entry.modrinth_id.as_deref(),
            registry_id: entry.registry_id.as_deref(),
            hash_verified: entry.hash_verified,
        })
        .collect();
    let worlds: Vec<&str> = manifest
        .worlds
        .iter()
        .map(|w| w.filename.as_str())
        .collect();
    hash_serializable(&ManifestDigest {
        is_locked: manifest.is_locked,
        entries,
        worlds,
    })
}

/// Whether the plan still describes the instance on disk and its planned target.
fn plan_is_stale(plan: &MigrationPlan, manifest: &InstanceManifest) -> Option<String> {
    if manifest.is_locked {
        return Some("The instance became locked after planning. Re-plan the migration.".into());
    }
    if manifest.minecraft_version != plan.source_version
        || manifest.loader != plan.loader
        || manifest.loader_version != plan.source_loader_version
    {
        return Some(
            "The instance's version/loader tuple changed after planning. Re-plan the migration."
                .into(),
        );
    }
    let normalized_loader = normalize_manifest_loader(&plan.loader);
    match &plan.target {
        MigrationTarget::Latest { minecraft } => {
            if minecraft.trim().is_empty()
                || plan.target_version.trim().is_empty()
                || minecraft.trim() != plan.target_version
            {
                return Some(
                    "The migration plan's target no longer matches. Re-plan the migration.".into(),
                );
            }
            if manifest.minecraft_version == plan.target_version {
                return Some(
                    "The instance is already on the planned target version. Re-plan the migration."
                        .into(),
                );
            }
        }
        MigrationTarget::Exact {
            minecraft,
            loader,
            loader_version,
        } => {
            let expected_lv = if is_vanilla(&normalized_loader) {
                None
            } else {
                Some(loader_version.trim())
            };
            if minecraft.trim().is_empty()
                || loader.trim().is_empty()
                || minecraft.trim() != plan.target_version
                || !loaders_match(&normalized_loader, loader)
                || plan.target_loader_version.as_deref() != expected_lv
                || (is_vanilla(&normalized_loader) && !loader_version.trim().is_empty())
            {
                return Some(
                    "The migration plan's target no longer matches. Re-plan the migration.".into(),
                );
            }
            if !loaders_match(&manifest.loader, loader) {
                return Some(
                    "The instance's loader no longer matches the planned target loader. Re-plan the migration."
                        .into(),
                );
            }
            if is_exact_noop(manifest, minecraft.trim(), loader_version.trim()) {
                return Some(
                    "The instance is already on the planned exact target. Re-plan the migration."
                        .into(),
                );
            }
        }
    }
    if is_vanilla(&normalized_loader) {
        if plan.target_loader_version.is_some() {
            return Some(
                "A vanilla migration plan must not carry a loader version. Re-plan the migration."
                    .into(),
            );
        }
    } else if let Some(target_loader_version) = &plan.target_loader_version {
        let catalog = crate::loader_manifests::active_catalog();
        let Some(entry) = catalog.find_entry(
            &normalized_loader,
            &plan.target_version,
            target_loader_version,
        ) else {
            return Some(format!(
                "The planned {normalized_loader} loader build '{target_loader_version}' for Minecraft {} is no longer in the signed catalog. Re-plan the migration.",
                plan.target_version
            ));
        };
        if let Some(expected_digest) = &plan.target_loader_digest {
            if hash_serializable(entry) != *expected_digest {
                return Some(format!(
                    "The planned {normalized_loader} loader build '{target_loader_version}' for Minecraft {} changed in the signed catalog. Re-plan the migration.",
                    plan.target_version
                ));
            }
        }
    } else {
        return Some(
            "A non-vanilla migration plan is missing its target loader build. Re-plan the migration."
                .into(),
        );
    }
    if plan_fingerprint(plan) != plan.fingerprint {
        return Some(
            "The migration plan's target no longer matches its fingerprint. Re-plan the migration."
                .into(),
        );
    }
    if let Some(expected_manifest_hash) = &plan.manifest_content_hash {
        if manifest_content_digest(manifest) != *expected_manifest_hash {
            return Some(
                "The instance's installed content changed after planning. Re-plan the migration."
                    .into(),
            );
        }
    }
    let current: BTreeSet<(String, String)> = manifest
        .mods
        .iter()
        .chain(manifest.resourcepacks.iter())
        .chain(manifest.shaders.iter())
        .chain(manifest.datapacks.iter())
        .map(|entry| {
            (
                normalized_content_type(&entry.content_type).to_string(),
                entry.filename.clone(),
            )
        })
        .collect();
    let planned: BTreeSet<(String, String)> = plan
        .report
        .mods
        .iter()
        .map(|entry| {
            (
                normalized_content_type(&entry.content_type).to_string(),
                entry.filename.clone(),
            )
        })
        .collect();
    if current != planned {
        return Some(
            "The instance's installed content changed after planning. Re-plan the migration."
                .into(),
        );
    }
    None
}

fn new_loader_version(plan: &MigrationPlan) -> String {
    if is_vanilla(&plan.loader) {
        String::new()
    } else {
        plan.target_loader_version
            .clone()
            .unwrap_or_else(|| plan.source_loader_version.clone())
    }
}

fn staging_artifact_name(swap: &PlannedSwap) -> String {
    // Prefix with the identity so same-named artifacts from different buckets
    // cannot collide inside the flat staging/artifacts directory.
    format!(
        "{}--{}--{}",
        normalized_content_type(&swap.content_type),
        swap.old_filename,
        base_filename(&swap.new_filename)
    )
}

fn base_filename(name: &str) -> &str {
    name.strip_suffix(".disabled").unwrap_or(name)
}

fn effective_installed_filename(entry: &InstalledMod) -> String {
    if entry.enabled || entry.filename.ends_with(".disabled") {
        entry.filename.clone()
    } else {
        format!("{}.disabled", entry.filename)
    }
}

fn installed_identity(item: &InstalledMod) -> Option<String> {
    item.registry_id
        .clone()
        .or_else(|| item.modrinth_id.clone())
        .or_else(|| item.mod_jar_id.clone())
}

/// Content-type normalization and bucket accessors. These intentionally
/// mirror the private helpers in `install_pipeline`; keeping the migration
/// out of the pipeline's internals is the whole point of this module, and a
/// drift here would show up immediately in the swap tests.
fn normalized_content_type(content_type: &str) -> &str {
    match content_type {
        "resourcepack" | "resourcepacks" => "resourcepack",
        "shader" | "shaderpack" | "shaderpacks" => "shader",
        "datapack" | "datapacks" => "datapack",
        "world" | "worlds" => "world",
        _ => "mod",
    }
}

fn content_subdir(content_type: &str) -> &'static str {
    match normalized_content_type(content_type) {
        "resourcepack" => "resourcepacks",
        "shader" => "shaderpacks",
        "datapack" => "datapacks",
        "world" => "saves",
        _ => "mods",
    }
}

fn content_entries_mut<'a>(
    manifest: &'a mut InstanceManifest,
    content_type: &str,
) -> &'a mut Vec<InstalledMod> {
    match normalized_content_type(content_type) {
        "resourcepack" => &mut manifest.resourcepacks,
        "shader" => &mut manifest.shaders,
        "datapack" => &mut manifest.datapacks,
        "world" => &mut manifest.worlds,
        _ => &mut manifest.mods,
    }
}

pub(crate) fn validate_filename(filename: &str) -> Result<(), String> {
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\\')
        || Path::new(filename)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(filename)
    {
        Err(format!("artifact filename {filename:?} is unsafe"))
    } else {
        Ok(())
    }
}

pub(crate) fn has_verifiable_hash(target: &TargetBuildInfo) -> bool {
    let is_hex_of_len = |value: Option<&str>, len: usize| {
        value
            .map(str::trim)
            .is_some_and(|hash| hash.len() == len && hash.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    is_hex_of_len(target.sha512.as_deref(), 128) || is_hex_of_len(target.sha1.as_deref(), 40)
}

fn verify_artifact_bytes(bytes: &[u8], target: &TargetBuildInfo) -> Result<(), String> {
    if let Some(size) = target.size {
        if size != 0 && bytes.len() as u64 != size {
            return Err(format!(
                "size mismatch: expected {size}, received {}",
                bytes.len()
            ));
        }
    }
    let mut verified = false;
    if let Some(expected) = target.sha512.as_deref().map(str::trim) {
        if !expected.is_empty() {
            use sha2::Digest;
            let mut hasher = sha2::Sha512::new();
            hasher.update(bytes);
            let actual = format!("{:x}", hasher.finalize());
            if !actual.eq_ignore_ascii_case(expected) {
                return Err("SHA-512 mismatch".into());
            }
            verified = true;
        }
    }
    if let Some(expected) = target.sha1.as_deref().map(str::trim) {
        if !expected.is_empty() {
            use sha1::Digest;
            let mut hasher = sha1::Sha1::new();
            hasher.update(bytes);
            let actual = format!("{:x}", hasher.finalize());
            if !actual.eq_ignore_ascii_case(expected) {
                return Err("SHA-1 mismatch".into());
            }
            verified = true;
        }
    }
    if verified {
        Ok(())
    } else {
        Err("no published hash was available to verify against".into())
    }
}

/// Fetch one reviewed build and stage the same bytes that were verified.
pub(crate) async fn fetch_review_artifact(
    fetcher: &dyn ArtifactFetcher,
    target: &TargetBuildInfo,
    path: &Path,
) -> LauncherResult<Vec<u8>> {
    let bytes = fetcher.fetch(&target.download_url).await?;
    let checked = verify_artifact_bytes(&bytes, target).and_then(|()| write_staged(path, &bytes));
    checked.map_err(|error| pack_migration_error(format!("{}: {error}", target.filename)))?;
    Ok(bytes)
}

pub(crate) struct PackMigration {
    pub(crate) plan: MigrationPlan,
    pub(crate) manifest: InstanceManifest,
    pub(crate) paths: BTreeMap<String, Option<std::path::PathBuf>>,
    staging: std::path::PathBuf,
    stored: BTreeMap<String, crate::content_bridge::StoredFile>,
}

impl PackMigration {
    pub(crate) async fn prepare(
        ctx: &Ctx,
        plan: MigrationPlan,
        manifest: &InstanceManifest,
        review_root: &Path,
        fetcher: &dyn ArtifactFetcher,
    ) -> LauncherResult<Self> {
        let staging = review_root.join(uuid::Uuid::new_v4().to_string());
        let artifacts = staging.join("artifacts");
        crate::content_bridge::plain_folder_below(review_root, &artifacts)?;
        let mut stored = BTreeMap::new();
        let mut paths = BTreeMap::new();
        for swap in &plan.swaps {
            let filename = if swap.old_enabled {
                swap.old_filename.clone()
            } else {
                format!("{}.disabled", base_filename(&swap.old_filename))
            };
            let old = crate::content_bridge::content_path(&swap.content_type, &filename)?;
            paths.insert(old.as_str().into(), None);
        }
        for swap in &plan.swaps {
            let key = staging_artifact_name(swap);
            let artifact = artifacts.join(&key);
            let bytes = fetch_review_artifact(fetcher, &swap.target, &artifact).await?;
            let destination =
                crate::content_bridge::content_path(&swap.content_type, &swap.new_filename)?;
            if let Some(object) = crate::content_bridge::store_bytes(
                ctx,
                destination.as_str(),
                &bytes,
                Some(&swap.target.version_number),
                Some(&swap.target.download_url),
            )? {
                stored.insert(key, object);
            }
            paths.insert(destination.as_str().into(), Some(artifact));
        }
        let (manifest, _) = build_future_manifest(&plan, manifest, &artifacts, &stored)
            .map_err(pack_migration_error)?;
        Ok(Self {
            plan,
            manifest,
            paths,
            staging,
            stored,
        })
    }

    pub(crate) async fn provision(
        &self,
        provisioner: &dyn LoaderProvisioner,
    ) -> LauncherResult<()> {
        if let Some(loader_build) = &self.plan.target_loader_version {
            provisioner
                .ensure_loader(
                    &normalize_manifest_loader(&self.plan.loader),
                    &self.plan.target_version,
                    loader_build,
                )
                .await?;
        }
        Ok(())
    }

    pub(crate) fn planned_writes(&self, dir: &Path) -> LauncherResult<Vec<String>> {
        let mut writes: Vec<String> = self.paths.keys().cloned().collect();
        writes.push("instance_manifest.json".to_string());
        let manifest_path = dir.join("instance_manifest.json");
        if let Some(backup) = helpers::manifest_backup_filename(&manifest_path, &self.manifest)? {
            writes.push(backup);
        }
        Ok(writes)
    }

    pub(crate) fn check_current(&self, ctx: &Ctx, dir: &Path) -> LauncherResult<()> {
        match snapshot::snapshot_readiness(dir) {
            snapshot::SnapshotReadiness::Ready => {}
            snapshot::SnapshotReadiness::Pending => return Err(pack_migration_error("The instance is still finalizing its initial recovery snapshot. Try again shortly.")),
            snapshot::SnapshotReadiness::Failed => return Err(pack_migration_error(snapshot::snapshot_readiness_error(dir).unwrap_or_else(|| "The initial recovery snapshot failed.".into()))),
        }
        let plan = &self.plan;
        let (manifest, row) = load_instance(ctx, &plan.instance_id)?;
        if manifest.is_locked || row.is_locked {
            return Err(pack_migration_error(
                "The instance became locked after planning.",
            ));
        }
        if let Some(reason) = plan_is_stale(plan, &manifest) {
            return Err(pack_migration_error(reason));
        }
        let index = snapshot::live_file_index(dir, crate::snapshot_scope::tracked_entries())
            .map_err(pack_migration_error)?;
        if hash_serializable(&index) != plan.instance_state_hash {
            return Err(pack_migration_error(
                "The instance changed after planning. Review the pack change again.",
            ));
        }
        Ok(())
    }

    pub(crate) fn commit(
        &self,
        ctx: &Ctx,
        guard: &InstanceGuard,
        conn: &mut rusqlite::Connection,
        dir: &Path,
        parent: &SnapshotParent,
    ) -> LauncherResult<ApplyReport> {
        let mut stage = Stage::begin_with_receipts(guard, dir, conn)?;
        for swap in &self.plan.swaps {
            let path = self
                .staging
                .join("artifacts")
                .join(staging_artifact_name(swap));
            let bytes =
                std::fs::read(path).map_err(|error| pack_migration_error(error.to_string()))?;
            verify_artifact_bytes(&bytes, &swap.target).map_err(pack_migration_error)?;
        }
        stage_migration(
            &self.plan,
            ctx,
            &mut stage,
            dir,
            &self.staging,
            &self.stored,
            Some(&self.manifest),
        )
        .map_err(pack_migration_error)?;
        parent.stage_begin(&mut stage)?;
        let plan = &self.plan;
        let report = stage
            .commit_with_receipt(conn, |tx| {
                update_migration_row(
                    tx,
                    &plan.instance_id,
                    &plan.loader,
                    &plan.source_version,
                    &plan.source_loader_version,
                    &plan.target_version,
                    &new_loader_version(plan),
                )
                .map(|_| ())
                .map_err(pack_migration_error)
            })
            .map_err(|failure| failure.error)?;
        let _ = crate::health::invalidate_health_cache(dir);
        Ok(report)
    }
}

fn pack_migration_error(message: impl Into<String>) -> LauncherError {
    LauncherError::Generic {
        code: "ERR_PACK_UPDATE".into(),
        message: message.into(),
    }
}

fn write_staged(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let partial = path.with_extension("part");
    let mut file = std::fs::File::create(&partial)
        .map_err(|e| format!("failed to create staged {}: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("failed to write staged {}: {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("failed to sync staged {}: {e}", path.display()))?;
    std::fs::rename(&partial, path)
        .map_err(|e| format!("failed to finalize staged {}: {e}", path.display()))
}

/// Build the complete future manifest: every swap applied *and* the version
/// fields moved, so the single manifest rename commits the whole migration.
/// Returns the manifest plus the exact serialized bytes that will be committed.
fn build_future_manifest(
    plan: &MigrationPlan,
    current: &InstanceManifest,
    artifacts_dir: &Path,
    stored: &BTreeMap<String, crate::content_bridge::StoredFile>,
) -> Result<(InstanceManifest, Vec<u8>), String> {
    check_failpoint("prepare-manifest")?;
    let mut future = current.clone();
    for swap in &plan.swaps {
        let staged = artifacts_dir.join(staging_artifact_name(swap));
        let contents = std::fs::read(&staged)
            .map_err(|e| format!("failed to read staged {}: {e}", swap.new_filename))?;
        verify_artifact_bytes(&contents, &swap.target)
            .map_err(|e| format!("staged {} failed re-verification: {e}", swap.new_filename))?;
        let bucket = content_entries_mut(&mut future, &swap.content_type);
        let old_pos = bucket
            .iter()
            .position(|entry| entry.filename == swap.old_filename)
            .ok_or_else(|| format!("{} vanished during planning", swap.old_filename))?;
        let old = bucket.remove(old_pos);
        let jar = if normalized_content_type(&swap.content_type) == "mod" {
            crate::jar_metadata::parse_jar_metadata_for_loader_at_mc(
                &staged,
                &normalize_manifest_loader(&future.loader),
                &plan.target_version,
            )
        } else {
            agora_core::dependency_ops::JarDeps::default()
        };
        let entry_filename = base_filename(&swap.new_filename).to_string();
        let stored_file = stored.get(&staging_artifact_name(swap));
        let installed = InstalledMod {
            provider: None,
            update_pinned: false,
            pack_managed: PackOwnership::Player.pack_managed(),
            installed_as_dependency: old.installed_as_dependency,
            filename: entry_filename.clone(),
            registry_id: old.registry_id.clone(),
            modrinth_id: old.modrinth_id.clone(),
            // Provenance note: the replacement bytes come from the same
            // upstream that classified this entry as ready, so the recorded
            // source family is preserved rather than rewritten.
            source: old.source.clone(),
            source_url: Some(swap.target.download_url.clone()),
            version: Some(swap.target.version_number.clone()),
            sha256: crate::hash::sha256_hex(&contents),
            hash_verified: true,
            installed_at: chrono::Utc::now().to_rfc3339(),
            java_packages: jar.java_packages,
            mod_jar_id: jar.mod_jar_id.or_else(|| installed_identity(&old)),
            depends_on: jar.depends_on,
            optional_deps: jar.optional_deps,
            incompatible_deps: jar.incompatible_deps,
            provided_mod_ids: jar
                .provided_mods
                .iter()
                .map(|provided| provided.mod_id.clone())
                .collect(),
            enabled: old.enabled,
            content_type: normalized_content_type(&swap.content_type).to_string(),

            content_item_id: stored_file.map(|file| file.item_id.clone()),
            object_sha256: stored_file.map(|file| file.sha256.clone()),
        };
        // Only replace the exact entry named by `swap.old_filename` in `swap.content_type`;
        // never delete other entries (such as pinned player mods) even if they share an id.
        content_entries_mut(&mut future, &installed.content_type).push(installed);
    }
    future.minecraft_version = plan.target_version.clone();
    if is_vanilla(&future.loader) {
        future.loader_version.clear();
    } else if let Some(loader_version) = &plan.target_loader_version {
        future.loader_version = loader_version.clone();
    }
    let bytes = serde_json::to_vec_pretty(&future.to_disk_value().map_err(|e| e.to_string())?)
        .map_err(|e| format!("failed to serialize future manifest: {e}"))?;
    Ok((future, bytes))
}

/// Stage the migration's swaps and its new manifest. Nothing in the instance changes here.
///
/// Each old file is removed only while it is what the manifest recorded; a jar changed outside
/// Agora is kept aside instead (staged apply). A swap that keeps the file name is one replacement.
fn stage_migration(
    plan: &MigrationPlan,
    ctx: &Ctx,
    stage: &mut Stage<'_>,
    instance_dir: &Path,
    staging_dir: &Path,
    stored: &BTreeMap<String, crate::content_bridge::StoredFile>,
    reviewed_manifest: Option<&InstanceManifest>,
) -> Result<(), String> {
    let manifest_path = instance_dir.join("instance_manifest.json");
    let artifacts_dir = staging_dir.join("artifacts");

    // Read the live manifest to locate each old entry's real file (disabled
    // entries may live under a `.disabled` name).
    let current = agora_core::helpers::read_manifest(&manifest_path)
        .map_err(|e| format!("failed to read manifest during apply: {e}"))?;
    if current.is_read_only() {
        return Err("instance manifest is read-only: written by a newer Agora".into());
    }
    if !stored.is_empty() {
        // A link to a protected object can only be moved out of a folder that grants delete-child.
        crate::content_bridge::ensure_folder_can_delete_children(instance_dir, stage.dir())
            .map_err(|error| format!("could not make the staging area safe to clean: {error}"))?;
    }

    let mut removals: Vec<(agora_game_api::StrictRelPath, Expect, String)> = Vec::new();
    for swap in &plan.swaps {
        let entry = current
            .mods
            .iter()
            .chain(current.resourcepacks.iter())
            .chain(current.shaders.iter())
            .chain(current.datapacks.iter())
            .find(|entry| {
                entry.filename == swap.old_filename
                    && normalized_content_type(&entry.content_type)
                        == normalized_content_type(&swap.content_type)
            });
        let name = entry
            .map(effective_installed_filename)
            .unwrap_or_else(|| swap.old_filename.clone());
        let live = instance_dir
            .join(content_subdir(&swap.content_type))
            .join(&name);
        if !live.exists() {
            continue;
        }
        let expect = entry
            .and_then(|entry| {
                crate::content_bridge::recorded_sha256(entry)
                    .map(|hash| Expect::Agora(hash.to_string()))
            })
            .unwrap_or(Expect::Unknown);
        let path = crate::content_bridge::content_path(&swap.content_type, &name)
            .map_err(|error| error.to_string())?;
        removals.push((path, expect, swap.old_filename.clone()));
    }

    for swap in &plan.swaps {
        let staged = artifacts_dir.join(staging_artifact_name(swap));
        if !staged.is_file() {
            return Err(format!(
                "required staged artifact vanished: {}",
                swap.new_filename
            ));
        }
        let path = crate::content_bridge::content_path(&swap.content_type, &swap.new_filename)
            .map_err(|error| error.to_string())?;
        let live = instance_dir.join(path.as_str());
        let replaces = removals
            .iter()
            .position(|(removed, _, _)| removed.as_str().eq_ignore_ascii_case(path.as_str()));
        let expect = match replaces {
            Some(index) => removals.remove(index).1,
            None if live.exists() => {
                return Err(format!("target file already exists: {}", live.display()))
            }
            None => Expect::Absent,
        };
        if let Some(parent) = live.parent() {
            crate::content_bridge::plain_folder_below(instance_dir, parent)
                .map_err(|e| format!("failed to create content directory: {e}"))?;
            if !stored.is_empty() {
                crate::content_bridge::ensure_folder_can_delete_children(instance_dir, parent)
                    .map_err(|error| {
                        format!("could not make {} safe to clean: {error}", parent.display())
                    })?;
            }
        }
        check_failpoint("artifact-move")?;
        match stored.get(&staging_artifact_name(swap)) {
            Some(stored) => {
                crate::content_bridge::stage_object(ctx, stage, &path, &stored.sha256, expect)
            }
            None if reviewed_manifest.is_some() => stage.write_from(&path, &staged, expect),
            None => stage.write_moving(&path, &staged, expect),
        }
        .map_err(|error| format!("failed to promote {}: {error}", swap.new_filename))?;
    }
    for (path, expect, filename) in removals {
        stage
            .remove(&path, expect)
            .map_err(|e| format!("failed to stage removal of {filename}: {e}"))?;
    }

    // The new manifest, through staged apply's manifest rule (the canonical writer's bytes and its
    // schema upgrade backup).
    check_failpoint("manifest-commit")?;
    let next;
    let manifest = if let Some(manifest) = reviewed_manifest {
        manifest
    } else {
        let prepared = staging_dir.join("instance_manifest.next.json");
        if !prepared.is_file() {
            return Err("prepared manifest vanished before commit".into());
        }
        next = agora_core::helpers::read_manifest(&prepared).map_err(|e| e.to_string())?;
        &next
    };
    stage
        .write_manifest(manifest)
        .map_err(|e| format!("failed to commit instance manifest: {e}"))
}

/// Guarded compare-and-set on the instance row, mirroring
/// `db::update_instance_loader_version`: the `WHERE` clause pins the expected
/// tuple so a concurrent change matches zero rows instead of being clobbered.
fn commit_migration_db(
    ctx: &Ctx,
    instance_id: &str,
    expected_loader: &str,
    expected_mc: &str,
    expected_loader_version: &str,
    new_mc: &str,
    new_loader_version: &str,
) -> Result<u64, String> {
    let conn = ctx.db().map_err(|e| format!("local state failed: {e}"))?;
    update_migration_row(
        &conn,
        instance_id,
        expected_loader,
        expected_mc,
        expected_loader_version,
        new_mc,
        new_loader_version,
    )
}

/// The compare-and-set itself, on a connection (or a transaction) the caller holds.
fn update_migration_row(
    conn: &rusqlite::Connection,
    instance_id: &str,
    expected_loader: &str,
    expected_mc: &str,
    expected_loader_version: &str,
    new_mc: &str,
    new_loader_version: &str,
) -> Result<u64, String> {
    check_failpoint("db-commit")
        .map_err(|error| format!("failed to persist the migration instance row: {error}"))?;
    let affected = db::update_instance_versions(
        conn,
        instance_id,
        expected_loader,
        expected_mc,
        expected_loader_version,
        new_mc,
        new_loader_version,
    )
    .map_err(|e| format!("failed to persist the migration instance row: {e}"))?;
    if affected != 1 {
        return Err(format!(
            "the instance row changed concurrently (matched {affected} rows)"
        ));
    }
    Ok(affected as u64)
}

fn hash_serializable<T: Serialize>(value: &T) -> String {
    use sha2::Digest;
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn plan_fingerprint(plan: &MigrationPlan) -> String {
    use sha2::Digest;
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Fingerprint<'a> {
        schema_version: u32,
        instance_id: &'a str,
        target: &'a MigrationTarget,
        source_version: &'a str,
        target_version: &'a str,
        loader: &'a str,
        source_loader_version: &'a str,
        target_loader_version: &'a Option<String>,
        target_loader_digest: &'a Option<String>,
        swaps: &'a [PlannedSwap],
        blockers: &'a [RejectionReason],
        instance_state_hash: &'a str,
        manifest_content_hash: &'a Option<String>,
    }
    let material = Fingerprint {
        schema_version: 2,
        instance_id: &plan.instance_id,
        target: &plan.target,
        source_version: &plan.source_version,
        target_version: &plan.target_version,
        loader: &plan.loader,
        source_loader_version: &plan.source_loader_version,
        target_loader_version: &plan.target_loader_version,
        target_loader_digest: &plan.target_loader_digest,
        swaps: &plan.swaps,
        blockers: &plan.blockers,
        instance_state_hash: &plan.instance_state_hash,
        manifest_content_hash: &plan.manifest_content_hash,
    };
    let bytes = serde_json::to_vec(&material).unwrap_or_default();
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

// Test-only failpoints, mirroring the install pipeline's mechanism so
// mid-transaction failures (commit rename, DB write) are reproducible.
#[cfg(test)]
thread_local! {
    static MIGRATION_TEST_FAILPOINT: std::cell::RefCell<Option<&'static str>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static MIGRATION_TEST_CRASH: std::cell::Cell<Option<agora_core::staged_apply::Boundary>> =
        const { std::cell::Cell::new(None) };
}

/// Stop the next migration's staged apply at `boundary`, as a crash would (test seam).
#[cfg(test)]
pub(crate) fn set_migration_crash(boundary: Option<agora_core::staged_apply::Boundary>) {
    MIGRATION_TEST_CRASH.with(|slot| slot.set(boundary));
}

#[cfg(test)]
pub(crate) fn set_migration_failpoint(name: Option<&'static str>) {
    MIGRATION_TEST_FAILPOINT.with(|slot| *slot.borrow_mut() = name);
}

fn check_failpoint(name: &'static str) -> Result<(), String> {
    #[cfg(test)]
    {
        let should_fail = MIGRATION_TEST_FAILPOINT.with(|slot| *slot.borrow() == Some(name));
        if should_fail {
            return Err(format!("injected migration failpoint: {name}"));
        }
    }
    #[cfg(not(test))]
    let _ = name;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests (offline — checker, provisioner, and fetcher are all injected, the
// same way migration_report injects ModrinthChecker)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration_report::{NoopSuccessorLookup, SupportInfo};
    use agora_core::{
        db as core_db, helpers as core_helpers,
        models::{InstanceRow, CURRENT_MANIFEST_VERSION},
        staged_apply::{self as staged, Boundary},
        startup_recovery,
    };
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::sync::Mutex;

    const SOURCE_MC: &str = "1.21.1";
    const TARGET_MC: &str = "1.21.4";
    const SOURCE_LOADER_VERSION: &str = "0.18.6";

    fn context() -> (Ctx, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "agora-version-migration-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let ctx = crate::testing_context(root.clone());
        core_db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        (ctx, root)
    }

    /// A minimal but *parseable* Fabric mod jar so health scans and JAR
    /// metadata extraction behave like they would on real artifacts.
    fn fabric_jar(id: &str, version: &str, depends_json: Option<&str>) -> Vec<u8> {
        let mut buffer = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buffer);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("fabric.mod.json", options).unwrap();
            let depends = depends_json.unwrap_or("{}");
            write!(
                zip,
                "{{\"schemaVersion\":1,\"id\":\"{id}\",\"version\":\"{version}\",\"depends\":{depends}}}"
            )
            .unwrap();
            zip.finish().unwrap();
        }
        buffer.into_inner()
    }

    fn sha512_hex(bytes: &[u8]) -> String {
        use sha2::Digest;
        let mut hasher = sha2::Sha512::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

    fn target_build(filename: &str, version_number: &str, bytes: &[u8]) -> TargetBuildInfo {
        TargetBuildInfo {
            version_id: format!("vid-{filename}"),
            version_number: version_number.to_string(),
            filename: filename.to_string(),
            download_url: format!("https://cdn.modrinth.test/data/{filename}"),
            sha1: None,
            sha512: Some(sha512_hex(bytes)),
            size: Some(bytes.len() as u64),
            is_prerelease: false,
        }
    }

    /// project id -> checker answer.
    struct MockChecker {
        answers: BTreeMap<String, Result<SupportInfo, String>>,
        calls: Mutex<Vec<String>>,
    }

    impl MockChecker {
        fn new() -> Self {
            Self {
                answers: BTreeMap::new(),
                calls: Mutex::new(Vec::new()),
            }
        }
        fn ready_with_build(mut self, project: &str, build: TargetBuildInfo) -> Self {
            self.answers.insert(
                project.to_string(),
                Ok(SupportInfo {
                    has_target_build: true,
                    last_updated: None,
                    target_build: Some(build),
                }),
            );
            self
        }
        fn ready_without_build(mut self, project: &str) -> Self {
            self.answers.insert(
                project.to_string(),
                Ok(SupportInfo {
                    has_target_build: true,
                    last_updated: None,
                    target_build: None,
                }),
            );
            self
        }
        fn not_yet(mut self, project: &str) -> Self {
            self.answers.insert(
                project.to_string(),
                Ok(SupportInfo {
                    has_target_build: false,
                    last_updated: None,
                    target_build: None,
                }),
            );
            self
        }
        fn failure(mut self, project: &str) -> Self {
            self.answers
                .insert(project.to_string(), Err("ERR_NETWORK".to_string()));
            self
        }
    }

    #[async_trait]
    impl ModrinthChecker for MockChecker {
        async fn check_target_support(
            &self,
            project_id: &str,
            _target_version: &str,
            _loader: &str,
            _content_type: &str,
        ) -> Result<SupportInfo, LauncherError> {
            self.calls.lock().unwrap().push(project_id.to_string());
            match self.answers.get(project_id) {
                Some(Ok(info)) => Ok(info.clone()),
                Some(Err(code)) => Err(LauncherError::Generic {
                    code: code.clone(),
                    message: "injected checker failure".into(),
                }),
                None => Err(LauncherError::Generic {
                    code: "ERR_NOT_MOCKED".into(),
                    message: format!("no mock for {project_id}"),
                }),
            }
        }
    }

    struct MockProvisioner {
        fail: bool,
        calls: Mutex<Vec<(String, String, String)>>,
    }

    impl MockProvisioner {
        fn ok() -> Self {
            Self {
                fail: false,
                calls: Mutex::new(Vec::new()),
            }
        }
        fn failing() -> Self {
            Self {
                fail: true,
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl LoaderProvisioner for MockProvisioner {
        async fn ensure_loader(
            &self,
            loader: &str,
            minecraft_version: &str,
            loader_version: &str,
        ) -> Result<(), LauncherError> {
            self.calls.lock().unwrap().push((
                loader.to_string(),
                minecraft_version.to_string(),
                loader_version.to_string(),
            ));
            if self.fail {
                return Err(LauncherError::Generic {
                    code: "ERR_LOADER_PROVISION".into(),
                    message: "injected loader provision failure".into(),
                });
            }
            Ok(())
        }
    }

    struct MockFetcher {
        responses: BTreeMap<String, Result<Vec<u8>, String>>,
        calls: Mutex<Vec<String>>,
    }

    impl MockFetcher {
        fn new() -> Self {
            Self {
                responses: BTreeMap::new(),
                calls: Mutex::new(Vec::new()),
            }
        }
        fn with(mut self, build: &TargetBuildInfo, bytes: Vec<u8>) -> Self {
            self.responses.insert(build.download_url.clone(), Ok(bytes));
            self
        }
        fn failing(mut self, url: &str) -> Self {
            self.responses
                .insert(url.to_string(), Err("injected fetch failure".to_string()));
            self
        }
    }

    #[async_trait]
    impl ArtifactFetcher for MockFetcher {
        async fn fetch(&self, url: &str) -> Result<Vec<u8>, LauncherError> {
            self.calls.lock().unwrap().push(url.to_string());
            match self.responses.get(url) {
                Some(Ok(bytes)) => Ok(bytes.clone()),
                Some(Err(message)) => Err(LauncherError::Generic {
                    code: "ERR_FETCH".into(),
                    message: message.clone(),
                }),
                None => Err(LauncherError::Generic {
                    code: "ERR_FETCH_UNMOCKED".into(),
                    message: format!("no fetch mock for {url}"),
                }),
            }
        }
    }

    struct Seed {
        filename: &'static str,
        modrinth_id: Option<&'static str>,
        content_type: &'static str,
        bytes: Vec<u8>,
    }

    fn seed_instance(
        ctx: &Ctx,
        instance_id: &str,
        seeds: &[Seed],
        row_overrides: impl FnOnce(&mut InstanceRow, &mut InstanceManifest),
    ) {
        let dir = ctx.paths.instance_dir(instance_id).unwrap();
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        let mut manifest = InstanceManifest {
            manifest_version: CURRENT_MANIFEST_VERSION,
            game_data: Default::default(),
            pack_origin: None,
            instance_id: instance_id.into(),
            name: "Mig".into(),
            created_from_pack: None,
            minecraft_version: SOURCE_MC.into(),
            loader: "fabric".into(),
            loader_version: SOURCE_LOADER_VERSION.into(),
            is_locked: false,
            mods: Vec::new(),
            resourcepacks: Vec::new(),
            shaders: Vec::new(),
            datapacks: Vec::new(),
            worlds: Vec::new(),
            user_preferences: serde_json::json!({}),
        };
        for seed in seeds {
            let subdir = content_subdir(seed.content_type);
            std::fs::create_dir_all(dir.join(subdir)).unwrap();
            if !seed.bytes.is_empty() {
                std::fs::write(dir.join(subdir).join(seed.filename), &seed.bytes).unwrap();
            }
            let entry = InstalledMod {
                provider: None,
                update_pinned: false,
                pack_managed: false,
                installed_as_dependency: false,
                filename: seed.filename.to_string(),
                registry_id: None,
                modrinth_id: seed.modrinth_id.map(str::to_string),
                source: "modrinth_raw".into(),
                source_url: None,
                version: Some("1.0".into()),
                sha256: crate::hash::sha256_hex(&seed.bytes),
                hash_verified: true,
                installed_at: chrono::Utc::now().to_rfc3339(),
                java_packages: Vec::new(),
                mod_jar_id: None,
                depends_on: Vec::new(),
                optional_deps: Vec::new(),
                incompatible_deps: Vec::new(),
                provided_mod_ids: Vec::new(),
                enabled: true,
                content_type: seed.content_type.into(),

                content_item_id: None,
                object_sha256: None,
            };
            match normalized_content_type(seed.content_type) {
                "resourcepack" => manifest.resourcepacks.push(entry),
                "shader" => manifest.shaders.push(entry),
                "datapack" => manifest.datapacks.push(entry),
                "world" => manifest.worlds.push(entry),
                _ => manifest.mods.push(entry),
            }
        }
        let mut row = InstanceRow {
            instance_id: instance_id.into(),
            name: "Mig".into(),
            minecraft_version: SOURCE_MC.into(),
            loader: manifest.loader.clone(),
            loader_version: manifest.loader_version.clone(),
            is_modpack: false,
            is_locked: false,
            last_launched_at: None,
            jvm_memory_mb: 4096,
            jvm_memory_mode: "auto".into(),
            jvm_gc: "auto".into(),
            jvm_custom_args: String::new(),
            jvm_always_pre_touch: false,
            created_at: chrono::Utc::now().to_rfc3339(),
            java_path: None,
            java_incompatible_override: false,
            icon_path: None,
            launch_mode_override: "auto".into(),
            import_source: None,
            total_play_ms: 0,
        };
        row_overrides(&mut row, &mut manifest);
        std::fs::write(
            ctx.paths.instance_manifest(instance_id).unwrap(),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let conn = core_db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        core_db::upsert_instance(&conn, crate::GAME_ID, &row).unwrap();
    }

    fn read_row(ctx: &Ctx, id: &str) -> InstanceRow {
        let conn = core_db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        core_db::get_instance(&conn, id).unwrap().unwrap()
    }

    fn read_manifest_of(ctx: &Ctx, id: &str) -> InstanceManifest {
        core_helpers::read_manifest(&ctx.paths.instance_manifest(id).unwrap()).unwrap()
    }

    fn expected_latest_loader(loader: &str, mc: &str) -> String {
        crate::loader_manifests::list_versions(loader, mc)
            .into_iter()
            .map(|entry| entry.loader_version)
            .max_by(|a, b| agora_core::version_match::compare_versions(a, b))
            .expect("test catalog must carry fabric builds for the test target")
    }

    fn services<'a>(
        checker: &'a MockChecker,
        provisioner: &'a MockProvisioner,
        fetcher: &'a MockFetcher,
    ) -> MigrationServices<'a> {
        MigrationServices {
            checker,
            successors: &NoopSuccessorLookup,
            provisioner,
            fetcher,
            skip_health_scan: false,
        }
    }

    fn assert_untouched(ctx: &Ctx, id: &str) {
        let manifest = read_manifest_of(ctx, id);
        assert_eq!(manifest.minecraft_version, SOURCE_MC);
        assert_eq!(manifest.loader_version, SOURCE_LOADER_VERSION);
        let row = read_row(ctx, id);
        assert_eq!(row.minecraft_version, SOURCE_MC);
        assert_eq!(row.loader_version, SOURCE_LOADER_VERSION);
    }

    #[tokio::test]
    async fn an_instance_with_no_content_still_migrates() {
        // Degenerate but entirely legitimate: a fresh instance with no mods
        // yet. There is nothing to resolve, so the migration is purely the
        // version and loader change — it must not be mistaken for "nothing to
        // do" and silently no-op, nor blocked for lack of content.
        let (ctx, _root) = context();
        seed_instance(&ctx, "bare", &[], |_, _| {});

        let plan = plan_migration(
            &ctx,
            "bare",
            TARGET_MC,
            &MockChecker::new(),
            &NoopSuccessorLookup,
        )
        .await
        .expect("a contentless instance is migratable, not blocked");
        assert!(plan.swaps.is_empty());
        assert_eq!(plan.target_version, TARGET_MC);
    }

    #[tokio::test]
    async fn an_unlocked_modpack_instance_migrates_with_a_warning() {
        // The plan allows an unlocked pack instance (the lock is the only consent gate) and
        // warns. Apply used to refuse `row.is_modpack` as "became pack-managed after planning",
        // so every such migration failed at its last step (MASTER_SPEC 34.2).
        let (ctx, _root) = context();
        seed_instance(&ctx, "packed", &[], |row, _| row.is_modpack = true);
        let checker = MockChecker::new();
        let plan = plan_migration(&ctx, "packed", TARGET_MC, &checker, &NoopSuccessorLookup)
            .await
            .expect("an unlocked pack instance is migratable");
        assert!(
            plan.warnings.iter().any(|w| w.contains("modpack")),
            "the plan warns: {:?}",
            plan.warnings
        );
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let outcome = migrate_instance(
            &ctx,
            "packed",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        assert!(
            matches!(outcome, MigrationOutcome::Migrated { .. }),
            "got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_pack_instance_locked_after_planning_is_refused() {
        // The lock stays the gate: locking between plan and apply still stops the migration.
        let (ctx, _root) = context();
        seed_instance(&ctx, "relocked", &[], |row, _| row.is_modpack = true);
        let checker = MockChecker::new();
        plan_migration(&ctx, "relocked", TARGET_MC, &checker, &NoopSuccessorLookup)
            .await
            .expect("plannable while unlocked");
        let conn = ctx.db().unwrap();
        conn.execute(
            "UPDATE minecraft_instances SET is_locked = 1 WHERE instance_id = ?1",
            ["relocked"],
        )
        .unwrap();
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let outcome = migrate_instance(
            &ctx,
            "relocked",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        assert!(
            !matches!(outcome, MigrationOutcome::Migrated { .. }),
            "a lock taken after planning must stop it: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn happy_path_changes_manifest_row_content_and_loader() {
        let (ctx, root) = context();
        let old_a = fabric_jar("moda", "1.0", None);
        let old_b = fabric_jar("modb", "1.0", None);
        let old_rp: Vec<u8> = b"old resource pack zip".to_vec();
        seed_instance(
            &ctx,
            "happy",
            &[
                Seed {
                    filename: "moda-1.0.jar",
                    modrinth_id: Some("proj-a"),
                    content_type: "mod",
                    bytes: old_a.clone(),
                },
                Seed {
                    filename: "modb-1.0.jar",
                    modrinth_id: Some("proj-b"),
                    content_type: "mod",
                    bytes: old_b.clone(),
                },
                Seed {
                    filename: "rp-1.0.zip",
                    modrinth_id: Some("proj-rp"),
                    content_type: "resourcepack",
                    bytes: old_rp.clone(),
                },
                Seed {
                    filename: "MyWorld",
                    modrinth_id: None,
                    content_type: "world",
                    bytes: Vec::new(),
                },
            ],
            |_, _| {},
        );
        let new_a = fabric_jar("moda", "2.0", None);
        let new_b = fabric_jar("modb", "2.0", None);
        let new_rp: Vec<u8> = b"new resource pack zip".to_vec();
        let build_a = target_build("moda-2.0.jar", "2.0", &new_a);
        let build_b = target_build("modb-2.0.jar", "2.0", &new_b);
        let build_rp = target_build("rp-2.0.zip", "2.0", &new_rp);
        let checker = MockChecker::new()
            .ready_with_build("proj-a", build_a.clone())
            .ready_with_build("proj-b", build_b.clone())
            .ready_with_build("proj-rp", build_rp.clone());
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new()
            .with(&build_a, new_a.clone())
            .with(&build_b, new_b.clone())
            .with(&build_rp, new_rp.clone());
        let outcome = migrate_instance(
            &ctx,
            "happy",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let expected_loader = expected_latest_loader("fabric", TARGET_MC);
        let MigrationOutcome::Migrated {
            snapshot_id,
            warnings,
            health,
            loader_version,
            replaced,
            ..
        } = outcome
        else {
            panic!("expected Migrated, got {outcome:?}");
        };
        assert_eq!(loader_version.as_deref(), Some(expected_loader.as_str()));
        assert_eq!(replaced.len(), 3);
        assert!(health.as_ref().unwrap().blockers.is_empty());
        assert!(!snapshot_id.is_empty());
        assert!(warnings.iter().any(|w| w.contains("world")));

        let manifest = read_manifest_of(&ctx, "happy");
        assert_eq!(manifest.minecraft_version, TARGET_MC);
        assert_eq!(manifest.loader_version, expected_loader);
        let row = read_row(&ctx, "happy");
        assert_eq!(row.minecraft_version, TARGET_MC);
        assert_eq!(row.loader_version, expected_loader);
        assert_eq!(row.loader, "fabric");

        let dir = ctx.paths.instance_dir("happy").unwrap();
        assert_eq!(
            std::fs::read(dir.join("mods").join("moda-2.0.jar")).unwrap(),
            new_a
        );
        assert_eq!(
            std::fs::read(dir.join("mods").join("modb-2.0.jar")).unwrap(),
            new_b
        );
        assert_eq!(
            std::fs::read(dir.join("resourcepacks").join("rp-2.0.zip")).unwrap(),
            new_rp
        );
        assert!(!dir.join("mods").join("moda-1.0.jar").exists());
        assert!(!dir.join("mods").join("modb-1.0.jar").exists());
        assert_eq!(manifest.mods.len(), 2);
        for entry in &manifest.mods {
            assert_eq!(entry.version.as_deref(), Some("2.0"));
            assert!(entry.source_url.is_some());
        }
        // Worlds are left behind untouched.
        assert_eq!(manifest.worlds.len(), 1);
        // Provisioner was asked for the *target* tuple.
        assert_eq!(
            provisioner.calls.lock().unwrap().as_slice(),
            &[(
                "fabric".to_string(),
                TARGET_MC.to_string(),
                expected_loader.clone()
            )]
        );
        // Migration staging was cleaned up after success.
        let staging_root = dir.join(".agora").join("staging");
        if staging_root.exists() {
            assert_eq!(std::fs::read_dir(&staging_root).unwrap().count(), 0);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn ready_mod_without_named_build_stops_the_migration() {
        let (ctx, root) = context();
        seed_instance(
            &ctx,
            "unresolvable",
            &[
                Seed {
                    filename: "moda-1.0.jar",
                    modrinth_id: Some("proj-a"),
                    content_type: "mod",
                    bytes: fabric_jar("moda", "1.0", None),
                },
                Seed {
                    filename: "modb-1.0.jar",
                    modrinth_id: Some("proj-b"),
                    content_type: "mod",
                    bytes: fabric_jar("modb", "1.0", None),
                },
            ],
            |_, _| {},
        );
        let build_b = target_build("modb-2.0.jar", "2.0", &fabric_jar("modb", "2.0", None));
        let checker = MockChecker::new()
            .ready_without_build("proj-a")
            .ready_with_build("proj-b", build_b);
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let outcome = migrate_instance(
            &ctx,
            "unresolvable",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Blocked { reasons, report } = outcome else {
            panic!("expected Blocked, got {outcome:?}");
        };
        assert!(reasons
            .iter()
            .any(|r| r.code == "ERR_MIGRATION_UNRESOLVABLE"
                && r.filename.as_deref() == Some("moda-1.0.jar")));
        assert!(report.is_some());
        assert!(provisioner.calls.lock().unwrap().is_empty());
        assert!(fetcher.calls.lock().unwrap().is_empty());
        assert_untouched(&ctx, "unresolvable");
        assert!(agora_core::snapshot::list_snapshots(
            &ctx.paths.instance_dir("unresolvable").unwrap()
        )
        .unwrap()
        .is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn not_ready_and_unknown_entries_stop_the_migration() {
        let (ctx, root) = context();
        seed_instance(
            &ctx,
            "notready",
            &[
                Seed {
                    filename: "moda-1.0.jar",
                    modrinth_id: Some("proj-a"),
                    content_type: "mod",
                    bytes: fabric_jar("moda", "1.0", None),
                },
                Seed {
                    filename: "modb-1.0.jar",
                    modrinth_id: Some("proj-b"),
                    content_type: "mod",
                    bytes: fabric_jar("modb", "1.0", None),
                },
            ],
            |_, _| {},
        );
        let build_a = target_build("moda-2.0.jar", "2.0", &fabric_jar("moda", "2.0", None));
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let checker = MockChecker::new()
            .ready_with_build("proj-a", build_a)
            .not_yet("proj-b");
        let outcome = migrate_instance(
            &ctx,
            "notready",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Blocked { reasons, .. } = outcome else {
            panic!("expected Blocked, got {outcome:?}");
        };
        assert!(reasons.iter().any(|r| r.code == "ERR_MIGRATION_NOT_READY"
            && r.filename.as_deref() == Some("modb-1.0.jar")));
        assert_untouched(&ctx, "notready");

        // A lookup failure must block too — never treated as "nothing to do".
        let checker = MockChecker::new().failure("proj-a").failure("proj-b");
        let outcome = migrate_instance(
            &ctx,
            "notready",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        assert!(matches!(outcome, MigrationOutcome::Blocked { .. }));
        assert_untouched(&ctx, "notready");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn loader_provision_failure_leaves_the_instance_untouched() {
        let (ctx, root) = context();
        seed_instance(
            &ctx,
            "provfail",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: fabric_jar("moda", "1.0", None),
            }],
            |_, _| {},
        );
        let build_a = target_build("moda-2.0.jar", "2.0", &fabric_jar("moda", "2.0", None));
        let checker = MockChecker::new().ready_with_build("proj-a", build_a.clone());
        let provisioner = MockProvisioner::failing();
        let fetcher = MockFetcher::new().with(&build_a, fabric_jar("moda", "2.0", None));
        let outcome = migrate_instance(
            &ctx,
            "provfail",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Failed {
            phase,
            rolled_back,
            instance_changed,
            ..
        } = outcome
        else {
            panic!("expected Failed, got {outcome:?}");
        };
        assert_eq!(phase, "loader-provision");
        assert!(!rolled_back);
        assert!(
            !instance_changed,
            "a loader-provision failure happens before anything in the instance changes"
        );
        assert!(fetcher.calls.lock().unwrap().is_empty());
        assert_untouched(&ctx, "provfail");
        assert_eq!(
            read_manifest_of(&ctx, "provfail").mods[0].filename,
            "moda-1.0.jar"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn staging_failure_partway_changes_nothing() {
        let (ctx, root) = context();
        seed_instance(
            &ctx,
            "stagefail",
            &[
                Seed {
                    filename: "moda-1.0.jar",
                    modrinth_id: Some("proj-a"),
                    content_type: "mod",
                    bytes: fabric_jar("moda", "1.0", None),
                },
                Seed {
                    filename: "modb-1.0.jar",
                    modrinth_id: Some("proj-b"),
                    content_type: "mod",
                    bytes: fabric_jar("modb", "1.0", None),
                },
            ],
            |_, _| {},
        );
        let build_a = target_build("moda-2.0.jar", "2.0", &fabric_jar("moda", "2.0", None));
        let build_b = target_build("modb-2.0.jar", "2.0", &fabric_jar("modb", "2.0", None));
        let checker = MockChecker::new()
            .ready_with_build("proj-a", build_a.clone())
            .ready_with_build("proj-b", build_b.clone());
        let provisioner = MockProvisioner::ok();
        // The first artifact stages fine; the second cannot be fetched.
        let fetcher = MockFetcher::new()
            .with(&build_a, fabric_jar("moda", "2.0", None))
            .failing(&build_b.download_url);
        let outcome = migrate_instance(
            &ctx,
            "stagefail",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Failed { phase, .. } = outcome else {
            panic!("expected Failed, got {outcome:?}");
        };
        assert_eq!(phase, "staging");
        assert_untouched(&ctx, "stagefail");
        let dir = ctx.paths.instance_dir("stagefail").unwrap();
        assert!(dir.join("mods").join("moda-1.0.jar").exists());
        assert!(dir.join("mods").join("modb-1.0.jar").exists());
        assert!(!dir.join("mods").join("moda-2.0.jar").exists());
        assert!(agora_core::snapshot::list_snapshots(&dir)
            .unwrap()
            .is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn manifest_commit_failure_rolls_back_every_file_move() {
        let (ctx, root) = context();
        let old_a = fabric_jar("moda", "1.0", None);
        seed_instance(
            &ctx,
            "commitfail",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: old_a.clone(),
            }],
            |_, _| {},
        );
        let new_a = fabric_jar("moda", "2.0", None);
        let build_a = target_build("moda-2.0.jar", "2.0", &new_a);
        let checker = MockChecker::new().ready_with_build("proj-a", build_a.clone());
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new().with(&build_a, new_a.clone());
        set_migration_failpoint(Some("manifest-commit"));
        let outcome = migrate_instance(
            &ctx,
            "commitfail",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        set_migration_failpoint(None);
        let MigrationOutcome::RolledBack { phase, .. } = outcome else {
            panic!("expected RolledBack, got {outcome:?}");
        };
        assert_eq!(phase, "apply");
        // The user's instance still launches: old files back, old tuple in
        // both manifest and DB row, no stray commit temporaries.
        assert_untouched(&ctx, "commitfail");
        let dir = ctx.paths.instance_dir("commitfail").unwrap();
        assert_eq!(
            std::fs::read(dir.join("mods").join("moda-1.0.jar")).unwrap(),
            old_a
        );
        assert!(!dir.join("mods").join("moda-2.0.jar").exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("instance_manifest.json.tmp")
            })
            .collect();
        assert!(leftovers.is_empty(), "no tmp manifests: {leftovers:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn db_commit_failure_rolls_back_the_committed_transaction() {
        let (ctx, root) = context();
        let old_a = fabric_jar("moda", "1.0", None);
        seed_instance(
            &ctx,
            "dbfail",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: old_a.clone(),
            }],
            |_, _| {},
        );
        let build_a = target_build("moda-2.0.jar", "2.0", &fabric_jar("moda", "2.0", None));
        let checker = MockChecker::new().ready_with_build("proj-a", build_a.clone());
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new().with(&build_a, fabric_jar("moda", "2.0", None));
        // The manifest commit has *already happened* when the DB write fails —
        // this is the hardest rollback case: files AND manifest are moved.
        set_migration_failpoint(Some("db-commit"));
        let outcome = migrate_instance(
            &ctx,
            "dbfail",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        set_migration_failpoint(None);
        let MigrationOutcome::RolledBack { phase, .. } = outcome else {
            panic!("expected RolledBack, got {outcome:?}");
        };
        assert_eq!(phase, "db-commit");
        assert_untouched(&ctx, "dbfail");
        let dir = ctx.paths.instance_dir("dbfail").unwrap();
        assert_eq!(
            std::fs::read(dir.join("mods").join("moda-1.0.jar")).unwrap(),
            old_a
        );
        assert!(!dir.join("mods").join("moda-2.0.jar").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A real migration cut off by a crash, settled by the startup pass: before the commit point
    /// (the instance row and its receipt, in one transaction) the old files and the old row stay
    /// together; after it, the new files and the new row do.
    #[tokio::test]
    async fn a_migration_cut_off_by_a_crash_is_settled_by_the_startup_pass() {
        for (boundary, committed) in [
            (Boundary::AfterMove(1), false),
            (Boundary::AfterMove(2), false),
            (Boundary::AfterReceipt, true),
        ] {
            let (ctx, root) = context();
            let old_a = fabric_jar("moda", "1.0", None);
            seed_instance(
                &ctx,
                "crashed",
                &[Seed {
                    filename: "moda-1.0.jar",
                    modrinth_id: Some("proj-a"),
                    content_type: "mod",
                    bytes: old_a.clone(),
                }],
                |_, _| {},
            );
            let new_a = fabric_jar("moda", "2.0", None);
            let build_a = target_build("moda-2.0.jar", "2.0", &new_a);
            let checker = MockChecker::new().ready_with_build("proj-a", build_a.clone());
            let provisioner = MockProvisioner::ok();
            let fetcher = MockFetcher::new().with(&build_a, new_a.clone());

            set_migration_crash(Some(boundary));
            let outcome = migrate_instance(
                &ctx,
                "crashed",
                TARGET_MC,
                &services(&checker, &provisioner, &fetcher),
                false,
            )
            .await;
            set_migration_crash(None);
            assert!(
                !matches!(outcome, MigrationOutcome::Migrated { .. }),
                "{boundary:?}: the crash stops the migration: {outcome:?}"
            );

            let report = startup_recovery::run_at_startup(&ctx);

            let dir = ctx.paths.instance_dir("crashed").unwrap();
            if committed {
                assert_eq!(
                    read_manifest_of(&ctx, "crashed").minecraft_version,
                    TARGET_MC,
                    "{boundary:?}: {report:?}"
                );
                assert_eq!(
                    read_row(&ctx, "crashed").minecraft_version,
                    TARGET_MC,
                    "{boundary:?}"
                );
                assert_eq!(
                    std::fs::read(dir.join("mods").join("moda-2.0.jar")).unwrap(),
                    new_a,
                    "{boundary:?}"
                );
                assert!(
                    !dir.join("mods").join("moda-1.0.jar").exists(),
                    "{boundary:?}"
                );
            } else {
                assert_untouched(&ctx, "crashed");
                assert_eq!(
                    std::fs::read(dir.join("mods").join("moda-1.0.jar")).unwrap(),
                    old_a,
                    "{boundary:?}: {report:?}"
                );
                assert!(
                    !dir.join("mods").join("moda-2.0.jar").exists(),
                    "{boundary:?}"
                );
            }
            let stage = staged::stage_root(&dir);
            assert!(
                !stage.exists() || std::fs::read_dir(&stage).unwrap().next().is_none(),
                "{boundary:?}: nothing is left in the stage"
            );
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test]
    async fn post_commit_health_blockers_trigger_full_rollback() {
        let (ctx, root) = context();
        let old_a = fabric_jar("moda", "1.0", None);
        seed_instance(
            &ctx,
            "healthfail",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: old_a.clone(),
            }],
            |_, _| {},
        );
        // The replacement mod requires a library that nothing provides: health
        // must report a blocker and the migration must undo itself entirely.
        let new_a = fabric_jar("moda", "2.0", Some("{\"nowhere-lib\":\">=1.0.0\"}"));
        let build_a = target_build("moda-2.0.jar", "2.0", &new_a);
        let checker = MockChecker::new().ready_with_build("proj-a", build_a.clone());
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new().with(&build_a, new_a.clone());
        let outcome = migrate_instance(
            &ctx,
            "healthfail",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::RolledBack {
            phase,
            health_report,
            ..
        } = outcome
        else {
            panic!("expected RolledBack, got {outcome:?}");
        };
        assert_eq!(phase, "health");
        assert!(!health_report.unwrap().blockers.is_empty());
        // Fully restored: old files with old bytes, old tuple, and — crucially
        // — the DB row and manifest still *agree*, so the instance launches.
        let dir = ctx.paths.instance_dir("healthfail").unwrap();
        assert_eq!(
            std::fs::read(dir.join("mods").join("moda-1.0.jar")).unwrap(),
            old_a
        );
        assert_untouched(&ctx, "healthfail");
        assert!(
            !agora_core::snapshot::list_snapshots(&dir)
                .unwrap()
                .is_empty(),
            "the recovery snapshot survives the rollback"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn vanilla_instance_skips_the_loader_step() {
        let (ctx, root) = context();
        seed_instance(&ctx, "vanilla", &[], |row, manifest| {
            row.loader = "vanilla".into();
            row.loader_version = String::new();
            manifest.loader = "vanilla".into();
            manifest.loader_version = String::new();
        });
        let checker = MockChecker::new();
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let outcome = migrate_instance(
            &ctx,
            "vanilla",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        assert!(
            matches!(outcome, MigrationOutcome::Migrated { .. }),
            "expected Migrated, got {outcome:?}"
        );
        assert!(provisioner.calls.lock().unwrap().is_empty());
        let manifest = read_manifest_of(&ctx, "vanilla");
        assert_eq!(manifest.minecraft_version, TARGET_MC);
        let row = read_row(&ctx, "vanilla");
        assert_eq!(row.minecraft_version, TARGET_MC);
        assert_eq!(row.loader_version, manifest.loader_version);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn missing_signed_loader_target_blocks_before_any_mutation() {
        let (ctx, root) = context();
        seed_instance(
            &ctx,
            "noloader",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: fabric_jar("moda", "1.0", None),
            }],
            |_, _| {},
        );
        let build_a = target_build("moda-2.0.jar", "2.0", &fabric_jar("moda", "2.0", None));
        let checker = MockChecker::new().ready_with_build("proj-a", build_a);
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let outcome = migrate_instance(
            &ctx,
            "noloader",
            "9.9.99-phantom",
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Blocked { reasons, .. } = outcome else {
            panic!("expected Blocked, got {outcome:?}");
        };
        assert!(reasons.iter().any(|r| r.code == "ERR_MIGRATION_NO_LOADER"));
        assert!(provisioner.calls.lock().unwrap().is_empty());
        assert_untouched(&ctx, "noloader");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn the_lock_is_the_only_hard_gate_and_the_rest_are_the_users_call() {
        // Policy, deliberately: unlocking is the single consent gate for every
        // kind of deviation, and everything else is reported so the user
        // decides. A modpack instance is locked on install, so unlocking one is
        // already "I accept this diverges from the pack" — refusing it twice
        // would block the case the feature exists for.
        let (ctx, root) = context();

        // A locked instance is refused outright.
        seed_instance(&ctx, "locked", &[], |row, manifest| {
            row.is_locked = true;
            manifest.is_locked = true;
        });
        let checker = MockChecker::new();
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let outcome = migrate_instance(
            &ctx,
            "locked",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Blocked { reasons, .. } = outcome else {
            panic!("expected Blocked, got {outcome:?}");
        };
        assert!(reasons.iter().any(|r| r.code == "ERR_INSTANCE_LOCKED"));
        assert_untouched(&ctx, "locked");

        // An unlocked pack instance is allowed, and warned about.
        seed_instance(&ctx, "packed", &[], |_, manifest| {
            manifest.created_from_pack = Some("Some Pack".into());
        });
        let plan = plan_migration(&ctx, "packed", TARGET_MC, &checker, &NoopSuccessorLookup)
            .await
            .expect("an unlocked pack instance is migratable");
        assert!(
            plan.warnings.iter().any(|w| w.contains("modpack")),
            "the user has to be told it diverges: {:?}",
            plan.warnings
        );

        // A pinned mod is reported, not fatal — one pinned mod must not hold
        // the instance on an old Minecraft version forever.
        seed_instance(
            &ctx,
            "pinned",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: fabric_jar("moda", "1.0", None),
            }],
            |_, manifest| {
                manifest.mods[0].update_pinned = true;
            },
        );
        let plan = plan_migration(&ctx, "pinned", TARGET_MC, &checker, &NoopSuccessorLookup)
            .await
            .expect("a pinned entry is a blocker, not a planning refusal");
        assert!(plan
            .blockers
            .iter()
            .any(|r| r.code == "ERR_MIGRATION_PINNED"));
        assert!(plan.swaps.is_empty(), "a pinned entry is never swapped");

        // ...but proceeding past it still has to be an explicit decision.
        let outcome = execute_migration(&ctx, &plan, &provisioner, &fetcher, true, false).await;
        assert!(
            matches!(outcome, MigrationOutcome::Blocked { .. }),
            "unacknowledged blockers must stop execution: {outcome:?}"
        );
        assert_untouched(&ctx, "pinned");

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn stale_plan_is_refused_at_execution_without_mutation() {
        let (ctx, root) = context();
        seed_instance(
            &ctx,
            "stale",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: fabric_jar("moda", "1.0", None),
            }],
            |_, _| {},
        );
        let build_a = target_build("moda-2.0.jar", "2.0", &fabric_jar("moda", "2.0", None));
        let checker = MockChecker::new().ready_with_build("proj-a", build_a);
        let plan = plan_migration(&ctx, "stale", TARGET_MC, &checker, &NoopSuccessorLookup)
            .await
            .unwrap();
        // The user installs a new mod between review and execution.
        let dir = ctx.paths.instance_dir("stale").unwrap();
        std::fs::write(dir.join("mods").join("surprise.jar"), b"surprise").unwrap();
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let outcome = execute_migration(&ctx, &plan, &provisioner, &fetcher, false, false).await;
        let MigrationOutcome::Failed { phase, error, .. } = outcome else {
            panic!("expected Failed, got {outcome:?}");
        };
        assert_eq!(phase, "precondition");
        assert!(error.contains("changed after planning"));
        assert!(provisioner.calls.lock().unwrap().is_empty());
        assert!(fetcher.calls.lock().unwrap().is_empty());
        assert_untouched(&ctx, "stale");
        assert!(dir.join("mods").join("surprise.jar").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn plan_is_deterministic_and_read_only() {
        let (ctx, root) = context();
        seed_instance(
            &ctx,
            "det",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: fabric_jar("moda", "1.0", None),
            }],
            |_, _| {},
        );
        let build_a = target_build("moda-2.0.jar", "2.0", &fabric_jar("moda", "2.0", None));
        let dir = ctx.paths.instance_dir("det").unwrap();
        let before =
            agora_core::snapshot::live_file_index(&dir, crate::snapshot_scope::tracked_entries())
                .unwrap();
        let first = plan_migration(
            &ctx,
            "det",
            TARGET_MC,
            &MockChecker::new().ready_with_build("proj-a", build_a.clone()),
            &NoopSuccessorLookup,
        )
        .await
        .unwrap();
        let second = plan_migration(
            &ctx,
            "det",
            TARGET_MC,
            &MockChecker::new().ready_with_build("proj-a", build_a),
            &NoopSuccessorLookup,
        )
        .await
        .unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.swaps.len(), 1);
        assert_eq!(first.swaps[0].new_filename, "moda-2.0.jar");
        assert_eq!(
            agora_core::snapshot::live_file_index(&dir, crate::snapshot_scope::tracked_entries())
                .unwrap(),
            before,
            "planning must not touch the instance"
        );
        assert!(!dir.join(".agora").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn tampered_hash_fails_staging_before_mutation() {
        let (ctx, root) = context();
        seed_instance(
            &ctx,
            "tamper",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: fabric_jar("moda", "1.0", None),
            }],
            |_, _| {},
        );
        let good = fabric_jar("moda", "2.0", None);
        // Publish the hash but withhold the size so the *hash* check — not
        // the size shortcut — is what rejects the tampered bytes.
        let build_a = TargetBuildInfo {
            size: None,
            ..target_build("moda-2.0.jar", "2.0", &good)
        };
        let checker = MockChecker::new().ready_with_build("proj-a", build_a.clone());
        let provisioner = MockProvisioner::ok();
        // The fetcher returns bytes that do not match the published hash.
        let fetcher =
            MockFetcher::new().with(&build_a, fabric_jar("moda", "2.0-eviltampered", None));
        let outcome = migrate_instance(
            &ctx,
            "tamper",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Failed { phase, error, .. } = outcome else {
            panic!("expected Failed, got {outcome:?}");
        };
        assert_eq!(phase, "staging");
        assert!(error.contains("SHA-512 mismatch"));
        assert_untouched(&ctx, "tamper");
        let _ = std::fs::remove_dir_all(root);
    }

    // ---- Migration keeps stored links -------------------------------------

    fn link_seeded_mod(
        ctx: &Ctx,
        instance_dir: &Path,
        filename: &str,
    ) -> crate::content_bridge::StoredFile {
        let live = instance_dir.join("mods").join(filename);
        let source = instance_dir.join(".agora").join(format!("seed-{filename}"));
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::copy(&live, &source).unwrap();
        std::fs::remove_file(&live).unwrap();
        let stored = crate::content_bridge::store_and_place_file(
            ctx,
            instance_dir,
            &format!("mods/{filename}"),
            &source,
            None,
            None,
        )
        .unwrap()
        .expect("a mod is tracked content");
        let _ = std::fs::remove_file(&source);
        stored
    }

    fn mark_linked(
        ctx: &Ctx,
        instance_id: &str,
        links: &BTreeMap<String, crate::content_bridge::StoredFile>,
    ) {
        let mut manifest = read_manifest_of(ctx, instance_id);
        for entry in &mut manifest.mods {
            if let Some(stored) = links.get(&entry.filename) {
                entry.sha256 = stored.sha256.clone();
                entry.object_sha256 = Some(stored.sha256.clone());
                entry.content_item_id = Some(stored.item_id.clone());
            }
        }
        std::fs::write(
            ctx.paths.instance_manifest(instance_id).unwrap(),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn version_migration_leaves_linked_files_linked() {
        let (ctx, root) = context();
        let old_a = fabric_jar("moda", "1.0", None);
        let old_b = fabric_jar("modb", "1.0", None);
        seed_instance(
            &ctx,
            "linked",
            &[
                Seed {
                    filename: "moda-1.0.jar",
                    modrinth_id: Some("proj-a"),
                    content_type: "mod",
                    bytes: old_a,
                },
                Seed {
                    filename: "modb-1.0.jar",
                    modrinth_id: Some("proj-b"),
                    content_type: "mod",
                    bytes: old_b,
                },
            ],
            |_, _| {},
        );
        let dir = ctx.paths.instance_dir("linked").unwrap();
        let stored_a = link_seeded_mod(&ctx, &dir, "moda-1.0.jar");
        let stored_b = link_seeded_mod(&ctx, &dir, "modb-1.0.jar");
        mark_linked(
            &ctx,
            "linked",
            &BTreeMap::from([
                ("moda-1.0.jar".to_string(), stored_a.clone()),
                ("modb-1.0.jar".to_string(), stored_b.clone()),
            ]),
        );

        let new_a = fabric_jar("moda", "2.0", None);
        let new_b = fabric_jar("modb", "2.0", None);
        let build_a = target_build("moda-2.0.jar", "2.0", &new_a);
        let build_b = target_build("modb-2.0.jar", "2.0", &new_b);
        let checker = MockChecker::new()
            .ready_with_build("proj-a", build_a.clone())
            .ready_with_build("proj-b", build_b.clone());
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new()
            .with(&build_a, new_a.clone())
            .with(&build_b, new_b.clone());
        let outcome = migrate_instance(
            &ctx,
            "linked",
            TARGET_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Migrated { .. } = outcome else {
            panic!("expected Migrated, got {outcome:?}");
        };

        let manifest = read_manifest_of(&ctx, "linked");
        let replaced = manifest
            .mods
            .iter()
            .find(|entry| entry.filename == "moda-2.0.jar")
            .expect("the replacement is installed");
        let new_object = replaced
            .object_sha256
            .clone()
            .expect("the replacement goes through the store");
        assert!(replaced.content_item_id.is_some());
        assert!(ctx.paths.content_object_path(&new_object).is_file());
        assert_ne!(new_object, stored_a.sha256);

        // Every replacement is a link to its store object, never a plain copy.
        let replaced_b = manifest
            .mods
            .iter()
            .find(|entry| entry.filename == "modb-2.0.jar")
            .expect("the second replacement is installed");
        let new_b_object = replaced_b
            .object_sha256
            .clone()
            .expect("the replacement goes through the store");
        assert!(replaced_b.content_item_id.is_some());
        assert_ne!(new_b_object, stored_b.sha256);
        assert!(ctx.paths.content_object_path(&new_b_object).is_file());
        // The old linked objects are untouched; migration never rewrites them.
        assert!(ctx.paths.content_object_path(&stored_a.sha256).is_file());
        assert!(ctx.paths.content_object_path(&stored_b.sha256).is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            for name in ["moda-2.0.jar", "modb-2.0.jar"] {
                assert!(
                    std::fs::metadata(dir.join("mods").join(name))
                        .unwrap()
                        .nlink()
                        >= 2,
                    "{name} stays a link to its object"
                );
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    // ---- Exact-target migration (MASTER_SPEC 34.6) -------------------------

    #[tokio::test]
    async fn exact_mode_same_minecraft_new_loader_build_migrates() {
        let (ctx, root) = context();
        let old_a = fabric_jar("moda", "1.0", None);
        seed_instance(
            &ctx,
            "exact-same-mc",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: old_a.clone(),
            }],
            |_, _| {},
        );
        // Same Minecraft version + same mod build: no content swaps needed, while
        // today's mode refuses same-Minecraft targets as a no-op.
        let build_a_same = target_build("moda-1.0.jar", "1.0", &old_a);
        let checker = MockChecker::new().ready_with_build("proj-a", build_a_same);
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();

        let legacy_outcome = migrate_instance(
            &ctx,
            "exact-same-mc",
            SOURCE_MC,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Blocked { reasons, .. } = legacy_outcome else {
            panic!("today's mode should refuse same-Minecraft target: {legacy_outcome:?}");
        };
        assert!(reasons.iter().any(|r| r.code == "ERR_MIGRATION_NOOP"));

        let target = ExactMigrationTarget {
            minecraft: SOURCE_MC.into(),
            loader: "fabric".into(),
            loader_version: "0.19.0".into(),
        };
        let plan = plan_exact_migration(
            &ctx,
            "exact-same-mc",
            &target,
            &checker,
            &NoopSuccessorLookup,
        )
        .await
        .expect("exact mode allows same Minecraft with new loader build");
        assert_eq!(
            plan.target,
            MigrationTarget::Exact {
                minecraft: SOURCE_MC.into(),
                loader: "fabric".into(),
                loader_version: "0.19.0".into(),
            }
        );
        assert!(
            plan.swaps.is_empty(),
            "unchanged mod on same MC needs no swap: {:?}",
            plan.swaps
        );
        assert!(
            plan.warnings.iter().any(|w| w.contains("no content swaps")),
            "plan explains no content swaps are needed: {:?}",
            plan.warnings
        );

        let outcome = migrate_instance_exact(
            &ctx,
            "exact-same-mc",
            &target,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Migrated {
            from_version,
            to_version,
            loader_version,
            replaced,
            ..
        } = outcome
        else {
            panic!("expected Migrated, got {outcome:?}");
        };
        assert_eq!(from_version, SOURCE_MC);
        assert_eq!(to_version, SOURCE_MC);
        assert_eq!(loader_version.as_deref(), Some("0.19.0"));
        assert!(replaced.is_empty());
        assert!(fetcher.calls.lock().unwrap().is_empty());
        assert_eq!(
            provisioner.calls.lock().unwrap().as_slice(),
            &[(
                "fabric".to_string(),
                SOURCE_MC.to_string(),
                "0.19.0".to_string()
            )]
        );

        let manifest = read_manifest_of(&ctx, "exact-same-mc");
        assert_eq!(manifest.minecraft_version, SOURCE_MC);
        assert_eq!(manifest.loader, "fabric");
        assert_eq!(manifest.loader_version, "0.19.0");
        assert_eq!(manifest.mods.len(), 1);
        assert_eq!(manifest.mods[0].filename, "moda-1.0.jar");

        let row = read_row(&ctx, "exact-same-mc");
        assert_eq!(row.minecraft_version, SOURCE_MC);
        assert_eq!(row.loader, "fabric");
        assert_eq!(row.loader_version, "0.19.0");

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn exact_mode_new_minecraft_uses_pinned_loader_not_newest() {
        let (ctx, root) = context();
        let pinned_loader = "0.18.1";
        let newest_loader = expected_latest_loader("fabric", TARGET_MC);
        assert_ne!(
            pinned_loader, newest_loader,
            "test relies on pinned build not being the newest catalog build"
        );

        let old_a = fabric_jar("moda", "1.0", None);
        let new_a = fabric_jar("moda", "2.0", None);
        let build_a = target_build("moda-2.0.jar", "2.0", &new_a);

        for id in ["latest-mode", "exact-mode"] {
            seed_instance(
                &ctx,
                id,
                &[Seed {
                    filename: "moda-1.0.jar",
                    modrinth_id: Some("proj-a"),
                    content_type: "mod",
                    bytes: old_a.clone(),
                }],
                |_, _| {},
            );
        }

        let checker = MockChecker::new().ready_with_build("proj-a", build_a.clone());
        let provisioner_latest = MockProvisioner::ok();
        let fetcher = MockFetcher::new().with(&build_a, new_a.clone());
        let latest_outcome = migrate_instance(
            &ctx,
            "latest-mode",
            TARGET_MC,
            &services(&checker, &provisioner_latest, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Migrated {
            loader_version: latest_lv,
            ..
        } = latest_outcome
        else {
            panic!("expected Migrated for today's mode, got {latest_outcome:?}");
        };
        assert_eq!(latest_lv.as_deref(), Some(newest_loader.as_str()));
        assert_eq!(
            read_manifest_of(&ctx, "latest-mode").loader_version,
            newest_loader
        );
        assert_eq!(read_row(&ctx, "latest-mode").loader_version, newest_loader);

        let provisioner_exact = MockProvisioner::ok();
        let target = ExactMigrationTarget {
            minecraft: TARGET_MC.into(),
            loader: "fabric".into(),
            loader_version: pinned_loader.into(),
        };
        let exact_outcome = migrate_instance_exact(
            &ctx,
            "exact-mode",
            &target,
            &services(&checker, &provisioner_exact, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Migrated {
            loader_version: exact_lv,
            ..
        } = exact_outcome
        else {
            panic!("expected Migrated for exact mode, got {exact_outcome:?}");
        };
        assert_eq!(exact_lv.as_deref(), Some(pinned_loader));
        assert_eq!(
            provisioner_exact.calls.lock().unwrap().as_slice(),
            &[(
                "fabric".to_string(),
                TARGET_MC.to_string(),
                pinned_loader.to_string()
            )]
        );

        let manifest = read_manifest_of(&ctx, "exact-mode");
        assert_eq!(manifest.minecraft_version, TARGET_MC);
        assert_eq!(manifest.loader_version, pinned_loader);
        let row = read_row(&ctx, "exact-mode");
        assert_eq!(row.minecraft_version, TARGET_MC);
        assert_eq!(row.loader_version, pinned_loader);

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn exact_mode_missing_loader_build_is_refused_without_mutation() {
        let (ctx, root) = context();
        seed_instance(
            &ctx,
            "missing-build",
            &[Seed {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                bytes: fabric_jar("moda", "1.0", None),
            }],
            |_, _| {},
        );
        let build_a = target_build("moda-2.0.jar", "2.0", &fabric_jar("moda", "2.0", None));
        let checker = MockChecker::new().ready_with_build("proj-a", build_a);
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let missing_version = "0.99.99-phantom";
        let target = ExactMigrationTarget {
            minecraft: TARGET_MC.into(),
            loader: "fabric".into(),
            loader_version: missing_version.into(),
        };

        let outcome = migrate_instance_exact(
            &ctx,
            "missing-build",
            &target,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Blocked { reasons, .. } = outcome else {
            panic!("expected Blocked, got {outcome:?}");
        };
        assert!(
            reasons.iter().any(|r| r.code == "ERR_MIGRATION_LOADER_VERSION_MISSING"
                && r.message.contains(missing_version)),
            "expected ERR_MIGRATION_LOADER_VERSION_MISSING naming {missing_version}, got {reasons:?}"
        );
        assert!(provisioner.calls.lock().unwrap().is_empty());
        assert!(fetcher.calls.lock().unwrap().is_empty());
        assert_untouched(&ctx, "missing-build");

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn exact_mode_loader_family_change_is_refused() {
        let (ctx, root) = context();
        seed_instance(&ctx, "family-change", &[], |_, _| {});
        let checker = MockChecker::new();
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let target = ExactMigrationTarget {
            minecraft: TARGET_MC.into(),
            loader: "quilt".into(),
            loader_version: "0.18.1".into(),
        };

        let outcome = migrate_instance_exact(
            &ctx,
            "family-change",
            &target,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Blocked { reasons, .. } = outcome else {
            panic!("expected Blocked, got {outcome:?}");
        };
        assert!(
            reasons
                .iter()
                .any(|r| r.code == "ERR_MIGRATION_LOADER_CHANGE_UNSUPPORTED"
                    && r.message.to_ascii_lowercase().contains("not supported")),
            "expected ERR_MIGRATION_LOADER_CHANGE_UNSUPPORTED, got {reasons:?}"
        );
        assert!(provisioner.calls.lock().unwrap().is_empty());
        assert_untouched(&ctx, "family-change");

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn exact_mode_equal_to_current_is_refused_as_noop() {
        let (ctx, root) = context();
        seed_instance(&ctx, "exact-noop", &[], |_, _| {});
        let checker = MockChecker::new();
        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let target = ExactMigrationTarget {
            minecraft: SOURCE_MC.into(),
            loader: "fabric".into(),
            loader_version: SOURCE_LOADER_VERSION.into(),
        };

        let outcome = migrate_instance_exact(
            &ctx,
            "exact-noop",
            &target,
            &services(&checker, &provisioner, &fetcher),
            false,
        )
        .await;
        let MigrationOutcome::Blocked { reasons, .. } = outcome else {
            panic!("expected Blocked, got {outcome:?}");
        };
        assert!(
            reasons.iter().any(|r| r.code == "ERR_MIGRATION_NOOP"),
            "expected ERR_MIGRATION_NOOP, got {reasons:?}"
        );
        assert!(provisioner.calls.lock().unwrap().is_empty());
        assert_untouched(&ctx, "exact-noop");

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn exact_plan_records_mode_and_apply_refuses_mismatched_target() {
        let (ctx, root) = context();
        seed_instance(&ctx, "stale-target", &[], |_, _| {});
        let checker = MockChecker::new();
        let latest_plan = plan_migration(
            &ctx,
            "stale-target",
            TARGET_MC,
            &checker,
            &NoopSuccessorLookup,
        )
        .await
        .unwrap();
        assert_eq!(
            latest_plan.target,
            MigrationTarget::Latest {
                minecraft: TARGET_MC.into(),
            }
        );

        let target = ExactMigrationTarget {
            minecraft: SOURCE_MC.into(),
            loader: "fabric".into(),
            loader_version: "0.19.0".into(),
        };
        let mut exact_plan = plan_exact_migration(
            &ctx,
            "stale-target",
            &target,
            &checker,
            &NoopSuccessorLookup,
        )
        .await
        .unwrap();
        exact_plan.target = MigrationTarget::Exact {
            minecraft: SOURCE_MC.into(),
            loader: "fabric".into(),
            loader_version: "0.19.1".into(),
        };

        let provisioner = MockProvisioner::ok();
        let fetcher = MockFetcher::new();
        let outcome =
            execute_migration(&ctx, &exact_plan, &provisioner, &fetcher, false, false).await;
        let MigrationOutcome::Failed { phase, .. } = outcome else {
            panic!("expected Failed when plan target mismatches, got {outcome:?}");
        };
        assert_eq!(phase, "precondition");
        assert!(provisioner.calls.lock().unwrap().is_empty());
        assert_untouched(&ctx, "stale-target");

        // Service facade exposes exact-target planning and migration.
        let service = VersionMigrationService::new(ctx.clone());
        let rejection = service
            .plan_exact(
                "stale-target",
                &ExactMigrationTarget {
                    minecraft: SOURCE_MC.into(),
                    loader: "fabric".into(),
                    loader_version: SOURCE_LOADER_VERSION.into(),
                },
            )
            .await
            .unwrap_err();
        assert!(rejection
            .reasons
            .iter()
            .any(|r| r.code == "ERR_MIGRATION_NOOP"));
        let svc_outcome = service
            .migrate_exact(
                "stale-target",
                &ExactMigrationTarget {
                    minecraft: TARGET_MC.into(),
                    loader: "quilt".into(),
                    loader_version: "0.18.1".into(),
                },
                false,
            )
            .await;
        let MigrationOutcome::Blocked { reasons, .. } = svc_outcome else {
            panic!("expected Blocked from service.migrate_exact, got {svc_outcome:?}");
        };
        assert!(reasons
            .iter()
            .any(|r| r.code == "ERR_MIGRATION_LOADER_CHANGE_UNSUPPORTED"));

        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
#[path = "version_migration_review_tests.rs"]
mod review_tests;
