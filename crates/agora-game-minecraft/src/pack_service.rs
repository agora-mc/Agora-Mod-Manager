//! Reviewed pack membership changes for the CLI and desktop.

use super::*;
use crate::pack_planner::{
    self, Change, CurrentState, Decision, FileSource, Fingerprint, LocalArchiveChoice,
    LocalArchiveMember, PinMismatchChoice, Plan, ReviewChoices,
};
use crate::providers::install::{authorize_pack_import, ProviderRegistry, ResolveRequest};
use crate::version_migration::PackMigration;
use agora_game_api::game::fold_path_case;
use agora_game_api::GameHost;
use pack_state::{PackMember, PackPins, PackRevision, PackRole, PackSource, PackState};
use staged_apply::SnapshotParent;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[path = "pack_catalog_manifest.rs"]
pub(crate) mod catalog;
#[path = "pack_local_manifest.rs"]
mod local_manifest;
#[path = "pack_mismatch.rs"]
mod mismatch;

const SNAPSHOT_SETTING: &str = "snapshot_before_pack_changes";
const MANIFEST: &str = "instance_manifest.json";
pub const CATALOG_PROVIDER: &str = "agora-catalog";

#[derive(Debug, Clone)]
pub enum CatalogSelection {
    /// Choose the newest locked release, or the flexible recipe if there are none.
    Latest,
    /// Choose the newest locked release. A release member requires a release.
    LatestRelease,
    Recipe,
    Release(String),
}

#[derive(Debug, Clone)]
pub enum PackOperation {
    Add(PathBuf),
    AddManifest(PathBuf),
    AddCatalog {
        id: String,
        selection: CatalogSelection,
    },
    AddProvider(Box<crate::import::ProviderPackImport>),
    /// The releases to apply in one transaction. Include every member to update all.
    Update(Vec<MemberUpdate>),
    UpdateSources(Vec<SourceMemberUpdate>),
    UpdateFromFile {
        member_id: String,
        archive: PathBuf,
    },
    Remove(String),
    Detach(String),
}

#[derive(Debug, Clone)]
pub struct MemberUpdate {
    pub member_id: String,
    pub archive: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ProviderMemberUpdate {
    pub member_id: String,
    pub release: crate::import::ProviderPackImport,
}

#[derive(Debug, Clone)]
pub enum SourceMemberUpdate {
    Provider(Box<ProviderMemberUpdate>),
    Catalog {
        member_id: String,
        release: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct ProviderRelease {
    pub provider: String,
    pub project: String,
    pub version: Option<String>,
    pub allow_unverified: bool,
}

#[derive(Clone)]
pub struct PackService {
    ctx: Ctx,
    allow_while_running: bool,
    undo_snapshot: Option<bool>,
    migration_services: mismatch::Services,
}

/// Holds the exact resolved artifacts and input fingerprint for one review.
pub struct ReviewedPackPlan {
    instance_id: String,
    dir: PathBuf,
    prepared: Prepared,
    effective: Prepared,
    question: Option<mismatch::Question>,
    migration: Option<Arc<PackMigration>>,
    fingerprint: Fingerprint,
    epoch: snapshot::InstanceEpoch,
    consumed: Arc<AtomicBool>,
    live_paths: BTreeMap<String, Option<String>>,
    alias_digest: String,
    choices: ReviewChoices,
    allow_while_running: bool,
    preview: Plan,
}

impl ReviewedPackPlan {
    pub fn preview(&self) -> &Plan {
        &self.preview
    }

    pub fn warnings(&self) -> &[String] {
        &self.effective.warnings
    }
}

#[derive(Debug)]
pub struct PackApplyOutcome {
    pub snapshot_id: Option<String>,
    pub kept_aside: Vec<PathBuf>,
    pub cleanup_pending: bool,
}

impl PackService {
    pub fn new(ctx: Ctx) -> Self {
        Self {
            migration_services: mismatch::Services::live(&ctx),
            ctx,
            allow_while_running: false,
            undo_snapshot: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_migration_services(
        mut self,
        checker: Arc<dyn crate::migration_report::ModrinthChecker>,
        provisioner: Arc<dyn crate::version_migration::LoaderProvisioner>,
        fetcher: Arc<dyn crate::version_migration::ArtifactFetcher>,
    ) -> Self {
        self.migration_services = mismatch::Services {
            checker,
            provisioner,
            fetcher,
        };
        self
    }

    pub fn with_allow_while_running(mut self, allow: bool) -> Self {
        self.allow_while_running = allow;
        self
    }

    /// Whether this change takes an undo snapshot before it writes, answered for this change only
    /// (the review's "Take a snapshot first" box, CLI `--snapshot` / `--no-snapshot`). `None`
    /// follows the `snapshot_before_pack_changes` setting. A change that migrates the instance
    /// always takes one: its rollback restores from it.
    pub fn with_undo_snapshot(mut self, choice: Option<bool>) -> Self {
        self.undo_snapshot = choice;
        self
    }

    /// Whether this service was told to allow changes while the game runs
    /// (`--while-running`), the answer every operation it plans carries.
    pub fn allows_running(&self) -> bool {
        self.allow_while_running
    }

    /// Merge a catalog pack (`pack add --catalog`). A curated recipe merges as itself. An entry
    /// whose source is `provider_pack` merges the version the curators pinned, after the same check
    /// creating an instance from it makes (`install::resolve_catalog_provider_pack`): a plan that is
    /// no longer the reviewed one is refused unless `accept_changed`, and then it merges as ordinary
    /// content from its source. Such an entry has exactly one version, so a named release is refused.
    pub async fn plan_catalog_add(
        &self,
        instance_id: &str,
        registry: &ProviderRegistry,
        id: &str,
        selection: CatalogSelection,
        accept_changed: bool,
        allow_unverified: bool,
    ) -> LauncherResult<ReviewedPackPlan> {
        if let Some(item) = crate::providers::install::catalog_provider_pack_entry(&self.ctx, id) {
            if let CatalogSelection::Release(release) = &selection {
                return Err(error(format!(
                    "'{}' is pinned to one version by the curators, so it has no release '{release}' to choose.",
                    item.name
                )));
            }
            let (pin, plan) = crate::providers::install::resolve_catalog_provider_pack(
                &self.ctx,
                registry,
                &item,
                accept_changed,
            )
            .await?;
            let pack = authorize_pack_import(
                &self.ctx,
                registry,
                &pin.provider_id,
                &pin.project_id,
                plan,
                allow_unverified,
            )?;
            return self
                .plan_on_worker(instance_id, PackOperation::AddProvider(Box::new(pack)))
                .await;
        }
        self.plan_on_worker(
            instance_id,
            PackOperation::AddCatalog {
                id: id.to_owned(),
                selection,
            },
        )
        .await
    }

    pub async fn plan_provider_add(
        &self,
        instance_id: &str,
        registry: &ProviderRegistry,
        release: ProviderRelease,
    ) -> LauncherResult<ReviewedPackPlan> {
        self.plan_provider_add_inner(instance_id, registry, release, Arc::new(NetworkFetcher))
            .await
    }

    #[cfg(test)]
    pub(crate) async fn plan_provider_add_with_fetcher(
        &self,
        instance_id: &str,
        registry: &ProviderRegistry,
        release: ProviderRelease,
        fetcher: Arc<dyn PackFileFetcher>,
    ) -> LauncherResult<ReviewedPackPlan> {
        self.plan_provider_add_inner(instance_id, registry, release, fetcher)
            .await
    }

    async fn plan_provider_add_inner(
        &self,
        instance_id: &str,
        registry: &ProviderRegistry,
        release: ProviderRelease,
        fetcher: Arc<dyn PackFileFetcher>,
    ) -> LauncherResult<ReviewedPackPlan> {
        let pack = self.resolve_provider(registry, release).await?;
        self.plan_on_worker_with_fetcher(
            instance_id,
            PackOperation::AddProvider(Box::new(pack)),
            fetcher,
        )
        .await
    }

    /// Review updates from each member's source. An explicit release selects one catalog member.
    pub async fn plan_source_update(
        &self,
        instance_id: &str,
        registry: &ProviderRegistry,
        ids: &[String],
        allow_unverified: bool,
        catalog_release: Option<String>,
    ) -> LauncherResult<ReviewedPackPlan> {
        self.plan_source_update_inner(
            instance_id,
            registry,
            ids,
            allow_unverified,
            catalog_release,
            Arc::new(NetworkFetcher),
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn plan_source_update_with_fetcher(
        &self,
        instance_id: &str,
        registry: &ProviderRegistry,
        ids: &[String],
        allow_unverified: bool,
        catalog_release: Option<String>,
        fetcher: Arc<dyn PackFileFetcher>,
    ) -> LauncherResult<ReviewedPackPlan> {
        self.plan_source_update_inner(
            instance_id,
            registry,
            ids,
            allow_unverified,
            catalog_release,
            fetcher,
        )
        .await
    }

    async fn plan_source_update_inner(
        &self,
        instance_id: &str,
        registry: &ProviderRegistry,
        ids: &[String],
        allow_unverified: bool,
        catalog_release: Option<String>,
        fetcher: Arc<dyn PackFileFetcher>,
    ) -> LauncherResult<ReviewedPackPlan> {
        if catalog_release.is_some() && ids.len() != 1 {
            return Err(error(
                "Choose one catalog member to update with a named release.",
            ));
        }
        let instance_id = agora_game_api::path::sanitize_id(instance_id);
        let state = {
            let conn = self
                .ctx
                .db_read_only()
                .map_err(|_| LauncherError::LocalStateFailed)?;
            let dir = self.ctx.paths.instance_dir(&instance_id)?;
            pack_state::read_instance(&dir, &conn, &instance_id)?
        };
        let members: Vec<_> = if ids.is_empty() {
            state.members.iter().collect()
        } else {
            ids.iter()
                .map(|id| lookup(&state, id))
                .collect::<LauncherResult<_>>()?
        };
        let mut updates = Vec::new();
        for member in members {
            if member.source.provider == CATALOG_PROVIDER {
                updates.push(SourceMemberUpdate::Catalog {
                    member_id: member.member_id.clone(),
                    release: catalog_release.clone(),
                });
                continue;
            }
            if catalog_release.is_some() {
                return Err(error("A named catalog release requires a catalog member."));
            }
            let project = member.source.project.clone().ok_or_else(|| {
                error(format!(
                    "Supply an archive to update '{}'.",
                    member.source.display_name
                ))
            })?;
            let release = self
                .resolve_provider(
                    registry,
                    ProviderRelease {
                        provider: member.source.provider.clone(),
                        project,
                        version: None,
                        allow_unverified,
                    },
                )
                .await?;
            updates.push(SourceMemberUpdate::Provider(Box::new(
                ProviderMemberUpdate {
                    member_id: member.member_id.clone(),
                    release,
                },
            )));
        }
        self.plan_on_worker_with_fetcher(
            &instance_id,
            PackOperation::UpdateSources(updates),
            fetcher,
        )
        .await
    }

    async fn resolve_provider(
        &self,
        registry: &ProviderRegistry,
        release: ProviderRelease,
    ) -> LauncherResult<crate::import::ProviderPackImport> {
        let plan = registry
            .usable(&release.provider)?
            .resolve(ResolveRequest {
                project_id: release.project.clone(),
                version_id: release.version,
                // The release declares its own runtime. An adapted member resolves its mods
                // for the recorded target after the source release has been obtained.
                minecraft_version: String::new(),
                loader: String::new(),
            })
            .await?;
        authorize_pack_import(
            &self.ctx,
            registry,
            &release.provider,
            &release.project,
            plan,
            release.allow_unverified,
        )
    }

    async fn plan_on_worker(
        &self,
        instance_id: &str,
        operation: PackOperation,
    ) -> LauncherResult<ReviewedPackPlan> {
        self.plan_on_worker_with_fetcher(instance_id, operation, Arc::new(NetworkFetcher))
            .await
    }

    async fn plan_on_worker_with_fetcher(
        &self,
        instance_id: &str,
        operation: PackOperation,
        fetcher: Arc<dyn PackFileFetcher>,
    ) -> LauncherResult<ReviewedPackPlan> {
        let worker = self.clone();
        let id = instance_id.to_owned();
        tokio::task::spawn_blocking(move || worker.plan_with_fetcher(&id, operation, &*fetcher))
            .await
            .map_err(|e| error(e.to_string()))?
    }

    pub fn plan(
        &self,
        instance_id: &str,
        operation: PackOperation,
    ) -> LauncherResult<ReviewedPackPlan> {
        self.plan_with_fetcher(instance_id, operation, &NetworkFetcher)
    }

    pub(super) fn plan_with_fetcher(
        &self,
        instance_id: &str,
        operation: PackOperation,
        fetcher: &(impl PackFileFetcher + ?Sized),
    ) -> LauncherResult<ReviewedPackPlan> {
        self.plan_with_sources(
            instance_id,
            operation,
            fetcher,
            &catalog::LiveSources(&self.ctx),
        )
    }

    pub(crate) fn plan_with_sources(
        &self,
        instance_id: &str,
        operation: PackOperation,
        fetcher: &(impl PackFileFetcher + ?Sized),
        sources: &impl catalog::Sources,
    ) -> LauncherResult<ReviewedPackPlan> {
        let instance_id = agora_game_api::path::sanitize_id(instance_id);
        let dir = self.ctx.paths.instance_dir(&instance_id)?;
        let conn = self
            .ctx
            .db_read_only()
            .map_err(|_| LauncherError::LocalStateFailed)?;
        let state = pack_state::read_instance(&dir, &conn, &instance_id)?;
        drop(conn);
        let runtime = runtime_pins(&helpers::read_manifest(&dir.join(MANIFEST))?);
        let staging = self
            .ctx
            .paths
            .staging_dir(&format!("pack-review-{}", uuid::Uuid::new_v4()))?;
        let prepared = Prepared::new(
            staging,
            operation,
            &state,
            (&self.ctx, &dir),
            &runtime,
            fetcher,
            sources,
        )?;
        let guard = pack_guard(
            &self.ctx,
            &instance_id,
            "capture pack review",
            self.allow_while_running,
        )?;
        let conn = self.ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
        let current = Capture::read(&dir, &conn, &instance_id, &prepared, Some(&self.ctx))?;
        if current.state != state || runtime_pins(&current.manifest) != runtime {
            return Err(stale_review());
        }
        let choices = ReviewChoices::default();
        let mut effective = prepared.clone();
        effective.select_pack_mods(&choices)?;
        let mut preview = current.plan(&effective, &choices)?;
        let local_members = prepared.local_archive_members(&state);
        let question = if preview.already_installed || !local_members.is_empty() {
            None
        } else {
            mismatch::Question::new(&effective, runtime)
        };
        if let Some(question) = &question {
            question.issue_review(&mut preview, None);
        }
        review_local_archive(&mut preview, local_members, None);
        prepared.review_pack_mods(&mut preview, &choices);
        let fingerprint = current.fingerprint()?;
        let epoch = snapshot::instance_epoch(&dir).map_err(|err| error(err.to_string()))?;
        let review = ReviewedPackPlan {
            instance_id,
            dir,
            effective,
            prepared,
            question,
            migration: None,
            fingerprint,
            epoch,
            consumed: Arc::new(AtomicBool::new(false)),
            live_paths: preview.fingerprint.paths.clone(),
            alias_digest: current.alias_digest,
            choices,
            allow_while_running: self.allow_while_running,
            preview,
        };
        drop(guard);
        if !review.preview.already_installed
            && review
                .prepared
                .change
                .incoming_members()
                .any(|member| member.adapted_to.is_some())
        {
            self.replan_inner(&review, &ReviewChoices::default(), true)
        } else {
            Ok(review)
        }
    }

    /// Recompute the preview from the same reviewed inputs using the selected answers.
    pub fn replan(
        &self,
        reviewed: &ReviewedPackPlan,
        choices: &ReviewChoices,
    ) -> LauncherResult<ReviewedPackPlan> {
        self.replan_inner(reviewed, choices, false)
    }

    fn replan_inner(
        &self,
        reviewed: &ReviewedPackPlan,
        choices: &ReviewChoices,
        resolve_adapted: bool,
    ) -> LauncherResult<ReviewedPackPlan> {
        let guard = pack_guard(
            &self.ctx,
            &reviewed.instance_id,
            "review pack choices",
            reviewed.allow_while_running,
        )?;
        let conn = self.ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
        let current = self.checked_capture(&conn, reviewed)?;
        drop(guard);
        drop(conn);

        let local_members = reviewed.prepared.local_archive_members(&current.state);
        let (effective, migration, question) = if !resolve_adapted
            && choices.pin_mismatch == reviewed.choices.pin_mismatch
            && choices.local_archive == reviewed.choices.local_archive
            && choices.pack_mods == reviewed.choices.pack_mods
        {
            (
                reviewed.effective.clone(),
                reviewed.migration.clone(),
                reviewed.question.clone(),
            )
        } else {
            let mut effective = reviewed.prepared.clone();
            effective.select_pack_mods(choices)?;
            if let Some(choice) = &choices.local_archive {
                effective.answer_local_archive(&current.state, &local_members, choice)?;
            }
            let question = if reviewed.preview.already_installed
                || (!local_members.is_empty() && choices.local_archive.is_none())
            {
                None
            } else {
                mismatch::Question::new(&effective, runtime_pins(&current.manifest))
            };
            if choices.pin_mismatch.is_some() && question.is_none() {
                return Err(error("This review has no pack pin mismatch to answer."));
            }
            let adapt_selected = question
                .as_ref()
                .filter(|_| choices.pin_mismatch == Some(PinMismatchChoice::Adapt));
            if adapt_selected.is_some()
                || effective
                    .change
                    .incoming_members()
                    .any(|member| member.adapted_to.is_some())
            {
                mismatch::resolve(mismatch::adapt(
                    &mut effective,
                    &runtime_pins(&current.manifest),
                    adapt_selected,
                    &self.migration_services,
                ))?;
            }
            let migration = if let Some(question) = question
                .as_ref()
                .filter(|_| choices.pin_mismatch == Some(PinMismatchChoice::Migrate))
            {
                let migration = mismatch::resolve(question.migrate(
                    &self.ctx,
                    &current,
                    &effective,
                    &self.migration_services,
                ))?;
                effective
                    .warnings
                    .extend(migration.plan.warnings.iter().cloned());
                Some(Arc::new(migration))
            } else {
                None
            };
            (effective, migration, question)
        };

        let _guard = pack_guard(
            &self.ctx,
            &reviewed.instance_id,
            "capture pack choices",
            reviewed.allow_while_running,
        )?;
        let conn = self.ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
        self.checked_capture(&conn, reviewed)?;
        let current = if let Some(migration) = &migration {
            migration.check_current(&self.ctx, &reviewed.dir)?;
            Capture::read_projected(
                &reviewed.dir,
                &conn,
                &reviewed.instance_id,
                &effective,
                Some(&self.ctx),
                Some(migration),
            )?
        } else {
            Capture::read(
                &reviewed.dir,
                &conn,
                &reviewed.instance_id,
                &effective,
                Some(&self.ctx),
            )?
        };
        let mut preview = current.plan(&effective, choices)?;
        if migration.is_some() {
            // The merge is planned on the instance as the move leaves it, so its changes leave out
            // what the move itself rewrites (each mod swapped for its build for the new version).
            // The review lists the whole change: the live files against the final ones.
            let live = Capture::read(
                &reviewed.dir,
                &conn,
                &reviewed.instance_id,
                &effective,
                Some(&self.ctx),
            )?;
            preview.changes = pack_planner::planned_changes(&live.inventory, &preview.files);
        }
        if let Some(question) = &question {
            question.issue_review(&mut preview, choices.pin_mismatch);
        }
        review_local_archive(&mut preview, local_members, choices.local_archive.clone());
        reviewed.prepared.review_pack_mods(&mut preview, choices);
        let mut live_paths = reviewed.live_paths.clone();
        if let Some(migration) = &migration {
            mismatch::migration_issues(&mut preview, migration, choices);
            for path in preview.fingerprint.paths.keys() {
                live_paths.insert(path.clone(), file_hash(&reviewed.dir, path)?);
            }
        } else {
            live_paths.extend(preview.fingerprint.paths.clone());
        }
        Ok(ReviewedPackPlan {
            instance_id: reviewed.instance_id.clone(),
            dir: reviewed.dir.clone(),
            prepared: reviewed.prepared.clone(),
            effective,
            question,
            migration,
            fingerprint: reviewed.fingerprint.clone(),
            epoch: reviewed.epoch,
            consumed: reviewed.consumed.clone(),
            live_paths,
            alias_digest: reviewed.alias_digest.clone(),
            choices: choices.clone(),
            allow_while_running: reviewed.allow_while_running,
            preview,
        })
    }

    pub fn apply(&self, reviewed: &ReviewedPackPlan) -> LauncherResult<PackApplyOutcome> {
        let operation = self
            .ctx
            .operation_manager
            .register_for_instance("Apply pack change", &reviewed.instance_id);
        let result = self.apply_inner(reviewed);
        match &result {
            Ok(_) => operation.complete(),
            Err(error) => operation.fail(error.to_string()),
        }
        result
    }

    fn apply_inner(&self, reviewed: &ReviewedPackPlan) -> LauncherResult<PackApplyOutcome> {
        if reviewed.consumed.load(Ordering::Acquire) {
            return Err(stale_review());
        }
        if !reviewed.preview.applicable {
            return Err(error(format!(
                "The pack change needs review: {:?}",
                reviewed.preview.issues
            )));
        }
        if let Some(migration) = &reviewed.migration {
            mismatch::resolve(migration.provision(self.migration_services.provisioner.as_ref()))?;
        }
        let guard = pack_guard(
            &self.ctx,
            &reviewed.instance_id,
            "apply reviewed pack change",
            reviewed.allow_while_running && reviewed.migration.is_none(),
        )?;
        let mut conn = self.ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
        self.checked_capture(&conn, reviewed)?;
        let outcome = if let Some(migration) = &reviewed.migration {
            self.migrate_and_merge(reviewed, migration, &guard, &mut conn)?
        } else {
            let current = Capture::read(
                &reviewed.dir,
                &conn,
                &reviewed.instance_id,
                &reviewed.effective,
                Some(&self.ctx),
            )?;
            apply_desired(
                MergeMode::Ordinary(Some(&self.ctx), self.undo_snapshot),
                &guard,
                &mut conn,
                &reviewed.dir,
                &current,
                &reviewed.effective,
                reviewed.preview.clone(),
            )
            .map_err(|failure| failure.error)?
        };
        reviewed.consumed.store(true, Ordering::Release);
        Ok(outcome)
    }

    fn migrate_and_merge(
        &self,
        reviewed: &ReviewedPackPlan,
        migration: &PackMigration,
        guard: &InstanceGuard,
        conn: &mut rusqlite::Connection,
    ) -> LauncherResult<PackApplyOutcome> {
        let dir = &reviewed.dir;
        migration.check_current(&self.ctx, dir)?;
        let migration_writes = migration.planned_writes(dir)?;
        let scope = Self::migration_recovery_scope(
            &migration_writes,
            reviewed
                .preview
                .fingerprint
                .paths
                .keys()
                .map(String::as_str),
            reviewed.preview.files.keys().map(String::as_str),
        )?;
        let roots = scope.iter().map(String::as_str).collect::<Vec<_>>();
        let snapshot = snapshot::create_snapshot_scoped_with_origin(
            dir,
            Some("pack-migrate-merge"),
            &roots,
            snapshot::SnapshotOrigin::Migration,
        )
        .map_err(error)?;
        let parent = SnapshotParent::new(reviewed.instance_id.clone(), snapshot.id.clone());
        let migration_report = migration.commit(&self.ctx, guard, conn, dir, &parent)?;
        let parent = migration_report.snapshot_parent.unwrap_or(parent);

        use test_seams::PackMigrationInterruption;
        let interruption = self.ctx.test_seams.take_pack_migration_interruption();
        if interruption == Some(PackMigrationInterruption::Crash) {
            return Err(error("Interrupted after migration commit."));
        }
        let merge = (|| {
            let capture = Capture::read(
                dir,
                conn,
                &reviewed.instance_id,
                &reviewed.effective,
                Some(&self.ctx),
            )?;
            for (path, hash) in &reviewed.preview.fingerprint.paths {
                if file_hash(dir, path)? != *hash {
                    return Err(stale_review());
                }
            }
            let mode = MergeMode::AfterMigration {
                ctx: &self.ctx,
                parent: &parent,
                fail_receipt: interruption == Some(PackMigrationInterruption::FailMerge),
            };
            apply_desired(
                mode,
                guard,
                conn,
                dir,
                &capture,
                &reviewed.effective,
                reviewed.preview.clone(),
            )
            .map_err(|failure| failure.error)
        })();
        let mut outcome = match merge {
            Ok(outcome) => outcome,
            Err(merge_error) => {
                let restored = SnapshotParent::rollback(&self.ctx, guard).map_err(|restore_error| error(format!(
                    "Pack merge failed ({merge_error}). Restoring snapshot {} requires recovery: {restore_error}", snapshot.id,
                )))?;
                if restored {
                    let _ = crate::health::invalidate_health_cache(dir);
                    return Err(error(format!(
                        "Pack merge failed ({merge_error}). Restored snapshot {}.",
                        snapshot.id
                    )));
                }
                // The receipt committed before the interruption, and settling completed cleanup.
                PackApplyOutcome {
                    snapshot_id: None,
                    kept_aside: Vec::new(),
                    cleanup_pending: false,
                }
            }
        };
        outcome.snapshot_id = Some(snapshot.id);
        outcome.kept_aside.extend(
            migration_report
                .kept_aside
                .into_iter()
                .map(|file| file.kept_at),
        );
        Ok(outcome)
    }

    pub(crate) fn migration_recovery_scope<'a>(
        migration_writes: &'a [String],
        fingerprint_writes: impl IntoIterator<Item = &'a str>,
        merge_writes: impl IntoIterator<Item = &'a str>,
    ) -> LauncherResult<Vec<String>> {
        let all_writes: Vec<&str> = migration_writes
            .iter()
            .map(String::as_str)
            .chain(fingerprint_writes)
            .chain(merge_writes)
            .collect();
        let scope = snapshot::recovery_scope_for_writes(
            crate::snapshot_scope::tracked_entries(),
            all_writes.iter().copied(),
        )
        .map_err(error)?;
        let roots = scope.iter().map(String::as_str).collect::<Vec<_>>();
        let uncovered =
            snapshot::uncovered_writes(&roots, all_writes.iter().copied()).map_err(error)?;
        if !uncovered.is_empty() {
            return Err(error(format!(
                "Cannot cover migration writes with a recovery snapshot: {}",
                uncovered.join(", ")
            )));
        }
        Ok(scope)
    }

    fn checked_capture(
        &self,
        conn: &rusqlite::Connection,
        reviewed: &ReviewedPackPlan,
    ) -> LauncherResult<Capture> {
        let dir = self.ctx.paths.instance_dir(&reviewed.instance_id)?;
        if reviewed.consumed.load(Ordering::Acquire)
            || dir != reviewed.dir
            || snapshot::instance_epoch(&dir).map_err(|_| stale_review())? != reviewed.epoch
        {
            return Err(stale_review());
        }
        if file_hash(&dir, MANIFEST)
            .map_err(|_| stale_review())?
            .as_deref()
            != Some(&reviewed.fingerprint.manifest_sha256)
            || file_hash(&dir, pack_state::FILE_NAME).map_err(|_| stale_review())?
                != reviewed.fingerprint.pack_state_file_sha256
        {
            return Err(stale_review());
        }
        for (path, hash) in &reviewed.live_paths {
            if file_hash(&dir, path).map_err(|_| stale_review())? != *hash {
                return Err(stale_review());
            }
        }
        reviewed.prepared.check_archives()?;
        let capture = Capture::read(
            &dir,
            conn,
            &reviewed.instance_id,
            &reviewed.prepared,
            Some(&self.ctx),
        )?;
        if capture.fingerprint()? != reviewed.fingerprint
            || capture.alias_digest != reviewed.alias_digest
        {
            return Err(stale_review());
        }
        Ok(capture)
    }
}

fn review_local_archive(
    preview: &mut Plan,
    candidates: Vec<LocalArchiveMember>,
    selected: Option<LocalArchiveChoice>,
) {
    if !candidates.is_empty() {
        preview.applicable &= selected.is_some();
        preview.decisions.insert(
            0,
            Decision::LocalArchive {
                candidates,
                selected,
            },
        );
    }
}

fn pack_guard(
    ctx: &Ctx,
    id: &str,
    operation: &str,
    allow_while_running: bool,
) -> LauncherResult<InstanceGuard> {
    if allow_while_running {
        InstanceGuard::for_mutation_while_running(ctx, id, operation)
    } else {
        InstanceGuard::for_mutation(ctx, id, operation)
    }
}

fn empty_update() -> LauncherError {
    LauncherError::Generic {
        code: "ERR_PACK_UPDATE_EMPTY".into(),
        message: "The new pack baseline is empty. Use remove or detach to drop a pack.".into(),
    }
}

fn no_installable_archive_files() -> LauncherError {
    LauncherError::Generic {
        code: "ERR_PACK_ARCHIVE_NO_INSTALLABLE_FILES".into(),
        message: "There is nothing in this archive Agora installs.".into(),
    }
}

fn error(message: impl Into<String>) -> LauncherError {
    LauncherError::Generic {
        code: "ERR_PACK_UPDATE".into(),
        message: message.into(),
    }
}

fn stale_review() -> LauncherError {
    LauncherError::Generic {
        code: "ERR_PACK_REVIEW_STALE".into(),
        message:
            "This pack review was already applied or its instance or archive changed. Review the operation again."
                .into(),
    }
}

#[derive(Clone)]
struct Prepared {
    stage: std::sync::Arc<ArtifactDirectory>,
    change: Change,
    archives: BTreeMap<PathBuf, String>,
    members: BTreeMap<String, PathBuf>,
    artifacts: BTreeMap<String, BTreeMap<String, PathBuf>>,
    issues: Vec<pack_planner::Issue>,
    warnings: Vec<String>,
    repeated_archive: bool,
    // Every staged catalog or tier manifest has an entry, including required-only packs.
    manifest_options: BTreeMap<String, Vec<catalog::ModOption>>,
}

struct ArtifactDirectory(PathBuf, bool);

fn is_local_member(member: &PackMember) -> bool {
    matches!(member.source.provider.as_str(), "local" | "local_file")
        || member
            .source
            .project
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
}

fn is_recipe(member: &PackMember) -> bool {
    member.revision.version_number.as_deref() == Some("recipe")
        && member
            .revision
            .version_id
            .as_deref()
            .is_some_and(|id| id.starts_with("recipe:"))
}

fn local_member(prior: Option<&PackMember>) -> PackMember {
    prior.cloned().unwrap_or_else(|| PackMember {
        member_id: uuid::Uuid::new_v4().to_string(),
        role: PackRole::Merged,
        kit: false,
        source: PackSource {
            provider: "local".into(),
            project: None,
            display_name: String::new(),
        },
        revision: PackRevision {
            version_id: None,
            version_number: None,
            archive_sha256: None,
        },
        pins: PackPins {
            minecraft: None,
            loader: None,
            loader_version: None,
        },
        adapted_to: None,
        installed_at: chrono::Utc::now().to_rfc3339(),
        baseline: Vec::new(),
    })
}

impl Drop for ArtifactDirectory {
    fn drop(&mut self) {
        if self.1 {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

impl Prepared {
    fn select_pack_mods(&mut self, choices: &ReviewChoices) -> LauncherResult<()> {
        for key in choices.pack_mods.keys() {
            if !self
                .manifest_options
                .values()
                .flatten()
                .any(|option| &option.key == key)
            {
                return Err(error(format!(
                    "No reviewed optional or recommended mod named '{key}'."
                )));
            }
        }
        for (member, entries) in self.change.incoming_mut() {
            if let Some(options) = self.manifest_options.get(&member.member_id) {
                let excluded: BTreeSet<_> = options
                    .iter()
                    .filter(|option| {
                        !choices
                            .pack_mods
                            .get(&option.key)
                            .copied()
                            .unwrap_or(option.default)
                    })
                    .map(|option| option.path.as_str())
                    .collect();
                member
                    .baseline
                    .retain(|file| !excluded.contains(file.path.as_str()));
                entries
                    .retain(|entry| !excluded.contains(pack_planner::entry_path(entry).as_str()));
            }
        }
        Ok(())
    }

    fn review_pack_mods(&self, preview: &mut Plan, choices: &ReviewChoices) {
        if !preview.already_installed {
            preview
                .decisions
                .extend(self.manifest_options.values().flatten().map(|option| {
                    Decision::PackMod {
                        key: option.key.clone(),
                        mod_id: option.mod_id.clone(),
                        default: option.default,
                        selected: choices
                            .pack_mods
                            .get(&option.key)
                            .copied()
                            .unwrap_or(option.default),
                    }
                }));
        }
    }

    fn local_archive_members(&self, state: &PackState) -> Vec<LocalArchiveMember> {
        let Change::Add { member, .. } = &self.change else {
            return Vec::new();
        };
        let name = member.source.display_name.trim().to_lowercase();
        if !is_local_member(member)
            || name.is_empty()
            || state.members.iter().any(|existing| {
                is_local_member(existing)
                    && existing.revision.archive_sha256 == member.revision.archive_sha256
            })
        {
            return Vec::new();
        }
        state
            .members
            .iter()
            .filter(|existing| {
                is_local_member(existing)
                    && existing.source.display_name.trim().to_lowercase() == name
            })
            .map(|existing| LocalArchiveMember {
                member_id: existing.member_id.clone(),
                name: existing.source.display_name.clone(),
            })
            .collect()
    }

    fn answer_local_archive(
        &mut self,
        state: &PackState,
        candidates: &[LocalArchiveMember],
        choice: &LocalArchiveChoice,
    ) -> LauncherResult<()> {
        let LocalArchiveChoice::UpdateMember(id) = choice else {
            return if candidates.is_empty() {
                Err(error(
                    "This review has no local archive question to answer.",
                ))
            } else {
                Ok(())
            };
        };
        if !candidates
            .iter()
            .any(|candidate| &candidate.member_id == id)
        {
            return Err(error(
                "Choose a member offered in the local archive review.",
            ));
        }
        let Change::Add { member, entries } = &self.change else {
            return Err(error(
                "This review has no local archive question to answer.",
            ));
        };
        let prior = lookup(state, id)?;
        let mut update = prior.clone();
        update
            .source
            .display_name
            .clone_from(&member.source.display_name);
        update.revision.clone_from(&member.revision);
        update.pins.clone_from(&member.pins);
        update.baseline.clone_from(&member.baseline);
        if let Some(path) = self.members.remove(&member.member_id) {
            self.members.insert(id.clone(), path);
        }
        self.change = Change::Update {
            member: update,
            entries: entries.clone(),
        };
        Ok(())
    }

    fn new(
        staging: PathBuf,
        operation: PackOperation,
        state: &PackState,
        instance: (&Ctx, &Path),
        runtime: &PackPins,
        fetcher: &(impl PackFileFetcher + ?Sized),
        sources: &impl catalog::Sources,
    ) -> LauncherResult<Self> {
        let mut prepared = Self {
            stage: std::sync::Arc::new(ArtifactDirectory(staging, true)),
            change: Change::Detach(String::new()),
            archives: BTreeMap::new(),
            members: BTreeMap::new(),
            artifacts: BTreeMap::new(),
            issues: Vec::new(),
            warnings: Vec::new(),
            repeated_archive: false,
            manifest_options: BTreeMap::new(),
        };
        let json_only = matches!(operation, PackOperation::AddManifest(_));
        prepared.change = match operation {
            PackOperation::Add(archive) | PackOperation::AddManifest(archive) => {
                let hash = helpers::hash_file_sha256(&archive)
                    .map_err(|e| error(format!("Cannot read {}: {e}", archive.display())))?;
                let prior = state.members.iter().find(|member| {
                    is_local_member(member)
                        && member.revision.archive_sha256.as_ref() == Some(&hash)
                });
                if let Some(prior) = prior {
                    prepared.repeated_archive = true;
                    prepared.archives.insert(archive, hash);
                    Change::Add {
                        member: prior.clone(),
                        entries: Vec::new(),
                    }
                } else {
                    let (member, entries) =
                        prepared.local(archive, None, instance, fetcher, sources, json_only)?;
                    Change::Add { member, entries }
                }
            }
            PackOperation::AddProvider(release) => {
                let prior = state.members.iter().find(|member| {
                    member.source.provider == release.provider_id
                        && member.source.project.as_ref() == Some(&release.project_id)
                });
                let (member, entries) = prepared.provider(&release, prior, fetcher)?;
                Change::Add { member, entries }
            }
            PackOperation::AddCatalog { id, selection } => {
                let prior = state.members.iter().find(|member| {
                    member.source.provider == CATALOG_PROVIDER
                        && member.source.project.as_ref() == Some(&id)
                });
                let (member, entries) =
                    prepared.catalog(&id, &selection, prior, runtime, sources)?;
                Change::Add { member, entries }
            }
            PackOperation::UpdateFromFile { member_id, archive } => {
                let prior = lookup(state, &member_id)?;
                let (member, entries) =
                    prepared.local(archive, Some(prior), instance, fetcher, sources, false)?;
                Change::Update { member, entries }
            }
            PackOperation::Update(updates) => {
                let mut changed = Vec::new();
                let mut ids = BTreeSet::new();
                for update in updates {
                    let prior = lookup(state, &update.member_id)?;
                    if !ids.insert(update.member_id) {
                        return Err(error(
                            "A pack member can only be updated once per operation.",
                        ));
                    }
                    changed.push(prepared.local(
                        update.archive,
                        Some(prior),
                        instance,
                        fetcher,
                        sources,
                        false,
                    )?);
                }
                if changed.is_empty() {
                    return Err(error("Select at least one pack member to update."));
                }
                Change::UpdateAll(changed)
            }
            PackOperation::UpdateSources(updates) => {
                let mut changed = Vec::new();
                let mut ids = BTreeSet::new();
                for update in updates {
                    let id = match &update {
                        SourceMemberUpdate::Provider(update) => &update.member_id,
                        SourceMemberUpdate::Catalog { member_id, .. } => member_id,
                    };
                    if !ids.insert(id.clone()) {
                        return Err(error(
                            "A pack member can only be updated once per operation.",
                        ));
                    }
                    match update {
                        SourceMemberUpdate::Provider(update) => {
                            let prior = lookup(state, &update.member_id)?;
                            if prior.source.provider != update.release.provider_id
                                || prior.source.project.as_ref() != Some(&update.release.project_id)
                            {
                                return Err(stale_review());
                            }
                            changed.push(prepared.provider(
                                &update.release,
                                Some(prior),
                                fetcher,
                            )?);
                        }
                        SourceMemberUpdate::Catalog { member_id, release } => {
                            let prior = lookup(state, &member_id)?;
                            let project = prior
                                .source
                                .project
                                .as_deref()
                                .filter(|_| prior.source.provider == CATALOG_PROVIDER)
                                .ok_or_else(stale_review)?;
                            let selection = match release {
                                Some(release) => CatalogSelection::Release(release),
                                None if is_recipe(prior) => CatalogSelection::Recipe,
                                None => CatalogSelection::LatestRelease,
                            };
                            changed.push(prepared.catalog(
                                project,
                                &selection,
                                Some(prior),
                                runtime,
                                sources,
                            )?);
                        }
                    }
                }
                if changed.is_empty() {
                    return Err(error("Select at least one pack member to update."));
                }
                Change::UpdateAll(changed)
            }
            PackOperation::Remove(id) => {
                if lookup(state, &id)?.role == PackRole::Base {
                    return Err(error("Detach the base pack to retain its content."));
                }
                Change::Remove(id)
            }
            PackOperation::Detach(id) => {
                lookup(state, &id)?;
                Change::Detach(id)
            }
        };
        for (member, _) in prepared.change.incoming_mut() {
            if member.baseline.is_empty() && !prepared.repeated_archive {
                return Err(
                    if state
                        .members
                        .iter()
                        .any(|prior| prior.member_id == member.member_id)
                    {
                        empty_update()
                    } else {
                        LauncherError::Generic {
                            code: "ERR_PACK_EMPTY".into(),
                            message: "This pack is empty.".into(),
                        }
                    },
                );
            }
            // Manifest and catalog adds are layers, including on pack-free instances.
            if state.members.is_empty()
                && !prepared.manifest_options.contains_key(&member.member_id)
            {
                member.role = PackRole::Base;
            }
        }
        Ok(prepared)
    }

    fn local(
        &mut self,
        archive: PathBuf,
        prior: Option<&PackMember>,
        instance: (&Ctx, &Path),
        fetcher: &(impl PackFileFetcher + ?Sized),
        sources: &impl catalog::Sources,
        json_only: bool,
    ) -> LauncherResult<(PackMember, Vec<InstalledMod>)> {
        let hash = helpers::hash_file_sha256(&archive).map_err(|e| error(e.to_string()))?;
        if json_only
            || archive
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            let path = archive
                .to_str()
                .ok_or_else(|| error("The pack path is not valid Unicode."))?;
            let bytes = crate::pack_file_import::read_agora_pack_bytes(path)?;
            if sha2_256_hex(&bytes) != hash {
                return Err(stale_review());
            }
            let target = self.stage.0.join(self.members.len().to_string());
            let document = serde_json::from_slice::<serde_json::Value>(&bytes)
                .map_err(|err| error(err.to_string()))?;
            let (member, entries) =
                if document.get("format").is_some() || document.get("instance").is_some() {
                    let (member, entries, warnings) =
                        local_manifest::stage(instance, &bytes, &target, &hash, prior)?;
                    self.members.insert(member.member_id.clone(), target);
                    self.warnings.extend(warnings);
                    (member, entries)
                } else {
                    let text = std::str::from_utf8(&bytes).map_err(|err| error(err.to_string()))?;
                    let manifest = crate::pack_install::parse_pack_manifest(text).map_err(error)?;
                    let pack = sources.manifest(manifest)?;
                    let mut member = local_member(prior);
                    if prior.is_none() {
                        member.source.provider = "local_file".into();
                    }
                    member.revision.archive_sha256 = Some(hash.clone());
                    self.stage_manifest(member, pack, sources)?
                };
            self.archives.insert(archive, hash);
            return Ok((member, entries));
        }
        let (theirs, excluded_files) = read_mrpack_contents(&archive).map_err(error)?;
        if theirs.files.is_empty() && excluded_files {
            return Err(no_installable_archive_files());
        }
        let target = self.stage.0.join(self.members.len().to_string());
        stage_pack(&archive, &target, fetcher).map_err(error)?;
        if helpers::hash_file_sha256(&archive).map_err(|e| error(e.to_string()))? != hash {
            return Err(stale_review());
        }
        self.archives.insert(archive, hash.clone());
        self.staged_mrpack(target, theirs, hash, prior)
    }

    fn catalog(
        &mut self,
        id: &str,
        selection: &CatalogSelection,
        prior: Option<&PackMember>,
        runtime: &PackPins,
        sources: &impl catalog::Sources,
    ) -> LauncherResult<(PackMember, Vec<InstalledMod>)> {
        let target = prior
            .and_then(|member| member.adapted_to.as_ref())
            .unwrap_or(runtime);
        let pack = sources.catalog(id, selection, target)?;
        let mut member = local_member(prior);
        member.source.provider = CATALOG_PROVIDER.into();
        member.source.project = Some(id.into());
        member.kit = pack.kit;
        member.revision = PackRevision {
            version_id: Some(
                pack.release
                    .clone()
                    .unwrap_or_else(|| format!("recipe:{}", chrono::Utc::now().to_rfc3339())),
            ),
            version_number: Some(pack.release.clone().unwrap_or_else(|| "recipe".into())),
            archive_sha256: None,
        };
        self.stage_manifest(member, pack, sources)
    }

    fn stage_manifest(
        &mut self,
        mut member: PackMember,
        pack: catalog::ResolvedPack,
        sources: &impl catalog::Sources,
    ) -> LauncherResult<(PackMember, Vec<InstalledMod>)> {
        let root = self.stage.0.join(self.members.len().to_string());
        let (target, entries, options) =
            catalog::stage(&root, &mut member, pack, sources, &mut self.warnings)?;
        self.members.insert(member.member_id.clone(), target);
        self.manifest_options
            .insert(member.member_id.clone(), options);
        Ok((member, entries))
    }

    fn staged_mrpack(
        &mut self,
        target: PathBuf,
        theirs: MrpackTheirs,
        hash: String,
        prior: Option<&PackMember>,
    ) -> LauncherResult<(PackMember, Vec<InstalledMod>)> {
        let inventory = crate::pack_inventory::collect_pack_inventory(&target).map_err(error)?;
        if inventory.is_empty() && !theirs.files.is_empty() {
            return Err(no_installable_archive_files());
        }
        let runtime = theirs.runtime_requirement;
        let entries = inventory
            .iter()
            .filter_map(|file| {
                let mut entry = content_type_for_logical(&file.relative_path)
                    .map(|_| pack_planner::entry_for_artifact(&file.relative_path, &file.sha256))?;
                entry.modrinth_id = theirs
                    .mod_ids
                    .get(logical_path(&file.relative_path))
                    .cloned();
                entry.source_url = theirs
                    .download_urls
                    .get(logical_path(&file.relative_path))
                    .cloned();
                entry.hash_verified = true;
                Some(entry)
            })
            .collect::<Vec<_>>();
        let baseline = inventory
            .into_iter()
            .map(|file| {
                let mut baseline = pack_state::BaselineFile::from(file);
                baseline.project = theirs.mod_ids.get(logical_path(&baseline.path)).cloned();
                baseline.provider = baseline.project.as_ref().map(|_| "modrinth".into());
                baseline
            })
            .collect();
        let mut member = local_member(prior);
        if !theirs.pack_name.trim().is_empty() {
            member.source.display_name = theirs.pack_name;
        }
        if theirs.pack_version_id.is_some() {
            member.revision.version_id = theirs.pack_version_id;
        }
        member.revision.archive_sha256 = Some(hash);
        member.pins = PackPins {
            minecraft: Some(runtime.minecraft_version),
            loader: Some(runtime.loader),
            loader_version: Some(runtime.loader_version),
        };
        member.baseline = baseline;
        self.members.insert(member.member_id.clone(), target);
        Ok((member, entries))
    }
    fn provider(
        &mut self,
        pack: &crate::import::ProviderPackImport,
        prior: Option<&PackMember>,
        fetcher: &(impl PackFileFetcher + ?Sized),
    ) -> LauncherResult<(PackMember, Vec<InstalledMod>)> {
        use crate::import::ProviderPackPlan;
        use agora_plugin_api::provider::Integrity;
        let plan = match &pack.plan {
            ProviderPackPlan::Pack(plan) => plan,
            ProviderPackPlan::Archive(archive_plan) => {
                if archive_plan.archive.hashes.integrity() == Integrity::None {
                    self.warnings.push(format!(
                        "{} from {} has no published hash.",
                        archive_plan.archive.filename, pack.provider_title
                    ));
                }
                let bytes = fetcher.fetch_launcher(&archive_plan.archive.url)?;
                crate::providers::install::verify_planned(&bytes, &archive_plan.archive)?;
                let hash = sha2_256_hex(&bytes);
                let (theirs, excluded_files) = read_mrpack_bytes(&bytes).map_err(error)?;
                if theirs.files.is_empty() && excluded_files {
                    return Err(no_installable_archive_files());
                }
                let target = self.stage.0.join(self.members.len().to_string());
                stage_pack_bytes(&bytes, &target, fetcher).map_err(error)?;
                let (mut member, entries) = self.staged_mrpack(target, theirs, hash, prior)?;
                member.source.provider.clone_from(&pack.provider_id);
                member.source.project = Some(pack.project_id.clone());
                if member.source.display_name.trim().is_empty() {
                    member.source.display_name = archive_plan
                        .name
                        .clone()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| pack.project_id.clone());
                }
                member.revision = PackRevision {
                    version_id: Some(archive_plan.version_id.clone()),
                    version_number: archive_plan.version_number.clone(),
                    archive_sha256: member.revision.archive_sha256,
                };
                return Ok((member, entries));
            }
        };
        let root = self.stage.0.join(self.members.len().to_string());
        fs::create_dir_all(&root).map_err(|e| error(e.to_string()))?;
        let result = crate::import::import_provider_pack_with(
            pack,
            plan,
            &root,
            None,
            None,
            |download, pack| fetcher.fetch_provider_pack_file(download, pack),
        )?;
        let target = root.join(result.instance_id);
        let inventory = crate::pack_inventory::collect_pack_inventory(&target).map_err(error)?;
        let downloads: BTreeMap<_, _> = plan
            .files
            .iter()
            .map(|file| (file.path.as_str(), &file.download))
            .collect();
        for download in downloads.values().copied().chain(plan.overrides.iter()) {
            if download.hashes.integrity() == Integrity::None {
                self.warnings.push(format!(
                    "{} from {} has no published hash.",
                    download.filename, pack.provider_title
                ));
            }
        }
        let mut entries = Vec::new();
        let mut baseline = Vec::new();
        for file in inventory {
            let mut file = pack_state::BaselineFile::from(file);
            if let Some(download) = downloads.get(file.path.as_str()) {
                file.project = project_id_from_url(&download.url);
                file.provider = file.project.as_ref().map(|_| "modrinth".into());
            }
            if crate::content_bridge::tracked_content_type(logical_path(&file.path)).is_some() {
                let mut entry = pack_planner::entry_for_artifact(&file.path, &file.sha256);
                entry.modrinth_id.clone_from(&file.project);
                if let Some(download) = downloads.get(file.path.as_str()) {
                    entry.source_url = Some(download.url.clone());
                    entry.hash_verified = download.hashes.integrity() != Integrity::None;
                }
                entries.push(entry);
            }
            baseline.push(file);
        }
        let member = PackMember {
            member_id: prior.map_or_else(
                || uuid::Uuid::new_v4().to_string(),
                |member| member.member_id.clone(),
            ),
            role: prior.map_or(PackRole::Merged, |member| member.role),
            kit: false,
            source: PackSource {
                provider: pack.provider_id.clone(),
                project: Some(pack.project_id.clone()),
                display_name: plan.name.clone(),
            },
            revision: PackRevision {
                version_id: Some(plan.version_id.clone()),
                version_number: plan.version_number.clone(),
                archive_sha256: None,
            },
            pins: PackPins {
                minecraft: Some(plan.minecraft_version.clone()),
                loader: Some(if plan.loader.is_empty() {
                    "vanilla".into()
                } else {
                    plan.loader.clone()
                }),
                loader_version: (!plan.loader_version.is_empty())
                    .then(|| plan.loader_version.clone()),
            },
            adapted_to: prior.and_then(|m| m.adapted_to.clone()),
            installed_at: chrono::Utc::now().to_rfc3339(),
            baseline,
        };
        self.members.insert(member.member_id.clone(), target);
        Ok((member, entries))
    }

    fn check_archives(&self) -> LauncherResult<()> {
        for (path, hash) in &self.archives {
            if helpers::hash_file_sha256(path).map_err(|_| stale_review())? != *hash {
                return Err(stale_review());
            }
        }
        Ok(())
    }

    fn source(&self, dir: &Path, source: &FileSource) -> LauncherResult<PathBuf> {
        if let FileSource::Member { member_id, path } = source {
            if let Some(artifact) = self
                .artifacts
                .get(member_id)
                .and_then(|files| files.get(path))
            {
                return Ok(artifact.clone());
            }
        }
        let (root, path) = match source {
            FileSource::Live(path) | FileSource::Displaced(path) => (dir, path),
            FileSource::Member { member_id, path } => (
                self.members
                    .get(member_id)
                    .ok_or_else(|| {
                        error(format!("No local bytes for {path} from pack {member_id}."))
                    })?
                    .as_path(),
                path,
            ),
        };
        Ok(root.join(strict(path).map_err(error)?.as_str()))
    }

    fn baseline_hash(&self, member_id: &str, path: &str) -> LauncherResult<Option<String>> {
        if let Some(artifact) = self
            .artifacts
            .get(member_id)
            .and_then(|files| files.get(path))
        {
            return file_hash(
                &self.stage.0,
                artifact
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .ok_or_else(stale_review)?,
            );
        }
        file_hash(&self.members[member_id], path)
    }
}

fn lookup<'a>(state: &'a PackState, id: &str) -> LauncherResult<&'a PackMember> {
    state
        .members
        .iter()
        .find(|member| member.member_id == id)
        .ok_or_else(|| error(format!("Unknown pack member '{id}'.")))
}

struct Capture {
    manifest: InstanceManifest,
    manifest_sha256: String,
    state: PackState,
    sidecar_sha256: Option<String>,
    inventory: BTreeMap<String, String>,
    entries: Vec<InstalledMod>,
    member_entries: BTreeMap<String, Vec<InstalledMod>>,
    metadata: BTreeMap<String, crate::health::JarDeps>,
    aliases: crate::health::AliasMap,
    alias_digest: String,
}

impl Capture {
    fn read(
        dir: &Path,
        conn: &rusqlite::Connection,
        id: &str,
        prepared: &Prepared,
        ctx: Option<&Ctx>,
    ) -> LauncherResult<Self> {
        Self::read_projected(dir, conn, id, prepared, ctx, None)
    }

    fn read_projected(
        dir: &Path,
        conn: &rusqlite::Connection,
        id: &str,
        prepared: &Prepared,
        ctx: Option<&Ctx>,
        migration: Option<&PackMigration>,
    ) -> LauncherResult<Self> {
        let manifest_sha256 =
            file_hash(dir, MANIFEST)?.ok_or_else(|| error("The instance manifest is missing."))?;
        let manifest = match migration {
            Some(migration) => migration.manifest.clone(),
            None => helpers::read_manifest(&dir.join(MANIFEST))?,
        };
        let sidecar_sha256 = file_hash(dir, pack_state::FILE_NAME)?;
        let state = pack_state::read_instance(dir, conn, id)?;
        let entries = manifest_entries(&manifest);
        let mut paths: BTreeSet<_> = state
            .members
            .iter()
            .chain(prepared.change.incoming_members())
            .flat_map(|member| member.baseline.iter().map(|file| file.path.clone()))
            .chain(
                entries
                    .iter()
                    .map(pack_planner::entry_path)
                    .filter(|path| pack_planner::is_content_path(path)),
            )
            .chain(state.layers.keys().cloned())
            .collect();
        for path in paths.clone() {
            if crate::content_bridge::tracked_content_type(logical_path(&path)).is_some() {
                paths.insert(logical_path(&path).into());
                paths.insert(format!("{}.disabled", logical_path(&path)));
            }
        }
        paths.extend(displaced_paths(dir)?);
        let mut projected = BTreeMap::new();
        if let Some(migration) = migration {
            for (path, source) in migration
                .paths
                .iter()
                .filter(|(_, source)| source.is_none())
                .chain(
                    migration
                        .paths
                        .iter()
                        .filter(|(_, source)| source.is_some()),
                )
            {
                paths.insert(path.clone());
                projected.insert(agora_game_api::game::fold_path_case(path), (path, source));
            }
        }
        let mut inventory = BTreeMap::new();
        let mut directory_names = BTreeMap::new();
        let mut metadata = BTreeMap::new();
        for requested in paths {
            let (path, source, hash) =
                match projected.get(&agora_game_api::game::fold_path_case(&requested)) {
                    Some((path, Some(artifact))) => (
                        (*path).clone(),
                        artifact.clone(),
                        Some(
                            helpers::hash_file_sha256(artifact)
                                .map_err(|err| error(err.to_string()))?,
                        ),
                    ),
                    Some((_, None)) => continue,
                    None => {
                        let Some(path) = installed_spelling(dir, &requested, &mut directory_names)?
                        else {
                            continue;
                        };
                        let hash = file_hash(dir, &path)?;
                        let source = dir.join(&path);
                        (path, source, hash)
                    }
                };
            if inventory.contains_key(&path) {
                continue;
            }
            if let Some(hash) = hash {
                let folded = fold_path_case(&path);
                let parse = folded.starts_with("mods/") || folded.starts_with(".agora-displaced/");
                if parse {
                    metadata.insert(
                        hash.clone(),
                        crate::jar_metadata::parse_jar_metadata_for_loader_at_mc(
                            &source,
                            &manifest.loader,
                            &manifest.minecraft_version,
                        ),
                    );
                }
                inventory.insert(path, hash);
            }
        }
        let mut member_entries = BTreeMap::new();
        for (member, entries) in prepared
            .change
            .incoming()
            .into_iter()
            .filter(|_| !prepared.repeated_archive)
        {
            for file in &member.baseline {
                if prepared
                    .baseline_hash(&member.member_id, &file.path)?
                    .as_deref()
                    != Some(&file.sha256)
                {
                    return Err(stale_review());
                }
            }
            let mut entries = entries.to_vec();
            for entry in entries
                .iter_mut()
                .filter(|entry| entry.content_type == "mod")
            {
                let path = pack_planner::entry_path(entry);
                let artifact = prepared.source(
                    dir,
                    &FileSource::Member {
                        member_id: member.member_id.clone(),
                        path,
                    },
                )?;
                let jar = crate::jar_metadata::parse_jar_metadata_for_loader_at_mc(
                    &artifact,
                    &manifest.loader,
                    &manifest.minecraft_version,
                );
                entry.mod_jar_id.clone_from(&jar.mod_jar_id);
                entry.provided_mod_ids = jar
                    .provided_mods
                    .iter()
                    .map(|provided| provided.mod_id.clone())
                    .collect();
                entry.depends_on.clone_from(&jar.depends_on);
                entry.optional_deps.clone_from(&jar.optional_deps);
                entry.incompatible_deps.clone_from(&jar.incompatible_deps);
                entry.java_packages.clone_from(&jar.java_packages);
                metadata.insert(entry.sha256.clone(), jar);
            }
            member_entries.insert(member.member_id.clone(), entries);
        }
        let mut alias_pairs = ctx
            .map(|ctx| crate::health::pack_aliases(&ctx.paths.registry_db()))
            .unwrap_or_default();
        alias_pairs.sort();
        let alias_digest =
            sha2_256_hex(&serde_json::to_vec(&alias_pairs).map_err(|e| error(e.to_string()))?);
        let aliases = crate::health::AliasMap::from_pairs(&alias_pairs);
        Ok(Self {
            manifest,
            manifest_sha256,
            state,
            sidecar_sha256,
            inventory,
            entries,
            member_entries,
            metadata,
            aliases,
            alias_digest,
        })
    }

    fn fingerprint(&self) -> LauncherResult<Fingerprint> {
        Ok(Fingerprint {
            manifest_sha256: self.manifest_sha256.clone(),
            pack_state_sha256: Fingerprint::hash_pack_state(&self.state)
                .map_err(|e| error(e.to_string()))?,
            pack_state_file_sha256: self.sidecar_sha256.clone(),
            paths: self
                .inventory
                .iter()
                .map(|(path, hash)| (path.clone(), Some(hash.clone())))
                .collect(),
        })
    }

    fn plan(&self, prepared: &Prepared, choices: &ReviewChoices) -> LauncherResult<Plan> {
        let runtime = runtime_pins(&self.manifest);
        let mut change = prepared.change.clone();
        for (member, entries) in change.incoming_mut() {
            if let Some(parsed) = self.member_entries.get(&member.member_id) {
                if entries.len() == parsed.len() {
                    entries.clone_from(parsed);
                } else {
                    let included: BTreeSet<_> = member
                        .baseline
                        .iter()
                        .map(|file| file.path.as_str())
                        .collect();
                    *entries = parsed
                        .iter()
                        .filter(|entry| included.contains(pack_planner::entry_path(entry).as_str()))
                        .cloned()
                        .collect();
                }
            }
        }
        if matches!(change, Change::UpdateAll(_))
            && change.incoming().into_iter().all(|(member, _)| {
                self.state.members.iter().any(|existing| {
                    existing.member_id == member.member_id
                        && !is_recipe(existing)
                        && existing.revision == member.revision
                        && (member.revision.version_id.is_some()
                            || member.revision.archive_sha256.is_some()
                            || existing.baseline == member.baseline)
                })
            })
        {
            return Ok(Plan {
                entries: self.entries.clone(),
                pack_state: self.state.clone(),
                files: self
                    .inventory
                    .iter()
                    .map(|(path, sha256)| {
                        (
                            path.clone(),
                            pack_planner::DesiredFile {
                                sha256: sha256.clone(),
                                source: FileSource::Live(path.clone()),
                            },
                        )
                    })
                    .collect(),
                displace: BTreeMap::new(),
                decisions: Vec::new(),
                issues: Vec::new(),
                fingerprint: self.fingerprint()?,
                already_installed: true,
                broken: false,
                applicable: true,
                changes: Vec::new(),
            });
        }
        let mut plan = pack_planner::plan_pack_change(
            CurrentState {
                entries: &self.entries,
                inventory: &self.inventory,
                pack_state: &self.state,
                member_entries: &BTreeMap::new(),
                jar_metadata: &self.metadata,
                aliases: &self.aliases,
                runtime: &runtime,
                manifest_sha256: &self.manifest_sha256,
                pack_state_file_sha256: self.sidecar_sha256.as_deref(),
            },
            change,
            choices,
        )
        .map_err(error)?;
        if !plan.already_installed {
            plan.issues.extend(prepared.issues.iter().cloned());
            for member in prepared.change.incoming_members() {
                if member.baseline.is_empty() {
                    plan.issues.push(pack_planner::Issue::NothingSelected {
                        pack_name: member.source.display_name.clone(),
                    });
                    plan.applicable = false;
                }
            }
        }
        if self.sidecar_sha256.is_none()
            && self.state == PackState::default()
            && plan.pack_state.base().is_none()
        {
            plan.pack_state.remove_when_empty = true;
        }
        for (path, file) in &mut plan.files {
            if let FileSource::Member { member_id, .. } = &file.source {
                if !prepared.members.contains_key(member_id) {
                    if let Some((source, _)) = self
                        .inventory
                        .iter()
                        .find(|(_, hash)| *hash == &file.sha256)
                    {
                        file.source = FileSource::Live(source.clone());
                    } else {
                        plan.issues.push(pack_planner::Issue::MissingBytes {
                            path: path.clone(),
                            sha256: file.sha256.clone(),
                        });
                        plan.applicable = false;
                    }
                }
            }
        }
        Ok(plan)
    }
}

fn runtime_pins(manifest: &InstanceManifest) -> PackPins {
    PackPins {
        minecraft: Some(manifest.minecraft_version.clone()),
        loader: Some(manifest.loader.clone()),
        loader_version: Some(manifest.loader_version.clone()),
    }
}

type DirectoryNames = BTreeMap<PathBuf, BTreeMap<String, Option<String>>>;

/// Resolve only the requested paths, retaining the actual spelling on disk.
fn installed_spelling(
    root: &Path,
    relative: &str,
    directories: &mut DirectoryNames,
) -> LauncherResult<Option<String>> {
    use agora_game_api::game::fold_path_case;
    let relative = strict(relative).map_err(error)?;
    let mut dir = root.to_owned();
    let mut spelling = Vec::new();
    for part in relative.as_str().split('/') {
        let names = match directories.entry(dir.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                if helpers::unsafe_filesystem_entry(&dir) {
                    return Err(error(format!(
                        "Cannot read pack paths through {}.",
                        dir.display()
                    )));
                }
                let entries = fs::read_dir(&dir)
                    .map_err(|e| error(format!("Cannot list {}: {e}", dir.display())))?;
                let mut names = BTreeMap::new();
                for child in entries {
                    let child = child.map_err(|e| error(e.to_string()))?;
                    if let Ok(name) = child.file_name().into_string() {
                        names
                            .entry(fold_path_case(&name))
                            .and_modify(|saved| *saved = None)
                            .or_insert(Some(name));
                    }
                }
                entry.insert(names)
            }
        };
        let name = match names.get(&fold_path_case(part)) {
            Some(Some(name)) => name,
            Some(None) => {
                return Err(error(format!(
                    "Several files match {} by case.",
                    relative.as_str()
                )))
            }
            None => return Ok(None),
        };
        dir.push(name);
        spelling.push(name.clone());
    }
    Ok(Some(spelling.join("/")))
}

fn manifest_entries(manifest: &InstanceManifest) -> Vec<InstalledMod> {
    [
        ("mod", &manifest.mods),
        ("resourcepack", &manifest.resourcepacks),
        ("shader", &manifest.shaders),
        ("datapack", &manifest.datapacks),
    ]
    .into_iter()
    .flat_map(|(kind, entries)| {
        entries.iter().cloned().map(move |mut entry| {
            entry.content_type = kind.into();
            entry
        })
    })
    .collect()
}

fn file_hash(root: &Path, relative: &str) -> LauncherResult<Option<String>> {
    let relative = strict(relative).map_err(error)?;
    let mut path = root.to_path_buf();
    let mut parts = relative.as_str().split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(error(format!("Cannot inspect {}: {e}", path.display()))),
        };
        if helpers::unsafe_filesystem_entry(&path)
            || (parts.peek().is_some() && !metadata.is_dir())
            || (parts.peek().is_none() && !metadata.is_file())
        {
            return Err(error(format!(
                "Unexpected file type at {}.",
                path.display()
            )));
        }
    }
    helpers::hash_file_sha256(&path)
        .map(Some)
        .map_err(|e| error(format!("Cannot hash {}: {e}", path.display())))
}

fn displaced_paths(dir: &Path) -> LauncherResult<Vec<String>> {
    let root = dir.join(pack_state::DISPLACED_DIR);
    match fs::symlink_metadata(&root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Ok(meta) if meta.is_dir() && !helpers::unsafe_filesystem_entry(&root) => {}
        _ => {
            return Err(error(format!(
                "Cannot read displaced pack files at {}.",
                root.display()
            )))
        }
    }
    fs::read_dir(&root)
        .map_err(|e| error(e.to_string()))?
        .map(|entry| {
            let entry = entry.map_err(|e| error(e.to_string()))?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| error("Invalid displaced filename."))?;
            Ok(
                (name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
                    .then(|| format!("{}/{name}", pack_state::DISPLACED_DIR)),
            )
        })
        .filter_map(|entry| entry.transpose())
        .collect()
}

struct ChangeFailure {
    error: LauncherError,
    snapshot_id: Option<String>,
    state: NotApplied,
}

impl From<LauncherError> for ChangeFailure {
    fn from(error: LauncherError) -> Self {
        Self {
            error,
            snapshot_id: None,
            state: NotApplied::Unchanged,
        }
    }
}

impl From<ChangeFailure> for MergeFailed {
    fn from(failure: ChangeFailure) -> Self {
        let mut message = failure.error.to_string();
        if let Some(id) = &failure.snapshot_id {
            message.push_str(&format!(" The undo snapshot is {id}."));
        }
        Self {
            message,
            rolled_back: failure.state != NotApplied::RecoveryPending,
            snapshot_id: failure.snapshot_id,
        }
    }
}

enum MergeMode<'a> {
    /// The context, and the player's answer for this change's undo snapshot (`None` follows the
    /// setting).
    Ordinary(Option<&'a Ctx>, Option<bool>),
    AfterMigration {
        ctx: &'a Ctx,
        parent: &'a SnapshotParent,
        fail_receipt: bool,
    },
}

fn apply_desired(
    mode: MergeMode<'_>,
    guard: &InstanceGuard,
    conn: &mut rusqlite::Connection,
    dir: &Path,
    current: &Capture,
    prepared: &Prepared,
    plan: Plan,
) -> Result<PackApplyOutcome, ChangeFailure> {
    if !plan.applicable {
        return Err(error(format!("The pack change needs review: {:?}", plan.issues)).into());
    }
    if plan.already_installed {
        return Ok(PackApplyOutcome {
            snapshot_id: None,
            kept_aside: Vec::new(),
            cleanup_pending: false,
        });
    }
    let (ctx, snapshot_choice, parent, fail_receipt) = match mode {
        MergeMode::Ordinary(ctx, choice) => (ctx, choice, None, false),
        MergeMode::AfterMigration {
            ctx,
            parent,
            fail_receipt,
        } => (Some(ctx), None, Some(parent), fail_receipt),
    };
    let mut desired = plan.files;
    let displaced_prefix = format!("{}/", pack_state::DISPLACED_DIR);
    let referenced: BTreeSet<_> = plan
        .pack_state
        .displaced_hashes()
        .chain(
            plan.pack_state
                .members
                .iter()
                .flat_map(|member| member.baseline.iter().map(|file| file.sha256.as_str())),
        )
        .map(str::to_ascii_lowercase)
        .collect();
    desired.retain(|path, _| {
        path.strip_prefix(&displaced_prefix)
            .is_none_or(|hash| referenced.contains(&hash.to_ascii_lowercase()))
    });
    for (hash, source) in plan.displace {
        if referenced.contains(&hash) {
            desired.insert(
                format!("{displaced_prefix}{hash}"),
                pack_planner::DesiredFile {
                    sha256: hash,
                    source,
                },
            );
        }
    }
    let removals: Vec<_> = current
        .inventory
        .keys()
        .filter(|path| !desired.contains_key(*path))
        .collect();
    let writes: Vec<_> = desired
        .iter()
        .filter(|(path, file)| current.inventory.get(*path) != Some(&file.sha256))
        .collect();
    let snapshot = if parent.is_some() {
        None
    } else {
        take_undo_snapshot(
            ctx,
            snapshot_choice,
            dir,
            removals
                .iter()
                .map(|p| p.as_str())
                .chain(writes.iter().map(|(p, _)| p.as_str())),
        )?
    };
    let report = (|| -> Result<_, ChangeFailure> {
        let mut stage = Stage::begin_with_receipts(guard, dir, conn)?;
        if ctx.is_some() {
            crate::content_bridge::ensure_folder_can_delete_children(dir, stage.dir())?;
        }
        for (path, hash) in plan.fingerprint.paths {
            stage.require_reviewed(&strict(&path).map_err(error)?, hash);
        }
        for (path, hash) in [
            (MANIFEST, Some(current.manifest_sha256.clone())),
            (pack_state::FILE_NAME, current.sidecar_sha256.clone()),
        ] {
            stage.require_reviewed(&strict(path).map_err(error)?, hash);
        }
        let mut manifest = current.manifest.clone();
        manifest.mods.clear();
        manifest.resourcepacks.clear();
        manifest.shaders.clear();
        manifest.datapacks.clear();
        let mut entries = plan.entries;
        let order: BTreeMap<_, _> = current
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (pack_planner::entry_path(entry), index))
            .collect();
        entries.sort_by_key(|entry| {
            order
                .get(&pack_planner::entry_path(entry))
                .copied()
                .unwrap_or(usize::MAX)
        });
        let personal_copies: BTreeSet<_> = entries
            .iter()
            .filter(|entry| !entry.pack_managed && entry.object_sha256.is_none())
            .map(pack_planner::entry_path)
            .collect();
        for entry in entries {
            let kind = entry.content_type.clone();
            push_pack_entry(&mut manifest, &kind, entry);
        }
        mirror_base(&mut manifest, &plan.pack_state);
        for path in removals {
            stage_remove(
                dir,
                &mut stage,
                path,
                current.inventory.get(path).map(String::as_str),
            )
            .map_err(error)?;
        }
        for (path, file) in writes {
            let relative = strict(path).map_err(error)?;
            let expect = current
                .inventory
                .get(path)
                .cloned()
                .map_or(Expect::Absent, Expect::Agora);
            let source = prepared.source(dir, &file.source)?;
            let bytes = fs::read(&source)
                .map_err(|e| error(format!("Cannot read {}: {e}", source.display())))?;
            if sha2_256_hex(&bytes) != file.sha256 {
                return Err(stale_review().into());
            }
            let restores_personal_copy =
                matches!(&file.source, FileSource::Displaced(_)) && personal_copies.contains(path);
            if ctx.is_some()
                && !restores_personal_copy
                && crate::content_bridge::tracked_content_type(logical_path(path)).is_some()
            {
                let stored = stage_replace(
                    ctx,
                    dir,
                    &mut stage,
                    &source,
                    path,
                    current.inventory.contains_key(path),
                    current.inventory.get(path).map(String::as_str),
                )
                .map_err(error)?;
                if let Some((path, stored)) = stored {
                    if stored.sha256 != file.sha256 {
                        return Err(stale_review().into());
                    }
                    stamp_stored_file(&mut manifest, &path, &stored);
                }
            } else {
                stage.write(&relative, &bytes, expect)?;
            }
        }
        let mut state = plan.pack_state;
        if state.remove_when_empty {
            state.remove_when_empty = false;
            if state == PackState::default() {
                if let Some(hash) = &current.sidecar_sha256 {
                    stage.remove(
                        &strict(pack_state::FILE_NAME).map_err(error)?,
                        Expect::Agora(hash.clone()),
                    )?;
                }
            } else {
                state.remove_when_empty = true;
                pack_state::stage_write(&mut stage, dir, &state)?;
            }
        } else {
            pack_state::stage_write(&mut stage, dir, &state)?;
        }
        stage.write_manifest(&manifest)?;
        if let Some(parent) = parent {
            parent.stage_finish(&mut stage)?;
        }
        commit_stage(stage, dir, conn, || {
            if fail_receipt {
                Err(error("Injected pack merge commit failure."))
            } else {
                Ok(())
            }
        })
        .map_err(|failure| ChangeFailure {
            error: failure.error,
            state: failure.state,
            snapshot_id: None,
        })
    })()
    .map_err(|mut failure| {
        failure.snapshot_id.clone_from(&snapshot);
        failure
    })?;
    Ok(PackApplyOutcome {
        snapshot_id: snapshot,
        kept_aside: report
            .kept_aside
            .into_iter()
            .map(|file| file.kept_at)
            .collect(),
        cleanup_pending: report.cleanup_pending,
    })
}

fn mirror_base(manifest: &mut InstanceManifest, state: &PackState) {
    let Some(base) = state.base() else {
        manifest.pack_origin = None;
        return;
    };
    let origin = manifest.pack_origin.get_or_insert_with(|| PackOrigin {
        platform: match base.source.provider.as_str() {
            "local" | "modrinth" => PackPlatform::Modrinth,
            "local_file" => PackPlatform::LocalFile,
            _ => PackPlatform::Provider,
        },
        pack_name: String::new(),
        project_id: None,
        version_id: None,
        version_number: None,
        origin_url: None,
        pack_content_hash: None,
        pack_minecraft_version: None,
        pack_loader: None,
        pack_loader_version: None,
        launcher_kind: None,
        installation_key: None,
        source_key: (!is_local_member(base) && base.source.provider != "modrinth")
            .then(|| base.source.provider.clone()),
        cloned_from: None,
        installed_at: String::new(),
    });
    origin.pack_name.clone_from(&base.source.display_name);
    origin.project_id.clone_from(&base.source.project);
    origin.version_id.clone_from(&base.revision.version_id);
    origin
        .version_number
        .clone_from(&base.revision.version_number);
    origin.pack_content_hash = Some(crate::pack_inventory::pack_content_hash(&base.inventory()));
    origin
        .pack_minecraft_version
        .clone_from(&base.pins.minecraft);
    origin.pack_loader.clone_from(&base.pins.loader);
    origin
        .pack_loader_version
        .clone_from(&base.pins.loader_version);
    origin.installed_at.clone_from(&base.installed_at);
}

/// The older adapters review the offline three-way DTO. Translate their answers
/// to M2 choices after obtaining the byte-verified incoming inventory.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_legacy_base(
    guard: &InstanceGuard,
    ctx: Option<&Ctx>,
    conn: &mut rusqlite::Connection,
    instance_id: &str,
    dir: &Path,
    staged: &Path,
    theirs: MrpackTheirs,
    archive_hash: String,
    legacy: &PackMergePlan,
    resolutions: &BTreeMap<String, ConflictResolution>,
    legacy_manifest: &InstanceManifest,
) -> Result<PackApplyOutcome, MergeFailed> {
    (|| -> Result<_, ChangeFailure> {
    let state = pack_state::read_instance(dir, conn, instance_id)?;
    let mut prepared = Prepared {
        stage: std::sync::Arc::new(ArtifactDirectory(staged.to_owned(), false)),
        change: Change::Detach(String::new()),
        archives: BTreeMap::new(),
        members: BTreeMap::new(),
        artifacts: BTreeMap::new(),
        issues: Vec::new(),
        warnings: Vec::new(),
        repeated_archive: false,
        manifest_options: BTreeMap::new(),
    };
    let (mut member, entries) =
        prepared.staged_mrpack(staged.to_owned(), theirs, archive_hash, state.base())?;
    if member.baseline.is_empty() {
        return Err(empty_update().into());
    }
    member.role = PackRole::Base;
    prepared.change = if state.base().is_some() {
        Change::Update { member, entries }
    } else {
        Change::Add { member, entries }
    };
    let current = Capture::read(dir, conn, instance_id, &prepared, ctx)?;
        let legacy_single = state.members.iter().all(|member| member.role == PackRole::Base);
        let mut choices = ReviewChoices {
            apply_anyway: legacy_single,
        ..Default::default()
    };
    let initial = current.plan(&prepared, &choices)?;
        if legacy_single {
        // The legacy entry point did not ask the look-alike question. Preserve
        // its distinct project or hash identities.
        choices
            .same_mod
            .extend(initial.decisions.iter().filter_map(|decision| {
                if let pack_planner::Decision::SameMod { first, second, .. } = decision {
                    Some(pack_state::SameModAnswer {
                        first: first.clone(),
                        second: second.clone(),
                        same: false,
                    })
                } else {
                    None
                }
            }));
    }
    for conflict in &legacy.conflicts {
        let same_path = |path: &str| {
            agora_game_api::game::fold_path_case(path)
                == agora_game_api::game::fold_path_case(&conflict.logical_path)
        };
        let take = resolutions.get(&conflict.key) == Some(&ConflictResolution::TakeTheirs);
        let selected = if take {
            let path = conflict.theirs_path.as_ref().ok_or_else(|| {
                error(format!(
                "Cannot take the new pack's bytes for '{}': that release does not ship the file.",
                conflict.key
            ))
            })?;
            Some(hash_staged_file(staged, path).map_err(error)?)
        } else {
            conflict.ours_sha.clone()
        };
        for decision in &initial.decisions {
            match decision {
                pack_planner::Decision::File { path, options, .. } if same_path(path) && options.contains(&selected) => {
                    choices.files.insert(path.clone(), selected.clone());
                }
                pack_planner::Decision::PathCollision { path, .. } if same_path(path) => {
                    choices.files.insert(path.clone(), selected.clone());
                }
                pack_planner::Decision::Version { identity, options, .. }
                    if options.contains(&selected) && (conflict.mod_id.as_ref().is_some_and(|id| {
                        matches!(identity, pack_state::ContentIdentity::ProviderProject { project, .. } if project == id)
                    }) || options.iter().flatten().any(|hash| conflict.ours_sha.as_ref() == Some(hash) || selected.as_ref() == Some(hash))) => {
                    choices.versions.insert(identity.clone(), selected.clone());
                }
                _ => {}
            }
        }
    }
        let mut plan = current.plan(&prepared, &choices)?;
        if legacy_single {
            let entries: BTreeMap<_, _> = manifest_entries(legacy_manifest)
                .into_iter()
                .map(|entry| (pack_planner::entry_path(&entry), entry))
                .collect();
            for entry in &mut plan.entries {
                if let Some(legacy) = entries.get(&pack_planner::entry_path(entry))
                    .filter(|legacy| legacy.sha256 == entry.sha256)
                {
                    let managed = entry.pack_managed;
                    entry.clone_from(legacy);
                    entry.pack_managed = managed;
                }
            }
        }
    apply_desired(MergeMode::Ordinary(ctx, None), guard, conn, dir, &current, &prepared, plan)
    })().map_err(MergeFailed::from)
}

/// `choice` is the player's answer for this one change; `None` follows the setting.
pub(super) fn take_undo_snapshot<'a>(
    ctx: Option<&Ctx>,
    choice: Option<bool>,
    dir: &Path,
    paths: impl Iterator<Item = &'a str>,
) -> LauncherResult<Option<String>> {
    let wanted = match (choice, ctx) {
        (Some(choice), _) => choice,
        (None, Some(ctx)) => ctx.get_bool_setting(SNAPSHOT_SETTING, true)?,
        (None, None) => true,
    };
    if !wanted {
        return Ok(None);
    }
    let scope =
        snapshot::recovery_scope_for_writes(crate::snapshot_scope::tracked_entries(), paths)
            .map_err(error)?;
    let refs = scope.iter().map(String::as_str).collect::<Vec<_>>();
    snapshot::create_snapshot_scoped(dir, Some("pack-merge"), &refs)
        .map(|snapshot| Some(snapshot.id))
        .map_err(error)
}

pub(super) fn commit_stage(
    stage: Stage<'_>,
    dir: &Path,
    conn: &mut rusqlite::Connection,
    before_receipt: impl FnOnce() -> LauncherResult<()>,
) -> Result<super::staged_apply::ApplyReport, super::staged_apply::ApplyError> {
    #[cfg(test)]
    let stage = {
        let mut stage = stage;
        if let Some(boundary) = PACK_UPDATE_TEST_CRASH.with(|slot| slot.take()) {
            stage.crash_at(boundary);
        }
        stage
    };
    let report = stage.commit_with_receipt(conn, |_| before_receipt())?;
    let _ = snapshot::mark_instance_mutated(dir);
    Ok(report)
}
