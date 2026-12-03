//! Reviewed pack membership changes for the CLI and desktop.

use super::*;
use crate::pack_planner::{
    self, Change, CurrentState, FileSource, Fingerprint, Plan, ReviewChoices,
};
use crate::providers::install::{authorize_pack_import, ProviderRegistry, ResolveRequest};
use agora_game_api::GameHost;
use pack_state::{PackMember, PackPins, PackRevision, PackRole, PackSource, PackState};

const SNAPSHOT_SETTING: &str = "snapshot_before_pack_changes";
const MANIFEST: &str = "instance_manifest.json";

#[derive(Debug, Clone)]
pub enum PackOperation {
    Add(PathBuf),
    AddProvider(Box<crate::import::ProviderPackImport>),
    /// The releases to apply in one transaction. Include every member to update all.
    Update(Vec<MemberUpdate>),
    UpdateProviders(Vec<ProviderMemberUpdate>),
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
pub struct ProviderRelease {
    pub provider: String,
    pub project: String,
    pub version: Option<String>,
    pub allow_unverified: bool,
}

pub struct PackService {
    ctx: Ctx,
    allow_while_running: bool,
}

/// Holds the exact resolved artifacts and input fingerprint for one review.
pub struct ReviewedPackPlan {
    instance_id: String,
    dir: PathBuf,
    prepared: Prepared,
    fingerprint: Fingerprint,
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
        &self.prepared.warnings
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
            ctx,
            allow_while_running: false,
        }
    }

    pub fn with_allow_while_running(mut self, allow: bool) -> Self {
        self.allow_while_running = allow;
        self
    }

    pub async fn plan_provider_add(
        &self,
        instance_id: &str,
        registry: &ProviderRegistry,
        release: ProviderRelease,
    ) -> LauncherResult<ReviewedPackPlan> {
        let pack = self.resolve_provider(registry, release, None).await?;
        self.plan_on_worker(instance_id, PackOperation::AddProvider(Box::new(pack)))
            .await
    }

    /// With no IDs, resolve every member. A local member needs an explicit archive.
    pub async fn plan_provider_update(
        &self,
        instance_id: &str,
        registry: &ProviderRegistry,
        ids: &[String],
        allow_unverified: bool,
    ) -> LauncherResult<ReviewedPackPlan> {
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
                    member.adapted_to.as_ref(),
                )
                .await?;
            updates.push(ProviderMemberUpdate {
                member_id: member.member_id.clone(),
                release,
            });
        }
        self.plan_on_worker(&instance_id, PackOperation::UpdateProviders(updates))
            .await
    }

    async fn resolve_provider(
        &self,
        registry: &ProviderRegistry,
        release: ProviderRelease,
        adapted: Option<&PackPins>,
    ) -> LauncherResult<crate::import::ProviderPackImport> {
        let plan = registry
            .usable(&release.provider)?
            .resolve(ResolveRequest {
                project_id: release.project.clone(),
                version_id: release.version,
                minecraft_version: adapted
                    .and_then(|pins| pins.minecraft.clone())
                    .unwrap_or_default(),
                loader: adapted
                    .and_then(|pins| pins.loader.clone())
                    .unwrap_or_default(),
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
        let worker = Self::new(self.ctx.clone()).with_allow_while_running(self.allow_while_running);
        let id = instance_id.to_owned();
        tokio::task::spawn_blocking(move || worker.plan(&id, operation))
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
        fetcher: &impl PackFileFetcher,
    ) -> LauncherResult<ReviewedPackPlan> {
        let instance_id = agora_game_api::path::sanitize_id(instance_id);
        let dir = self.ctx.paths.instance_dir(&instance_id)?;
        let conn = self
            .ctx
            .db_read_only()
            .map_err(|_| LauncherError::LocalStateFailed)?;
        let state = pack_state::read_instance(&dir, &conn, &instance_id)?;
        drop(conn);
        let staging = self
            .ctx
            .paths
            .staging_dir(&format!("pack-review-{}", uuid::Uuid::new_v4()))?;
        let prepared = Prepared::new(staging, operation, &state, fetcher)?;
        let _guard = pack_guard(
            &self.ctx,
            &instance_id,
            "capture pack review",
            self.allow_while_running,
        )?;
        let conn = self.ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
        let current = Capture::read(&dir, &conn, &instance_id, &prepared, Some(&self.ctx))?;
        if current.state != state {
            return Err(stale_review());
        }
        let choices = ReviewChoices::default();
        let preview = current.plan(&prepared, &choices)?;
        let fingerprint = current.fingerprint()?;
        Ok(ReviewedPackPlan {
            instance_id,
            dir,
            prepared,
            fingerprint,
            alias_digest: current.alias_digest,
            choices,
            allow_while_running: self.allow_while_running,
            preview,
        })
    }

    /// Recompute the preview from the same reviewed inputs using the selected answers.
    pub fn replan(
        &self,
        reviewed: &ReviewedPackPlan,
        choices: &ReviewChoices,
    ) -> LauncherResult<ReviewedPackPlan> {
        let _guard = pack_guard(
            &self.ctx,
            &reviewed.instance_id,
            "review pack choices",
            reviewed.allow_while_running,
        )?;
        let conn = self.ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
        let current = self.checked_capture(&conn, reviewed)?;
        let preview = current.plan(&reviewed.prepared, choices)?;
        Ok(ReviewedPackPlan {
            instance_id: reviewed.instance_id.clone(),
            dir: reviewed.dir.clone(),
            prepared: reviewed.prepared.clone(),
            fingerprint: reviewed.fingerprint.clone(),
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
        let guard = pack_guard(
            &self.ctx,
            &reviewed.instance_id,
            "apply reviewed pack change",
            reviewed.allow_while_running,
        )?;
        let mut conn = self.ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
        let current = self.checked_capture(&conn, reviewed)?;
        let plan = current.plan(&reviewed.prepared, &reviewed.choices)?;
        apply_desired(
            Some(&self.ctx),
            &guard,
            &mut conn,
            &reviewed.dir,
            &current,
            &reviewed.prepared,
            plan,
        )
        .map_err(|failure| failure.error)
    }

    fn checked_capture(
        &self,
        conn: &rusqlite::Connection,
        reviewed: &ReviewedPackPlan,
    ) -> LauncherResult<Capture> {
        let dir = self.ctx.paths.instance_dir(&reviewed.instance_id)?;
        if dir != reviewed.dir {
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
        for (path, hash) in &reviewed.preview.fingerprint.paths {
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
            "The instance or archive changed after the pack review. Review the operation again."
                .into(),
    }
}

#[derive(Clone)]
struct Prepared {
    stage: std::sync::Arc<ArtifactDirectory>,
    change: Change,
    archives: BTreeMap<PathBuf, String>,
    members: BTreeMap<String, PathBuf>,
    warnings: Vec<String>,
}

struct ArtifactDirectory(PathBuf, bool);

impl Drop for ArtifactDirectory {
    fn drop(&mut self) {
        if self.1 {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

impl Prepared {
    fn new(
        staging: PathBuf,
        operation: PackOperation,
        state: &PackState,
        fetcher: &impl PackFileFetcher,
    ) -> LauncherResult<Self> {
        let mut prepared = Self {
            stage: std::sync::Arc::new(ArtifactDirectory(staging, true)),
            change: Change::Detach(String::new()),
            archives: BTreeMap::new(),
            members: BTreeMap::new(),
            warnings: Vec::new(),
        };
        prepared.change = match operation {
            PackOperation::Add(archive) => {
                let hash = helpers::hash_file_sha256(&archive).map_err(|e| error(e.to_string()))?;
                let prior = state.members.iter().find(|member| {
                    member.source.provider == "local"
                        && member.revision.archive_sha256.as_ref() == Some(&hash)
                });
                let (member, entries) = prepared.local(archive, prior, fetcher)?;
                Change::Add { member, entries }
            }
            PackOperation::AddProvider(release) => {
                let prior = state.members.iter().find(|member| {
                    member.source.provider == release.provider_id
                        && member.source.project.as_ref() == Some(&release.project_id)
                });
                let (member, entries) = prepared.provider(&release, prior)?;
                Change::Add { member, entries }
            }
            PackOperation::UpdateFromFile { member_id, archive } => {
                let prior = lookup(state, &member_id)?;
                let (member, entries) = prepared.local(archive, Some(prior), fetcher)?;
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
                    changed.push(prepared.local(update.archive, Some(prior), fetcher)?);
                }
                if changed.is_empty() {
                    return Err(error("Select at least one pack member to update."));
                }
                Change::UpdateAll(changed)
            }
            PackOperation::UpdateProviders(updates) => {
                let mut changed = Vec::new();
                for update in updates {
                    let prior = lookup(state, &update.member_id)?;
                    if prior.source.provider != update.release.provider_id
                        || prior.source.project.as_ref() != Some(&update.release.project_id)
                    {
                        return Err(stale_review());
                    }
                    changed.push(prepared.provider(&update.release, Some(prior))?);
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
            if state
                .members
                .iter()
                .any(|prior| prior.member_id == member.member_id)
                && member.baseline.is_empty()
            {
                return Err(empty_update());
            }
            if state.members.is_empty() {
                member.role = PackRole::Base;
            }
        }
        Ok(prepared)
    }

    fn local(
        &mut self,
        archive: PathBuf,
        prior: Option<&PackMember>,
        fetcher: &impl PackFileFetcher,
    ) -> LauncherResult<(PackMember, Vec<InstalledMod>)> {
        let hash = helpers::hash_file_sha256(&archive).map_err(|e| error(e.to_string()))?;
        let theirs = theirs_from_mrpack(&archive).map_err(error)?;
        let target = self.stage.0.join(self.members.len().to_string());
        stage_pack(&archive, &target, fetcher).map_err(error)?;
        if helpers::hash_file_sha256(&archive).map_err(|e| error(e.to_string()))? != hash {
            return Err(stale_review());
        }
        self.archives.insert(archive, hash.clone());
        self.staged_mrpack(target, theirs, hash, prior)
    }

    fn staged_mrpack(
        &mut self,
        target: PathBuf,
        theirs: MrpackTheirs,
        hash: String,
        prior: Option<&PackMember>,
    ) -> LauncherResult<(PackMember, Vec<InstalledMod>)> {
        let inventory = crate::pack_inventory::collect_pack_inventory(&target).map_err(error)?;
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
        let mut member = prior.cloned().unwrap_or_else(|| PackMember {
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
        });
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
    ) -> LauncherResult<(PackMember, Vec<InstalledMod>)> {
        use agora_plugin_api::provider::Integrity;
        let root = self.stage.0.join(self.members.len().to_string());
        fs::create_dir_all(&root).map_err(|e| error(e.to_string()))?;
        let result = crate::import::import_provider_pack(pack, &root, None, None)?;
        let target = root.join(result.instance_id);
        let inventory = crate::pack_inventory::collect_pack_inventory(&target).map_err(error)?;
        let downloads: BTreeMap<_, _> = pack
            .plan
            .files
            .iter()
            .map(|file| (file.path.as_str(), &file.download))
            .collect();
        for download in downloads
            .values()
            .copied()
            .chain(pack.plan.overrides.iter())
        {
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
        let plan = &pack.plan;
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
        let manifest_sha256 =
            file_hash(dir, MANIFEST)?.ok_or_else(|| error("The instance manifest is missing."))?;
        let manifest = helpers::read_manifest(&dir.join(MANIFEST))?;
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
        let mut inventory = BTreeMap::new();
        let mut directory_names = BTreeMap::new();
        let mut metadata = BTreeMap::new();
        for requested in paths {
            let Some(path) = installed_spelling(dir, &requested, &mut directory_names)? else {
                continue;
            };
            if inventory.contains_key(&path) {
                continue;
            }
            if let Some(hash) = file_hash(dir, &path)? {
                let parse = logical_path(&path).starts_with("mods/")
                    || path.starts_with(".agora-displaced/");
                if parse {
                    metadata.insert(
                        hash.clone(),
                        crate::jar_metadata::parse_jar_metadata_for_loader_at_mc(
                            &dir.join(&path),
                            &manifest.loader,
                            &manifest.minecraft_version,
                        ),
                    );
                }
                inventory.insert(path, hash);
            }
        }
        let mut member_entries = BTreeMap::new();
        for (member, entries) in prepared.change.incoming() {
            let root = &prepared.members[&member.member_id];
            for file in &member.baseline {
                if file_hash(root, &file.path)?.as_deref() != Some(&file.sha256) {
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
        let runtime = PackPins {
            minecraft: Some(self.manifest.minecraft_version.clone()),
            loader: Some(self.manifest.loader.clone()),
            loader_version: Some(self.manifest.loader_version.clone()),
        };
        let mut change = prepared.change.clone();
        for (member, entries) in change.incoming_mut() {
            if let Some(parsed) = self.member_entries.get(&member.member_id) {
                entries.clone_from(parsed);
            }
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

fn apply_desired(
    ctx: Option<&Ctx>,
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
    let snapshot = take_undo_snapshot(
        ctx,
        dir,
        removals
            .iter()
            .map(|p| p.as_str())
            .chain(writes.iter().map(|(p, _)| p.as_str())),
    )?;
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
        commit_stage(stage, dir, conn).map_err(|failure| ChangeFailure {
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
        platform: if base.source.provider == "local" || base.source.provider == "modrinth" {
            PackPlatform::Modrinth
        } else {
            PackPlatform::Provider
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
        source_key: (base.source.provider != "local" && base.source.provider != "modrinth")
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
        warnings: Vec::new(),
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
    apply_desired(ctx, guard, conn, dir, &current, &prepared, plan)
    })().map_err(MergeFailed::from)
}

pub(super) fn take_undo_snapshot<'a>(
    ctx: Option<&Ctx>,
    dir: &Path,
    paths: impl Iterator<Item = &'a str>,
) -> LauncherResult<Option<String>> {
    if let Some(ctx) = ctx {
        if !ctx.get_bool_setting(SNAPSHOT_SETTING, true)? {
            return Ok(None);
        }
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
) -> Result<super::staged_apply::ApplyReport, super::staged_apply::ApplyError> {
    #[cfg(test)]
    let stage = {
        let mut stage = stage;
        if let Some(boundary) = PACK_UPDATE_TEST_CRASH.with(|slot| slot.take()) {
            stage.crash_at(boundary);
        }
        stage
    };
    let report = stage.commit_with_receipt(conn, |_| Ok(()))?;
    let _ = snapshot::mark_instance_mutated(dir);
    Ok(report)
}
