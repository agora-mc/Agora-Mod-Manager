use super::*;
use crate::migration_report::{LiveModrinthChecker, ModrinthChecker, NoopSuccessorLookup};
use crate::pack_adapt::{adapt_pack, AdaptOutcome};
use crate::pack_planner::{Decision, Issue, PackPinMismatch, PinMismatchChoice};
use crate::version_migration::{
    self, ArtifactFetcher, ExactMigrationTarget, HttpArtifactFetcher, LiveLoaderProvisioner,
    LoaderProvisioner, PackMigration,
};
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct Services {
    pub checker: Arc<dyn ModrinthChecker>,
    pub provisioner: Arc<dyn LoaderProvisioner>,
    pub fetcher: Arc<dyn ArtifactFetcher>,
}

impl Services {
    pub fn live(ctx: &Ctx) -> Self {
        Self {
            checker: Arc::new(LiveModrinthChecker::new(ctx.clone())),
            provisioner: Arc::new(LiveLoaderProvisioner::new(
                crate::loader_service::LoaderService::new(ctx.clone()),
            )),
            fetcher: Arc::new(HttpArtifactFetcher),
        }
    }
}

#[derive(Clone)]
pub(super) struct Question {
    members: Vec<PackPinMismatch>,
    instance: PackPins,
    target: Result<ExactMigrationTarget, String>,
}

impl Question {
    pub fn new(prepared: &Prepared, instance: PackPins) -> Option<Self> {
        let members: Vec<_> = prepared
            .change
            .incoming_members()
            .filter(|member| {
                member.adapted_to.is_none()
                    && pack_planner::unmet_pins(&member.pins, &instance)
                        .next()
                        .is_some()
            })
            .map(|member| PackPinMismatch {
                member_id: member.member_id.clone(),
                name: member.source.display_name.clone(),
                pins: member.pins.clone(),
            })
            .collect();
        let first = members.first()?;
        let target = exact_target(&first.pins, &instance, &prepared.change);
        Some(Self {
            members,
            instance,
            target,
        })
    }

    pub fn issue_review(&self, plan: &mut Plan, selected: Option<PinMismatchChoice>) {
        if let Err(reason) = &self.target {
            plan.issues.push(Issue::MigrationUnavailable {
                reason: reason.clone(),
            });
        }
        plan.decisions.push(Decision::PackPinMismatch {
            members: self.members.clone(),
            instance: self.instance.clone(),
            migrate_unavailable: self.target.as_ref().err().cloned(),
            selected,
        });
        plan.applicable &= selected.is_some();
    }

    pub fn needs_adaptation(&self, member: &PackMember) -> bool {
        self.members
            .iter()
            .any(|mismatch| mismatch.member_id == member.member_id)
    }

    pub async fn migrate(
        &self,
        ctx: &Ctx,
        current: &Capture,
        prepared: &Prepared,
        services: &Services,
    ) -> LauncherResult<PackMigration> {
        let target = self
            .target
            .as_ref()
            .map_err(|error| super::error(error.clone()))?;
        let plan = version_migration::plan_exact_migration(
            ctx,
            &current.manifest.instance_id,
            target,
            services.checker.as_ref(),
            &NoopSuccessorLookup,
        )
        .await
        .map_err(|rejection| {
            error(
                rejection
                    .reasons
                    .iter()
                    .map(|reason| reason.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        })?;
        PackMigration::prepare(
            ctx,
            plan,
            &current.manifest,
            &prepared.stage.0,
            services.fetcher.as_ref(),
        )
        .await
    }
}

fn exact_target(
    pins: &PackPins,
    instance: &PackPins,
    change: &Change,
) -> Result<ExactMigrationTarget, String> {
    let instance_loader = instance.loader.as_deref().unwrap_or_default();
    let loader = pins.loader.as_deref().unwrap_or(instance_loader);
    if change.incoming_members().any(|member| {
        member
            .adapted_to
            .as_ref()
            .unwrap_or(&member.pins)
            .loader
            .as_deref()
            .is_some_and(|loader| !version_migration::loaders_match(instance_loader, loader))
    }) {
        return Err("Exact migration cannot change the loader family.".into());
    }
    let minecraft = pins
        .minecraft
        .clone()
        .or_else(|| instance.minecraft.clone())
        .unwrap_or_default();
    let loader_version = if version_migration::loaders_match(loader, "vanilla") {
        String::new()
    } else {
        pins.loader_version
            .clone()
            .filter(|build| !build.is_empty())
            .ok_or("The pack does not pin an exact loader build.")?
    };
    let target = PackPins {
        minecraft: Some(minecraft.clone()),
        loader: Some(loader.into()),
        loader_version: Some(loader_version.clone()),
    };
    if change.incoming_members().any(|member| {
        pack_planner::unmet_pins(member.adapted_to.as_ref().unwrap_or(&member.pins), &target)
            .next()
            .is_some()
    }) {
        return Err("One exact migration cannot satisfy all incoming pack pins.".into());
    }
    Ok(ExactMigrationTarget {
        minecraft,
        loader: loader.into(),
        loader_version,
    })
}

pub(super) async fn adapt(
    prepared: &mut Prepared,
    runtime: &PackPins,
    question: Option<&Question>,
    services: &Services,
) -> LauncherResult<()> {
    for (member, entries) in prepared.change.incoming_mut() {
        let target = match &member.adapted_to {
            Some(pins) => pins,
            None if question.is_some_and(|question| question.needs_adaptation(member)) => runtime,
            None => continue,
        };
        let report = adapt_pack(entries, &member.pins, target, services.checker.as_ref()).await;
        member.adapted_to = Some(report.adapted_to);
        prepared.warnings.extend(report.warnings);
        let original: BTreeMap<_, _> = std::mem::take(&mut member.baseline)
            .into_iter()
            .map(|file| (file.path.clone(), file))
            .collect();
        let mut baseline = BTreeMap::new();
        for file in original.values() {
            if !is_adaptable_mod(&file.path) {
                prepared.adaptation_issues.push(Issue::AdaptationUnknown {
                    member_id: member.member_id.clone(),
                    path: file.path.clone(),
                    reason: "This pack file can't be checked for compatibility.".into(),
                });
                baseline.insert(file.path.clone(), file.clone());
            }
        }
        entries.clear();
        for result in report.entries {
            let mut entry = result.original;
            let path = pack_planner::entry_path(&entry);
            if entry.content_type != "mod" {
                entries.push(entry);
                continue;
            }
            let reason = result
                .reason
                .unwrap_or_else(|| "Compatibility could not be checked.".into());
            match (result.outcome, result.target) {
                (AdaptOutcome::Unavailable, _) => {
                    prepared
                        .adaptation_issues
                        .push(Issue::AdaptationUnavailable {
                            member_id: member.member_id.clone(),
                            path,
                            reason,
                        });
                    continue;
                }
                (AdaptOutcome::Adapted, Some(target))
                    if result.has_verifiable_hash == Some(true) =>
                {
                    let mut file = original.get(&path).cloned().ok_or_else(stale_review)?;
                    let artifact = prepared
                        .stage
                        .0
                        .join(format!("{}.jar", uuid::Uuid::new_v4()));
                    let bytes = version_migration::fetch_review_artifact(
                        services.fetcher.as_ref(),
                        &target,
                        &artifact,
                    )
                    .await?;
                    entry.filename = target.filename;
                    entry.sha256 = sha2_256_hex(&bytes);
                    entry.hash_verified = true;
                    entry.source_url = Some(target.download_url);
                    entry.version = Some(target.version_number);
                    entry.modrinth_id = result.project_id;
                    file.path = pack_planner::entry_path(&entry);
                    file.sha256.clone_from(&entry.sha256);
                    file.size = bytes.len() as u64;
                    file.version_id = Some(target.version_id.clone());
                    file.project.clone_from(&entry.modrinth_id);
                    file.provider = entry.modrinth_id.as_ref().map(|_| "modrinth".into());
                    entry.provider = entry.modrinth_id.clone().map(|project_id| {
                        crate::pack_inventory::ProviderOrigin {
                            provider_id: "modrinth".into(),
                            project_id,
                            version_id: target.version_id,
                        }
                    });
                    prepared
                        .artifacts
                        .entry(member.member_id.clone())
                        .or_default()
                        .insert(file.path.clone(), artifact);
                    insert_mod(&mut baseline, file)?;
                    entries.push(entry);
                    continue;
                }
                (AdaptOutcome::Unchanged, _) => {}
                _ => prepared.adaptation_issues.push(Issue::AdaptationUnknown {
                    member_id: member.member_id.clone(),
                    path,
                    reason,
                }),
            }
            insert_mod(
                &mut baseline,
                original
                    .get(&pack_planner::entry_path(&entry))
                    .cloned()
                    .ok_or_else(stale_review)?,
            )?;
            entries.push(entry);
        }
        member.baseline = baseline.into_values().collect();
    }
    Ok(())
}

fn insert_mod(
    baseline: &mut BTreeMap<String, pack_state::BaselineFile>,
    file: pack_state::BaselineFile,
) -> LauncherResult<()> {
    let path = file.path.clone();
    if baseline.keys().any(|present| {
        agora_game_api::game::fold_path_case(present) == agora_game_api::game::fold_path_case(&path)
    }) {
        return Err(error(format!(
            "Adapted builds share the pack path '{path}'."
        )));
    }
    baseline.insert(path, file);
    Ok(())
}

fn is_adaptable_mod(path: &str) -> bool {
    crate::content_bridge::tracked_content_type(logical_path(path)) == Some("mod")
}

pub(super) fn migration_issues(
    plan: &mut Plan,
    migration: &PackMigration,
    choices: &ReviewChoices,
) {
    if migration.plan.blockers.is_empty() {
        return;
    }
    plan.issues.extend(
        migration
            .plan
            .blockers
            .iter()
            .map(|blocker| Issue::MigrationBlocker {
                path: blocker.filename.clone(),
                reason: blocker.message.clone(),
            }),
    );
    if !plan
        .decisions
        .iter()
        .any(|decision| matches!(decision, Decision::ApplyAnyway { .. }))
    {
        plan.decisions.push(Decision::ApplyAnyway {
            selected: choices.apply_anyway,
        });
    }
    plan.broken = true;
    plan.applicable &= choices.apply_anyway;
}

// These service entry points are synchronous. Drive network planning on an I/O thread
// even when the caller already runs inside a Tokio runtime.
pub(super) fn resolve<T: Send>(
    future: impl std::future::Future<Output = LauncherResult<T>> + Send,
) -> LauncherResult<T> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| super::error(error.to_string()))?
                    .block_on(future)
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}
