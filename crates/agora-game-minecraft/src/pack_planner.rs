//! Pure desired state for pack membership changes. The caller resolves artifacts,
//! gathers the instance snapshot, and stages the resulting file and state changes.

use agora_game_api::game::fold_path_case;
use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use crate::content_bridge::{subdir_for_content_type, tracked_content_type};
use crate::health::{AliasMap, JarDeps};
use crate::pack_inventory::{
    pack_state::{
        ContentIdentity, FileLayer, LayerSource, PackMember, PackPins, PackRole, PackState,
        PlayerOverride, SameModAnswer, DISPLACED_DIR,
    },
    InstalledMod, ProviderOrigin,
};
use crate::pack_merge::{
    is_disabled, logical_path, physical_path, plan_pack_update, ConflictKind, InstancePackFile,
    PackMergePlan,
};

mod content;
pub(crate) use content::is_content_path;
mod dependencies;
mod files;
#[cfg(test)]
mod review_tests;
#[cfg(test)]
mod tests;

/// Capture under a consistent read. Inventory paths are physical instance-relative
/// paths and include any available content-addressed displaced files.
pub struct CurrentState<'a> {
    /// The four content lists, with their content type set from the manifest list.
    pub entries: &'a [InstalledMod],
    pub inventory: &'a BTreeMap<String, String>,
    pub pack_state: &'a PackState,
    /// Entries for prior members, including versions that are not deployed.
    /// Baseline rows are still usable when an artifact has no metadata.
    pub member_entries: &'a BTreeMap<String, Vec<InstalledMod>>,
    /// Optional parsed metadata keyed by the exact artifact hash. Supplies
    /// version requirements and nested versions that flat manifest fields lose.
    pub jar_metadata: &'a BTreeMap<String, JarDeps>,
    pub aliases: &'a AliasMap,
    pub runtime: &'a PackPins,
    pub manifest_sha256: &'a str,
    /// The hash of the sidecar bytes. None means it was absent (including lazy reads).
    pub pack_state_file_sha256: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub enum Change {
    Add {
        member: PackMember,
        entries: Vec<InstalledMod>,
    },
    Update {
        member: PackMember,
        entries: Vec<InstalledMod>,
    },
    UpdateAll(Vec<(PackMember, Vec<InstalledMod>)>),
    Remove(String),
    Detach(String),
}

impl Change {
    pub(crate) fn incoming(&self) -> Vec<(&PackMember, &[InstalledMod])> {
        match self {
            Self::Add { member, entries } | Self::Update { member, entries } => {
                vec![(member, entries)]
            }
            Self::UpdateAll(updates) => updates.iter().map(|(m, e)| (m, e.as_slice())).collect(),
            Self::Remove(_) | Self::Detach(_) => Vec::new(),
        }
    }

    pub(crate) fn incoming_members(&self) -> impl Iterator<Item = &PackMember> {
        self.incoming().into_iter().map(|(member, _)| member)
    }

    pub(crate) fn incoming_mut(&mut self) -> Vec<(&mut PackMember, &mut Vec<InstalledMod>)> {
        match self {
            Self::Add { member, entries } | Self::Update { member, entries } => {
                vec![(member, entries)]
            }
            Self::UpdateAll(updates) => updates.iter_mut().map(|(m, e)| (m, e)).collect(),
            Self::Remove(_) | Self::Detach(_) => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewChoices {
    /// Exact selected artifact hash, or None to keep a deletion.
    pub versions: BTreeMap<ContentIdentity, Option<String>>,
    /// Exact selected file hash, or None to leave the file absent.
    pub files: BTreeMap<String, Option<String>>,
    /// Colliding identities can refer to identical bytes, so these choices include the identity.
    pub paths: BTreeMap<String, Option<PathVersion>>,
    pub same_mod: Vec<SameModAnswer>,
    pub apply_anyway: bool,
    pub pin_mismatch: Option<PinMismatchChoice>,
    pub local_archive: Option<LocalArchiveChoice>,
    /// Whether to include a recommended or optional pack mod, keyed by the review.
    pub pack_mods: BTreeMap<String, bool>,
}

impl ReviewChoices {
    fn normalized(&self) -> Self {
        fn identity(mut id: ContentIdentity) -> ContentIdentity {
            if let ContentIdentity::Sha256(hash) = &mut id {
                hash.make_ascii_lowercase();
            }
            id
        }
        let hash = |value: &Option<String>| value.as_deref().map(str::to_ascii_lowercase);
        Self {
            versions: self
                .versions
                .iter()
                .map(|(id, value)| (identity(id.clone()), hash(value)))
                .collect(),
            files: self
                .files
                .iter()
                .map(|(path, value)| (fold_path_case(path), hash(value)))
                .collect(),
            paths: self
                .paths
                .iter()
                .map(|(path, value)| {
                    (
                        fold_path_case(path),
                        value.as_ref().map(|version| PathVersion {
                            identity: identity(version.identity.clone()),
                            sha256: version.sha256.to_ascii_lowercase(),
                        }),
                    )
                })
                .collect(),
            same_mod: self
                .same_mod
                .iter()
                .map(|answer| SameModAnswer {
                    first: identity(answer.first.clone()),
                    second: identity(answer.second.clone()),
                    same: answer.same,
                })
                .collect(),
            apply_anyway: self.apply_anyway,
            pin_mismatch: self.pin_mismatch,
            local_archive: self.local_archive.clone(),
            pack_mods: self.pack_mods.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionReason {
    DifferentVersions,
    RemovedVsModified,
    ModifiedVsRemoved,
    OverrideUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PinMismatchChoice {
    Migrate,
    Adapt,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PackPinMismatch {
    pub member_id: String,
    pub name: String,
    pub pins: PackPins,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalArchiveChoice {
    UpdateMember(String),
    NewMember,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalArchiveMember {
    pub member_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Version {
        identity: ContentIdentity,
        reason: VersionReason,
        installed: Option<String>,
        /// Outer None means there is no single agreed pack side.
        incoming: Option<Option<String>>,
        /// None is the absent version. Every option is selectable.
        options: Vec<Option<String>>,
        default: Option<String>,
        selected: Option<String>,
    },
    File {
        path: String,
        reason: ConflictKind,
        installed: Option<String>,
        incoming: Option<Option<String>>,
        options: Vec<Option<String>>,
        default: Option<String>,
        selected: Option<String>,
    },
    PathCollision {
        path: String,
        incoming: Option<PathVersion>,
        options: Vec<Option<PathVersion>>,
        default: Option<PathVersion>,
        selected: Option<PathVersion>,
    },
    SameMod {
        primary_id: String,
        first: ContentIdentity,
        second: ContentIdentity,
    },
    LocalArchive {
        candidates: Vec<LocalArchiveMember>,
        selected: Option<LocalArchiveChoice>,
    },
    PackMod {
        key: String,
        mod_id: String,
        default: bool,
        selected: bool,
    },
    PackPinMismatch {
        members: Vec<PackPinMismatch>,
        instance: PackPins,
        /// When present, only Adapt is selectable.
        migrate_unavailable: Option<String>,
        selected: Option<PinMismatchChoice>,
    },
    ApplyAnyway {
        /// The review defaults to declining application.
        selected: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Issue {
    NothingSelected {
        pack_name: String,
    },
    VersionDifference {
        identity: ContentIdentity,
    },
    PackPinNotMet {
        member_id: String,
        path: Option<String>,
        expected: String,
        actual: Option<String>,
    },
    AdaptationUnavailable {
        member_id: String,
        path: String,
        reason: String,
    },
    AdaptationUnknown {
        member_id: String,
        path: String,
        reason: String,
    },
    MigrationBlocker {
        path: Option<String>,
        reason: String,
    },
    MigrationUnavailable {
        reason: String,
    },
    RequiredDependency {
        path: String,
        dependency: String,
        wrong_version: bool,
    },
    DeclaredIncompatibility {
        path: String,
        incompatible: String,
    },
    /// A jar says it breaks some versions of another mod, and Agora cannot tell
    /// whether the installed or incoming one is among them: not broken, and
    /// never reported as a missing dependency.
    UnverifiableIncompatibility {
        path: String,
        incompatible: String,
    },
    CannotVerify {
        path: String,
        dependency: Option<String>,
    },
    RetainedDependency {
        path: String,
        required_by: String,
        dependency: String,
    },
    ProvidedIdCollision {
        id: String,
        identities: Vec<ContentIdentity>,
    },
    MissingBytes {
        path: String,
        sha256: String,
    },
    MissingOverride {
        identity: ContentIdentity,
        version_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathVersion {
    pub identity: ContentIdentity,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSource {
    Live(String),
    Member { member_id: String, path: String },
    Displaced(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredFile {
    pub sha256: String,
    pub source: FileSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    pub manifest_sha256: String,
    /// The logical state hash also covers baselines read lazily from the database.
    pub pack_state_sha256: String,
    pub pack_state_file_sha256: Option<String>,
    /// None records absence, including at destinations and disabled variants.
    pub paths: BTreeMap<String, Option<String>>,
}

impl Fingerprint {
    pub fn hash_pack_state(state: &PackState) -> Result<String, serde_json::Error> {
        serde_json::to_vec(state).map(|bytes| hex::encode(Sha256::digest(bytes)))
    }
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub entries: Vec<InstalledMod>,
    pub pack_state: PackState,
    /// Desired inventory. Apply can compare it with the original inventory in
    /// `fingerprint.paths` to obtain writes and removals. Displacements are separate.
    pub files: BTreeMap<String, DesiredFile>,
    /// Hash -> bytes to keep in the displaced store before applying file changes.
    pub displace: BTreeMap<String, FileSource>,
    pub decisions: Vec<Decision>,
    /// Findings are additive. An entry with metadata and no finding is OK.
    pub issues: Vec<Issue>,
    pub fingerprint: Fingerprint,
    pub already_installed: bool,
    pub broken: bool,
    pub applicable: bool,
    /// Each file this plan writes or removes, compared with the instance as it was read, sorted
    /// by path. What the review shows; apply derives its own writes from `files`.
    pub changes: Vec<PlannedChange>,
}

/// One file a plan writes or removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedChange {
    pub path: String,
    pub kind: ChangeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Updated,
    Removed,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Updated => "updated",
            Self::Removed => "removed",
        }
    }
}

/// The files `files` writes or removes compared with `inventory`, the same comparison apply makes.
/// The kept-aside store (`.agora-displaced/`) is left out: it is Agora's bookkeeping, not content.
pub(crate) fn planned_changes(
    inventory: &BTreeMap<String, String>,
    files: &BTreeMap<String, DesiredFile>,
) -> Vec<PlannedChange> {
    let displaced = format!("{DISPLACED_DIR}/");
    let mut changes: Vec<PlannedChange> = files
        .iter()
        .filter_map(|(path, file)| {
            match inventory.get(path) {
                None => Some(ChangeKind::Added),
                Some(sha256) if *sha256 != file.sha256 => Some(ChangeKind::Updated),
                Some(_) => None,
            }
            .map(|kind| PlannedChange {
                path: path.clone(),
                kind,
            })
        })
        .chain(
            inventory
                .keys()
                .filter(|path| !files.contains_key(*path))
                .map(|path| PlannedChange {
                    path: path.clone(),
                    kind: ChangeKind::Removed,
                }),
        )
        .filter(|change| !change.path.starts_with(&displaced))
        .collect();
    changes.sort_by(|left, right| left.path.cmp(&right.path));
    changes
}

struct Transition<'a> {
    previous: Option<&'a PackMember>,
    incoming: Option<(PackMember, Vec<InstalledMod>)>,
    detach: bool,
    already_installed: bool,
    additional: Vec<(&'a PackMember, PackMember, Vec<InstalledMod>)>,
}

impl<'a> Transition<'a> {
    fn new(state: &'a PackState, change: Change) -> Result<Self, String> {
        let find = |id: &str| state.members.iter().find(|member| member.member_id == id);
        if let Change::UpdateAll(mut updates) = change {
            let mut ids = BTreeSet::new();
            let mut resolved = Vec::new();
            for (mut member, entries) in updates.drain(..) {
                let previous = find(&member.member_id)
                    .ok_or_else(|| format!("Unknown pack member {}", member.member_id))?;
                if !ids.insert(member.member_id.clone()) {
                    return Err(format!("Duplicate pack update for {}", member.member_id));
                }
                preserve_member(previous, &mut member);
                resolved.push((previous, member, entries));
            }
            // An explicit source update to the same archive release leaves the
            // installed baseline and any local edits alone.
            if resolved.iter().all(|(previous, member, _)| {
                member.source.project.is_some()
                    && member.revision.archive_sha256.is_some()
                    && previous.revision == member.revision
                    && previous.baseline == member.baseline
            }) && !resolved.is_empty()
            {
                return Ok(Self {
                    previous: None,
                    incoming: None,
                    detach: false,
                    already_installed: true,
                    additional: Vec::new(),
                });
            }
            let mut resolved = resolved.into_iter();
            let (previous, member, entries) = resolved.next().ok_or("No pack updates supplied")?;
            return Ok(Self {
                previous: Some(previous),
                incoming: Some((member, entries)),
                detach: false,
                already_installed: false,
                additional: resolved.collect(),
            });
        }
        let detach = matches!(&change, Change::Detach(_));
        let (previous, incoming, detach, already_installed) = match change {
            Change::Add {
                mut member,
                entries,
            } => {
                let existing = state.members.iter().find(|existing| {
                    existing.source.provider == member.source.provider
                        && match &member.source.project {
                            Some(project) => existing.source.project.as_ref() == Some(project),
                            None => {
                                member.revision.archive_sha256.is_some()
                                    && existing.revision.archive_sha256
                                        == member.revision.archive_sha256
                            }
                        }
                });
                let same_revision = existing.is_some_and(|existing| {
                    existing.revision == member.revision
                        && (member.revision.version_id.is_some()
                            || member.revision.archive_sha256.is_some()
                            || existing.baseline == member.baseline)
                });
                if same_revision {
                    (None, None, false, true)
                } else {
                    if let Some(existing) = existing {
                        preserve_member(existing, &mut member);
                    } else if find(&member.member_id).is_some()
                        || (member.role == PackRole::Base && state.base().is_some())
                    {
                        return Err(format!("Duplicate pack member {}", member.member_id));
                    }
                    (existing, Some((member, entries)), false, false)
                }
            }
            Change::Update {
                mut member,
                entries,
            } => {
                let existing = find(&member.member_id)
                    .ok_or_else(|| format!("Unknown pack member {}", member.member_id))?;
                preserve_member(existing, &mut member);
                (Some(existing), Some((member, entries)), false, false)
            }
            Change::Remove(id) | Change::Detach(id) => {
                let existing = find(&id).ok_or_else(|| format!("Unknown pack member {id}"))?;
                if !detach && existing.role == PackRole::Base {
                    return Err("Detach the base pack to retain its content".into());
                }
                (Some(existing), None, detach, false)
            }
            Change::UpdateAll(_) => unreachable!("handled above"),
        };
        Ok(Self {
            previous,
            incoming,
            detach,
            already_installed,
            additional: Vec::new(),
        })
    }

    fn next_state(&self, old: &PackState) -> PackState {
        let mut state = old.clone();
        if let Some(previous) = self.previous {
            let index = state
                .members
                .iter()
                .position(|member| member.member_id == previous.member_id)
                .expect("previous member came from this state");
            if let Some((incoming, _)) = &self.incoming {
                state.members[index] = incoming.clone();
            } else {
                state.members.remove(index);
            }
        } else if let Some((incoming, _)) = &self.incoming {
            state.members.push(incoming.clone());
        }
        for (_, incoming, _) in &self.additional {
            let member = state
                .members
                .iter_mut()
                .find(|m| m.member_id == incoming.member_id)
                .expect("update belongs to this state");
            member.clone_from(incoming);
        }
        state
    }

    fn updates_member(&self, id: &str) -> bool {
        self.previous.is_some_and(|member| member.member_id == id)
            || self
                .additional
                .iter()
                .any(|(member, _, _)| member.member_id == id)
    }

    fn artifacts(&self, id: &str) -> Option<&[InstalledMod]> {
        self.incoming
            .as_ref()
            .filter(|(member, _)| member.member_id == id)
            .map(|(_, entries)| entries.as_slice())
            .or_else(|| {
                self.additional
                    .iter()
                    .find(|(_, member, _)| member.member_id == id)
                    .map(|(_, _, entries)| entries.as_slice())
            })
    }
}

fn preserve_member(existing: &PackMember, incoming: &mut PackMember) {
    incoming.member_id.clone_from(&existing.member_id);
    incoming.role = existing.role;
    incoming.kit = existing.kit;
    incoming.installed_at.clone_from(&existing.installed_at);
    if incoming.adapted_to.is_none() {
        incoming.adapted_to.clone_from(&existing.adapted_to);
    }
}

struct Planner<'a> {
    current: CurrentState<'a>,
    choices: &'a ReviewChoices,
    plan: Plan,
    spellings: BTreeMap<String, String>,
    disabled_paths: BTreeMap<&'a str, &'a str>,
}

/// Plan from caller-owned data only. Decisions with defaults populate the preview
/// immediately. Unanswered same-mod questions always prevent application.
pub fn plan_pack_change(
    current: CurrentState<'_>,
    change: Change,
    choices: &ReviewChoices,
) -> Result<Plan, String> {
    use std::borrow::Cow;
    let choices = choices.normalized();
    let inventory = if current
        .inventory
        .values()
        .any(|hash| hash.bytes().any(|byte| byte.is_ascii_uppercase()))
    {
        Cow::Owned(
            current
                .inventory
                .iter()
                .map(|(path, hash)| (path.clone(), hash.to_ascii_lowercase()))
                .collect(),
        )
    } else {
        Cow::Borrowed(current.inventory)
    };
    let mut disk_logical = BTreeMap::<String, Vec<String>>::new();
    let mut disabled_paths = BTreeMap::new();
    for path in current.inventory.keys() {
        let logical = layered_path(path);
        if logical != path {
            disabled_paths.entry(logical).or_insert(path.as_str());
        }
        let entry = disk_logical.entry(fold_path_case(logical)).or_default();
        if !entry.iter().any(|existing| existing == logical) {
            entry.push(logical.to_owned());
        }
    }
    let mut spellings = BTreeMap::new();
    for (folded, candidates) in &disk_logical {
        if candidates.len() == 1 {
            spellings.insert(folded.clone(), candidates[0].clone());
        }
    }
    for path in current
        .entries
        .iter()
        .map(entry_path)
        .chain(current.pack_state.layers.keys().cloned())
        .chain(
            current
                .pack_state
                .members
                .iter()
                .chain(change.incoming_members())
                .flat_map(|member| member.baseline.iter().map(|file| file.path.clone())),
        )
    {
        let logical = layered_path(&path);
        let folded = fold_path_case(logical);
        if disk_logical.get(&folded).is_none_or(|c| c.len() <= 1) {
            spellings
                .entry(folded)
                .or_insert_with(|| logical.to_owned());
        }
    }
    let mut state = current.pack_state.clone();
    state.normalize_hashes();
    let mut layer_fold_counts = BTreeMap::<String, usize>::new();
    for path in state
        .layers
        .keys()
        .chain(state.displaced_player_entries.keys())
    {
        *layer_fold_counts.entry(fold_path_case(path)).or_default() += 1;
    }
    let canonical = |path: String| {
        let folded = fold_path_case(&path);
        if layer_fold_counts.get(&folded).copied().unwrap_or(0) > 1
            || disk_logical.get(&folded).is_some_and(|c| c.len() > 1)
        {
            return path;
        }
        spellings.get(&folded).cloned().unwrap_or(path)
    };
    state.layers = state
        .layers
        .into_iter()
        .map(|(path, layers)| (canonical(path), layers))
        .collect();
    state.displaced_player_entries = state
        .displaced_player_entries
        .into_iter()
        .map(|(path, entries)| (canonical(path), entries))
        .collect();
    let mut change = change;
    for (member, entries) in change.incoming_mut() {
        for file in &mut member.baseline {
            file.sha256.make_ascii_lowercase();
        }
        for entry in entries {
            entry.sha256.make_ascii_lowercase();
        }
    }
    let current = CurrentState {
        pack_state: &state,
        inventory: &inventory,
        ..current
    };
    let transition = Transition::new(current.pack_state, change)?;
    let pack_state = transition.next_state(current.pack_state);
    for member in current.pack_state.members.iter().chain(&pack_state.members) {
        let mut exact_paths = BTreeSet::new();
        let mut folded_paths = BTreeMap::<String, String>::new();
        let is_incoming = transition.artifacts(&member.member_id).is_some();
        for baseline in &member.baseline {
            let path = agora_game_api::RelPath::strict(baseline.path.as_str())
                .map_err(|error| error.to_string())?;
            if path.as_str() != baseline.path
                || !exact_paths.insert(baseline.path.as_str())
                || is_state_path(path.as_str())
                || !safe_hash_component(&baseline.sha256)
            {
                return Err(format!("Invalid or duplicate pack path {}", baseline.path));
            }
            if is_incoming {
                if let Some(other) =
                    folded_paths.insert(fold_path_case(path.as_str()), baseline.path.clone())
                {
                    return Err(format!(
                        "Duplicate pack path {} (collides by case with {other})",
                        baseline.path
                    ));
                }
            }
        }
    }
    for raw_path in transition
        .previous
        .into_iter()
        .chain(transition.additional.iter().map(|(prev, _, _)| *prev))
        .flat_map(|member| member.baseline.iter().map(|file| file.path.as_str()))
        .chain(
            transition
                .incoming
                .iter()
                .map(|(member, _)| member)
                .chain(transition.additional.iter().map(|(_, member, _)| member))
                .flat_map(|member| member.baseline.iter().map(|file| file.path.as_str())),
        )
        .chain(choices.files.keys().map(String::as_str))
        .chain(choices.paths.keys().map(String::as_str))
    {
        let folded = fold_path_case(layered_path(raw_path));
        if let Some(matches) = disk_logical.get(&folded).filter(|m| m.len() > 1) {
            return Err(format!(
                "Multiple installed files match {raw_path} by case: {}",
                matches.join(", ")
            ));
        }
    }
    let mut planner = Planner {
        plan: Plan {
            pack_state,
            entries: current.entries.to_vec(),
            files: current
                .inventory
                .iter()
                .map(|(path, sha256)| {
                    (
                        path.clone(),
                        DesiredFile {
                            sha256: sha256.clone(),
                            source: FileSource::Live(path.clone()),
                        },
                    )
                })
                .collect(),
            displace: BTreeMap::new(),
            decisions: Vec::new(),
            issues: Vec::new(),
            fingerprint: Fingerprint {
                manifest_sha256: current.manifest_sha256.into(),
                pack_state_sha256: Fingerprint::hash_pack_state(current.pack_state)
                    .map_err(|error| error.to_string())?,
                pack_state_file_sha256: current.pack_state_file_sha256.map(str::to_owned),
                paths: BTreeMap::new(),
            },
            already_installed: transition.already_installed,
            broken: false,
            applicable: true,
            changes: Vec::new(),
        },
        current,
        choices: &choices,
        spellings,
        disabled_paths,
    };
    if transition.already_installed {
        return Ok(planner.plan);
    }
    planner.plan_content(&transition)?;
    planner.plan_files(&transition)?;
    planner.check_runtime_pins();
    let incoming_pin = |issue: &Issue| {
        matches!(issue, Issue::PackPinNotMet { member_id, path: None, .. }
            if transition.artifacts(member_id).is_some())
    };
    // A break whose range holds stops the loader from starting the game, so it
    // blocks like a broken dependency and needs the same explicit apply anyway
    // (owner decision 2026-12-04). A break Agora cannot evaluate does not.
    let blocks = |issue: &Issue| {
        matches!(
            issue,
            Issue::RequiredDependency { .. }
                | Issue::PackPinNotMet { .. }
                | Issue::DeclaredIncompatibility { .. }
        )
    };
    planner.plan.broken = planner.plan.issues.iter().any(blocks);
    if planner
        .plan
        .issues
        .iter()
        .any(|issue| !incoming_pin(issue) && blocks(issue))
    {
        planner.plan.decisions.push(Decision::ApplyAnyway {
            selected: choices.apply_anyway,
        });
    }
    planner.plan.applicable = (!planner.plan.broken || choices.apply_anyway)
        && !planner
            .plan
            .decisions
            .iter()
            .any(|decision| matches!(decision, Decision::SameMod { .. }))
        && !planner.plan.issues.iter().any(|issue| {
            incoming_pin(issue)
                || matches!(
                    issue,
                    Issue::MissingBytes { .. } | Issue::MissingOverride { .. }
                )
        });
    planner.plan.changes = planned_changes(planner.current.inventory, &planner.plan.files);
    Ok(planner.plan)
}

impl Planner<'_> {
    fn content_path(&self, logical: &str, enabled: bool) -> String {
        let path = physical_path(logical, enabled);
        if !enabled && !self.current.inventory.contains_key(&path) {
            if let Some(installed) = self.disabled_paths.get(logical) {
                return (*installed).to_owned();
            }
        }
        path
    }

    fn logical_spelling(&self, path: &str) -> String {
        let logical = layered_path(path);
        self.spellings
            .get(&fold_path_case(logical))
            .cloned()
            .unwrap_or_else(|| logical.to_owned())
    }

    fn observe(&mut self, path: &str) -> Option<&str> {
        let hash = self.current.inventory.get(path);
        self.plan
            .fingerprint
            .paths
            .insert(path.to_owned(), hash.cloned());
        hash.map(String::as_str)
    }

    fn check_runtime_pins(&mut self) {
        for member in &self.plan.pack_state.members {
            let pins = member.adapted_to.as_ref().unwrap_or(&member.pins);
            for (name, want, have) in unmet_pins(pins, self.current.runtime) {
                self.plan.issues.push(Issue::PackPinNotMet {
                    member_id: member.member_id.clone(),
                    path: None,
                    expected: format!("{name}={want}"),
                    actual: have.map(|have| format!("{name}={have}")),
                });
            }
        }
    }
}

pub(crate) fn unmet_pins<'a>(
    pins: &'a PackPins,
    runtime: &'a PackPins,
) -> impl Iterator<Item = (&'static str, &'a str, Option<&'a str>)> {
    [
        (
            "minecraft",
            pins.minecraft.as_deref(),
            runtime.minecraft.as_deref(),
        ),
        ("loader", pins.loader.as_deref(), runtime.loader.as_deref()),
        (
            "loader_version",
            pins.loader_version.as_deref(),
            runtime.loader_version.as_deref(),
        ),
    ]
    .into_iter()
    .filter_map(|(name, want, have)| {
        let want = want?;
        let matches = if name == "loader" {
            have.is_some_and(|have| crate::version_migration::loaders_match(want, have))
        } else {
            have == Some(want)
        };
        (!matches).then_some((name, want, have))
    })
}

fn layered_path(path: &str) -> &str {
    if content::is_content_path(path) {
        logical_path(path)
    } else {
        path
    }
}

fn is_state_path(path: &str) -> bool {
    let root = path.split('/').next().unwrap_or_default();
    [DISPLACED_DIR, "instance_manifest.json", "agora-packs.json"]
        .iter()
        .any(|reserved| root.eq_ignore_ascii_case(reserved))
}

fn safe_hash_component(hash: &str) -> bool {
    !hash.is_empty()
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn displaced_path(hash: &str) -> String {
    format!("{DISPLACED_DIR}/{}", hash.to_ascii_lowercase())
}

pub(crate) fn entry_path(entry: &InstalledMod) -> String {
    physical_path(
        &format!(
            "{}/{}",
            subdir_for_content_type(&entry.content_type),
            logical_path(&entry.filename)
        ),
        entry.enabled,
    )
}

pub(crate) fn entry_for_artifact(path: &str, hash: &str) -> InstalledMod {
    content::bare_entry(path, hash)
}

pub(crate) fn is_enabled_jar(path: &str) -> bool {
    !is_disabled(path)
        && fold_path_case(path).starts_with("mods/")
        && content::is_content_path(path)
}

fn same_hash(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn content_identity(entry: &InstalledMod) -> ContentIdentity {
    if let Some(origin) = &entry.provider {
        return project_identity(&origin.provider_id, &origin.project_id);
    }
    if let Some(project) = &entry.modrinth_id {
        return project_identity("modrinth", project);
    }
    if let Some(project) = &entry.registry_id {
        return project_identity("agora", project);
    }
    ContentIdentity::Sha256(entry.sha256.to_ascii_lowercase())
}

fn project_identity(provider: &str, project: &str) -> ContentIdentity {
    if provider == "agora" {
        ContentIdentity::Project(project.into())
    } else {
        ContentIdentity::ProviderProject {
            provider: provider.into(),
            project: project.into(),
        }
    }
}

/// Reuse the three-way classification when paths have already been matched.
/// Normalizing the compared paths here does not match any content identities.
fn three_way(
    path: &str,
    base: Option<&str>,
    theirs: Option<&str>,
    ours: Option<(&str, &str)>,
) -> PackMergePlan {
    let file = |relative_path: &str, sha256: &str| InstancePackFile {
        relative_path: relative_path.into(),
        sha256: sha256.into(),
        size: 0,
    };
    let base = base.map(|hash| file(path, hash));
    let theirs = theirs.map(|hash| file(path, hash));
    let ours = ours.map(|(path, hash)| file(path, hash));
    plan_pack_update(base.as_slice(), theirs.as_slice(), ours.as_slice())
}
