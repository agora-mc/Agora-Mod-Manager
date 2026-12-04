//! `pack_list|pack_plan|pack_replan|pack_apply|pack_discard`: the desktop
//! adapter over pack merging (MASTER_SPEC §34.7).
//!
//! What a merge does is decided by `PackService` and `pack_planner` (§34.4),
//! and the CLI (`crates/agora/src/cli_pack_merge.rs`) is the other adapter over
//! the same service. This module only parses the operation, holds the reviewed
//! plan between calls, and maps errors into the shapes the UI reads — the three
//! things `docs/architecture/layer-ownership.md` gives a Tauri adapter.
//!
//! A reviewed plan owns the staged downloads it was planned from, so it stays in
//! this process and the frontend holds an opaque id for it. An id nothing is
//! stored under — never opened, already applied or discarded, or older than
//! [`REVIEW_TTL`] — is refused, never answered with a fresh plan: a plan the
//! player has not seen must never be the one that gets applied.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use agora_core::ctx::Ctx;
use agora_core::error::{LauncherError, LauncherResult};
use agora_core::pack_state::{self, ContentIdentity, PackMember, PackPins, SameModAnswer};
use agora_core::task_scheduler::BlockingPriority;
use agora_game_api::{PresentKind, Probe};
use agora_game_minecraft::pack_planner::{
    Decision, Issue, LocalArchiveChoice, PathVersion, PinMismatchChoice, Plan, ReviewChoices,
    VersionReason,
};
use agora_game_minecraft::pack_service::{
    CatalogSelection, PackApplyOutcome, PackOperation, PackService, ProviderRelease,
    ReviewedPackPlan,
};

/// How long an open review stays usable. It holds staged downloads in the data
/// directory, so the store drops what nothing came back for; a review that
/// outlives this is planned again rather than applied from stale inputs.
const REVIEW_TTL: Duration = Duration::from_secs(30 * 60);

const ERR_NOT_REVIEWED: &str = "ERR_PACK_NOT_REVIEWED";
const ERR_PACK_UPDATE: &str = "ERR_PACK_UPDATE";
const ERR_INSTANCE_NOT_FOUND: &str = "ERR_INSTANCE_NOT_FOUND";
const ERR_PATH: &str = "ERR_PATH";
const ERR_LOCAL_STATE_FAILED: &str = "ERR_LOCAL_STATE_FAILED";

fn generic(code: &str, message: impl Into<String>) -> LauncherError {
    LauncherError::Generic {
        code: code.into(),
        message: message.into(),
    }
}

// ---------------------------------------------------------------------------
// The store of open reviews
// ---------------------------------------------------------------------------

struct Entry<T> {
    instance_id: String,
    revision: u32,
    // The entry remains visible to discard and expiry while the worker owns the plan.
    plan: Option<T>,
    created: Instant,
}

fn not_reviewed() -> LauncherError {
    generic(
        ERR_NOT_REVIEWED,
        "This pack review is unavailable or does not match the displayed instance and revision.",
    )
}

/// The reviewed plans this process holds, by id.
///
/// Generic over the value so its rules — expiry on access, an unknown id is an
/// error, a taken id stays taken — are testable without a staged download or an
/// instance behind them.
pub struct ReviewStore<T> {
    entries: Mutex<HashMap<String, Entry<T>>>,
    /// `Instant::now` everywhere except a test that runs the clock forward.
    now: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl<T> ReviewStore<T> {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            now: Box::new(Instant::now),
        }
    }

    #[cfg(test)]
    fn with_clock(now: Box<dyn Fn() -> Instant + Send + Sync>) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            now,
        }
    }

    /// Expiry and the requested action use the same clock reading and lock.
    /// Destroying a staged plan can do I/O, so expired plans outlive the lock.
    fn access<R>(
        &self,
        work: impl FnOnce(&mut HashMap<String, Entry<T>>, Instant) -> LauncherResult<R>,
    ) -> LauncherResult<R> {
        let mut expired = Vec::new();
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| generic(ERR_LOCAL_STATE_FAILED, "The pack review store is unusable."))?;
        let now = (self.now)();
        entries.retain(|_, entry| {
            if now.saturating_duration_since(entry.created) < REVIEW_TTL {
                return true;
            }
            expired.extend(entry.plan.take());
            false
        });
        let result = work(&mut entries, now);
        drop(entries);
        drop(expired);
        result
    }

    /// Keep the preview under a fresh, opaque id and return its initial revision.
    fn open(&self, instance_id: String, plan: T) -> LauncherResult<(String, u32)> {
        self.access(|entries, now| {
            let id = loop {
                let id = format!("{:032x}", rand::random::<u128>());
                if !entries.contains_key(&id) {
                    break id;
                }
            };
            let revision = 0;
            entries.insert(
                id.clone(),
                Entry {
                    instance_id,
                    revision,
                    plan: Some(plan),
                    created: now,
                },
            );
            Ok((id, revision))
        })
    }

    fn begin_replan(&self, id: &str) -> LauncherResult<T> {
        self.access(|entries, _| {
            entries
                .get_mut(id)
                .and_then(|entry| entry.plan.take())
                .ok_or_else(not_reviewed)
        })
    }

    fn finish_replan(&self, id: &str, plan: T, changed: bool) -> LauncherResult<u32> {
        let mut plan = Some(plan);
        self.access(|entries, now| {
            let entry = entries
                .get_mut(id)
                .filter(|entry| entry.plan.is_none())
                .ok_or_else(not_reviewed)?;
            if changed {
                let Some(revision) = entry.revision.checked_add(1) else {
                    entries.remove(id);
                    return Err(not_reviewed());
                };
                entry.revision = revision;
                entry.created = now;
            }
            entry.plan = plan.take();
            Ok(entry.revision)
        })
    }

    /// A mismatch leaves the review open. A matching apply consumes it before
    /// doing any service work, so failed and concurrent applies cannot reuse it.
    fn take_for_apply(&self, id: &str, instance_id: &str, revision: u32) -> LauncherResult<T> {
        self.access(|entries, _| {
            let matches = entries.get(id).is_some_and(|entry| {
                entry.instance_id == instance_id
                    && entry.revision == revision
                    && entry.plan.is_some()
            });
            if !matches {
                return Err(not_reviewed());
            }
            entries
                .remove(id)
                .and_then(|entry| entry.plan)
                .ok_or_else(not_reviewed)
        })
    }

    fn discard(&self, id: &str) -> LauncherResult<()> {
        let entry = self.access(|entries, _| entries.remove(id).ok_or_else(not_reviewed))?;
        drop(entry);
        Ok(())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.lock().expect("review store").len()
    }
}

impl<T> Default for ReviewStore<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// The reviews this process has open. Tauri manages one of these.
pub type PackReviews = Arc<ReviewStore<ReviewedPackPlan>>;

// ---------------------------------------------------------------------------
// What the frontend asks for
// ---------------------------------------------------------------------------

/// What `pack_plan` takes: the operation, plus the one answer that is not part
/// of any operation.
///
/// `--while-running` is the player's override for the running-game check, and
/// every operation takes it (§34.7). Off unless asked: an add, remove or detach
/// while the game runs needs the game closed by default.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackPlanRequest {
    pub operation: PackOperationRequest,
    #[serde(default)]
    pub allow_while_running: bool,
}

impl PackPlanRequest {
    /// The service this request plans through. The override is applied here, so
    /// every operation reaches the service with it the same way.
    fn service(&self, ctx: &Ctx) -> PackService {
        PackService::new(ctx.clone()).with_allow_while_running(self.allow_while_running)
    }
}

/// Every `PackOperation` the CLI can build, plus the flags it has for them
/// (§34.7).
#[derive(Debug, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PackOperationRequest {
    /// Merge the .mrpack at this path.
    Add { archive: PathBuf },
    /// Merge the pack a content provider publishes.
    AddProvider {
        provider: String,
        project: String,
        /// Omit to let the provider choose its newest release.
        #[serde(default)]
        version: Option<String>,
        /// `--allow-unverified`: take files this provider publishes no hash for.
        #[serde(default)]
        allow_unverified: bool,
    },
    /// Merge a catalog pack (`pack add --catalog`, §34.1 item 5). A `release`
    /// takes that locked release; without one the newest is chosen. A catalog
    /// pack from a content source is checked against the plan its curators
    /// pinned (`PackService::plan_catalog_add`).
    AddCatalog {
        catalog: String,
        #[serde(default)]
        release: Option<String>,
        /// `--accept-changed`: merge a content-source pack whose source no
        /// longer serves what the curators reviewed, as uncurated content.
        #[serde(default)]
        accept_changed: bool,
        /// `--allow-unverified`, for a catalog pack from a content source.
        #[serde(default)]
        allow_unverified: bool,
    },
    /// Merge a pack manifest (`pack add <manifest.json>`), not an .mrpack.
    AddManifest { manifest: PathBuf },
    /// Update every member from the source it came from.
    UpdateAll {
        #[serde(default)]
        allow_unverified: bool,
    },
    /// Update these members from their sources. A `release` names one locked
    /// release of one catalog member (`pack update <member> --release`); the
    /// service refuses it for any other member, so it is not offered on
    /// `updateAll`.
    UpdateMembers {
        #[serde(deserialize_with = "nonempty_members")]
        members: Vec<String>,
        #[serde(default)]
        allow_unverified: bool,
        #[serde(default)]
        release: Option<String>,
    },
    /// Update one member from a local archive instead of its source.
    UpdateFromFile { member_id: String, archive: PathBuf },
    /// Drop a merged member and put back the files it displaced.
    Remove { member_id: String },
    /// Stop tracking a member and keep what it installed.
    Detach { member_id: String },
}

fn nonempty_members<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let members = Vec::deserialize(deserializer)?;
    if members.is_empty() {
        return Err(serde::de::Error::custom(
            "updateMembers requires at least one member; use updateAll for every member",
        ));
    }
    Ok(members)
}

/// The request after it is routed: the two provider operations go through the
/// service's resolving entry points, everything else straight to `plan`.
enum PlanRequest {
    Operation(PackOperation),
    ProviderAdd(ProviderRelease),
    /// `plan_catalog_add`: a curated recipe, or a catalog pack from a content
    /// source checked against its pinned plan.
    CatalogAdd {
        id: String,
        selection: CatalogSelection,
        accept_changed: bool,
        allow_unverified: bool,
    },
    /// `plan_source_update`: one member per source — a content provider, or a
    /// catalog pack, which is the only source a named release means anything for.
    SourceUpdate {
        members: Vec<String>,
        allow_unverified: bool,
        release: Option<String>,
    },
}

impl PackOperationRequest {
    fn into_plan_request(self) -> PlanRequest {
        match self {
            Self::Add { archive } => PlanRequest::Operation(PackOperation::Add(archive)),
            Self::AddProvider {
                provider,
                project,
                version,
                allow_unverified,
            } => PlanRequest::ProviderAdd(ProviderRelease {
                provider,
                project,
                version,
                allow_unverified,
            }),
            Self::AddCatalog {
                catalog,
                release,
                accept_changed,
                allow_unverified,
            } => PlanRequest::CatalogAdd {
                id: catalog,
                selection: release.map_or(CatalogSelection::Latest, CatalogSelection::Release),
                accept_changed,
                allow_unverified,
            },
            Self::AddManifest { manifest } => {
                PlanRequest::Operation(PackOperation::AddManifest(manifest))
            }
            Self::UpdateAll { allow_unverified } => PlanRequest::SourceUpdate {
                members: Vec::new(),
                allow_unverified,
                release: None,
            },
            Self::UpdateMembers {
                members,
                allow_unverified,
                release,
            } => PlanRequest::SourceUpdate {
                members,
                allow_unverified,
                release,
            },
            Self::UpdateFromFile { member_id, archive } => {
                PlanRequest::Operation(PackOperation::UpdateFromFile { member_id, archive })
            }
            Self::Remove { member_id } => PlanRequest::Operation(PackOperation::Remove(member_id)),
            Self::Detach { member_id } => PlanRequest::Operation(PackOperation::Detach(member_id)),
        }
    }
}

/// The player's answers to a review, as `pack_replan` takes them.
///
/// The planner keys its answers by content identity, which is not a string, so
/// those are lists rather than JSON objects. Everything here comes from a
/// decision the review showed: an id or hash invented by the caller is refused
/// by the planner, not resolved here. The one-value answers ([`PinMismatch`],
/// [`LocalArchiveAnswer`]) serialize exactly as they deserialize, so the
/// `selected` field of the decision is what goes back in. Replanning with the
/// full set each time is expected: an answer can change which artifacts and
/// therefore which questions the plan has.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PackChoices {
    /// The artifact hash to keep for one mod identity; `null` keeps a deletion.
    pub versions: Vec<VersionAnswer>,
    /// The file hash to keep for one path; `null` leaves the path absent.
    pub files: Vec<FileAnswer>,
    /// Which candidate a colliding path takes, including `null` for absence.
    pub paths: Vec<PathAnswer>,
    /// The look-alike questions (§34.1 item 6).
    pub same_mod: Vec<SameModAnswer>,
    /// `--allow-broken`: apply even though a required dependency or the pack's
    /// own pin does not hold. Never implied by another answer.
    pub apply_anyway: bool,
    /// `--migrate` / `--adapt`: how a pack pinned to another version is taken
    /// (§34.6). No default; adapt is the only answer a loader mismatch allows.
    pub pin_mismatch: Option<PinMismatch>,
    /// `--update-member` / `--new-member`: is a local archive a newer version of
    /// a member already here, or a member of its own? No default.
    pub local_archive: Option<LocalArchiveAnswer>,
    /// `--include-mod` / `--exclude-mod`, keyed by the review's own key: a
    /// catalog pack's recommended or optional mod.
    pub pack_mods: BTreeMap<String, bool>,
}

/// How a pack whose pins differ from the instance is resolved (MASTER_SPEC
/// §34.6). Serialized as `migrate` / `adapt`, the same strings the decision's
/// `selected` and `options` carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinMismatch {
    /// Move the instance to the pack's exact pins.
    Migrate,
    /// Re-resolve the pack's mods for the instance's pins.
    Adapt,
}

impl From<PinMismatchChoice> for PinMismatch {
    fn from(choice: PinMismatchChoice) -> Self {
        match choice {
            PinMismatchChoice::Migrate => Self::Migrate,
            PinMismatchChoice::Adapt => Self::Adapt,
        }
    }
}

impl From<PinMismatch> for PinMismatchChoice {
    fn from(answer: PinMismatch) -> Self {
        match answer {
            PinMismatch::Migrate => Self::Migrate,
            PinMismatch::Adapt => Self::Adapt,
        }
    }
}

/// Whether a local archive updates a member already here or becomes a new one.
/// Serialized the way the decision's `selected` reports it: `"new_member"`, or
/// `{"update_member": "<member id>"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalArchiveAnswer {
    /// It is a newer version of this member.
    UpdateMember(String),
    /// It is a member of its own.
    NewMember,
}

impl From<LocalArchiveChoice> for LocalArchiveAnswer {
    fn from(choice: LocalArchiveChoice) -> Self {
        match choice {
            LocalArchiveChoice::UpdateMember(member_id) => Self::UpdateMember(member_id),
            LocalArchiveChoice::NewMember => Self::NewMember,
        }
    }
}

impl From<LocalArchiveAnswer> for LocalArchiveChoice {
    fn from(answer: LocalArchiveAnswer) -> Self {
        match answer {
            LocalArchiveAnswer::UpdateMember(member_id) => Self::UpdateMember(member_id),
            LocalArchiveAnswer::NewMember => Self::NewMember,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionAnswer {
    pub identity: ContentIdentity,
    #[serde(deserialize_with = "Option::deserialize")]
    pub sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileAnswer {
    pub path: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathAnswer {
    pub path: String,
    /// `null` is the absent candidate: leave the path out of the instance.
    #[serde(deserialize_with = "Option::deserialize")]
    pub version: Option<PathAnswerCandidate>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathAnswerCandidate {
    pub identity: ContentIdentity,
    pub sha256: String,
}

impl PackChoices {
    fn into_review_choices(self) -> ReviewChoices {
        ReviewChoices {
            versions: self
                .versions
                .into_iter()
                .map(|answer| (answer.identity, answer.sha256))
                .collect(),
            files: self
                .files
                .into_iter()
                .map(|answer| (answer.path, answer.sha256))
                .collect(),
            paths: self
                .paths
                .into_iter()
                .map(|answer| {
                    (
                        answer.path,
                        answer.version.map(|candidate| PathVersion {
                            identity: candidate.identity,
                            sha256: candidate.sha256,
                        }),
                    )
                })
                .collect(),
            same_mod: self.same_mod,
            apply_anyway: self.apply_anyway,
            pin_mismatch: self.pin_mismatch.map(PinMismatchChoice::from),
            local_archive: self.local_archive.map(LocalArchiveChoice::from),
            pack_mods: self.pack_mods,
        }
    }
}

// ---------------------------------------------------------------------------
// What the frontend reads
// ---------------------------------------------------------------------------

/// The instance's pack members, with the field names `agora pack list --json`
/// prints. `legacy` says the members were derived from the instance's own
/// baseline because it has no `agora-packs.json` yet (§34.3).
#[derive(Debug, Serialize)]
pub struct PackMembers {
    pub instance: String,
    pub legacy: bool,
    pub members: Vec<PackMember>,
}

/// One open review: its id for the follow-up calls, and what it would do.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackReview {
    /// Opaque handle to this review and the staged downloads it owns.
    pub review_id: String,
    /// The exact preview the player can confirm with this handle.
    pub revision: u32,
    pub plan: PackPlanPreview,
    /// What the player was warned about while the review was prepared, such as
    /// a provider file with no published hash.
    pub warnings: Vec<String>,
}

/// The planner's `Plan`, as the UI reads it (§34.4).
///
/// `applicable` is the gate: a look-alike question, a broken dependency without
/// an explicit apply-anyway answer, or bytes that moved since the review all
/// make it false. Nothing here decides that; it is copied from the plan.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackPlanPreview {
    pub applicable: bool,
    pub broken: bool,
    pub already_installed: bool,
    pub decisions: Vec<PackDecision>,
    pub issues: Vec<PackIssue>,
    /// Each file the plan, as answered so far, writes or removes, sorted by path.
    pub changes: Vec<PackChange>,
}

/// One file a plan writes or removes: `pack_planner::PlannedChange`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackChange {
    pub path: String,
    /// `added`, `updated` or `removed`.
    pub change: &'static str,
}

/// A question the review asks. `options` holds the choices the player may give,
/// as artifact sha256s, with `null` for the absent one.
#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PackDecision {
    Version {
        identity: ContentIdentity,
        /// One of `different_versions`, `removed_vs_modified`,
        /// `modified_vs_removed`, `override_unavailable`.
        reason: &'static str,
        /// The artifact installed now, if any.
        installed: Option<String>,
        /// The artifact the pack ships, when there is one agreed side.
        /// `incoming_available` distinguishes "no single pack side" from
        /// "the pack drops it".
        incoming: Option<Option<String>>,
        incoming_available: bool,
        options: Vec<Option<String>>,
        default: Option<String>,
        selected: Option<String>,
    },
    File {
        path: String,
        /// `ConflictKind::as_str`.
        reason: String,
        installed: Option<String>,
        incoming: Option<Option<String>>,
        incoming_available: bool,
        options: Vec<Option<String>>,
        default: Option<String>,
        selected: Option<String>,
    },
    /// Two identities want one path with different bytes.
    PathCollision {
        path: String,
        incoming: Option<PackPathVersion>,
        options: Vec<Option<PackPathVersion>>,
        default: Option<PackPathVersion>,
        selected: Option<PackPathVersion>,
    },
    /// Two mods look alike and share no project id or hash: is it one mod?
    SameMod {
        primary_id: String,
        first: ContentIdentity,
        second: ContentIdentity,
    },
    /// Is this archive a newer version of a local member already here? No
    /// default: the pack can be a member of its own just as easily.
    LocalArchive {
        /// The same-name local members the archive could update.
        members: Vec<LocalArchiveCandidate>,
        selected: Option<LocalArchiveAnswer>,
    },
    /// A catalog pack's recommended (`default: true`) or optional mod. Inclusion
    /// has a default, so the change can apply without an answer.
    PackMod {
        /// The review's own key: what `pack_mods` answers.
        key: String,
        mod_id: String,
        default: bool,
        selected: bool,
    },
    /// The pack is pinned to another Minecraft or loader version, so it cannot
    /// be merged as it stands (§34.6). No default; `options` is what may be
    /// chosen, and `migrate_unavailable` says why migrate is not one of them.
    PackPinMismatch {
        members: Vec<MismatchMember>,
        instance: PackPins,
        options: Vec<PinMismatch>,
        migrate_unavailable: Option<String>,
        selected: Option<PinMismatch>,
    },
    /// Present when something the planner found could be accepted unasked.
    ApplyAnyway { selected: bool },
}

/// One member whose pins are not the instance's, as the pin-mismatch question
/// names it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MismatchMember {
    pub member_id: String,
    pub name: String,
    pub pins: PackPins,
}

/// One local member an added archive could be a newer version of.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalArchiveCandidate {
    pub member_id: String,
    pub name: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PackPathVersion {
    pub identity: ContentIdentity,
    pub sha256: String,
}

/// A finding about the resolved instance. Informational ones do not block;
/// `applicable` already accounts for the ones that do.
#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PackIssue {
    /// The selection left the pack with nothing to install, so the review is
    /// not applicable until some content is chosen.
    NothingSelected {
        pack_name: String,
    },
    VersionDifference {
        identity: ContentIdentity,
    },
    PackPinNotMet {
        member_id: String,
        /// A single file's pin when the pack pins content, else the member's.
        path: Option<String>,
        expected: String,
        actual: Option<String>,
    },
    /// A pack mod could not be re-resolved for the instance's pins, so adapting
    /// would leave it out.
    AdaptationUnavailable {
        member_id: String,
        path: String,
        reason: String,
    },
    /// A pack file that cannot be checked for the instance's pins (a config, a
    /// script, a datapack): adapting leaves it as the pack ships it.
    AdaptationUnknown {
        member_id: String,
        path: String,
        reason: String,
    },
    /// A migration this change would need is blocked; with no path it is the
    /// instance, not one file.
    MigrationBlocker {
        path: Option<String>,
        reason: String,
    },
    /// Migrating to the pack's pins is not possible at all, which is what
    /// `migrate_unavailable` on the pack-pin question reports.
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

/// What `pack_apply` did.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackApplied {
    /// The undo point taken before the change, if one was.
    pub snapshot_id: Option<String>,
    /// Instance-relative files kept in `.agora-displaced/`, so removing the
    /// member can put them back (§34.3).
    pub kept_aside: Vec<String>,
    /// The change was made and its cleanup did not finish; the next start of
    /// Agora finishes it.
    pub cleanup_pending: bool,
}

fn reason_str(reason: VersionReason) -> &'static str {
    match reason {
        VersionReason::DifferentVersions => "different_versions",
        VersionReason::RemovedVsModified => "removed_vs_modified",
        VersionReason::ModifiedVsRemoved => "modified_vs_removed",
        VersionReason::OverrideUnavailable => "override_unavailable",
    }
}

fn path_version(version: &PathVersion) -> PackPathVersion {
    PackPathVersion {
        identity: version.identity.clone(),
        sha256: version.sha256.clone(),
    }
}

fn decision_view(decision: &Decision) -> PackDecision {
    match decision {
        Decision::Version {
            identity,
            reason,
            installed,
            incoming,
            options,
            default,
            selected,
        } => PackDecision::Version {
            identity: identity.clone(),
            reason: reason_str(*reason),
            installed: installed.clone(),
            incoming: incoming.clone(),
            incoming_available: incoming.is_some(),
            options: options.clone(),
            default: default.clone(),
            selected: selected.clone(),
        },
        Decision::File {
            path,
            reason,
            installed,
            incoming,
            options,
            default,
            selected,
        } => PackDecision::File {
            path: path.clone(),
            reason: reason.as_str().to_string(),
            installed: installed.clone(),
            incoming: incoming.clone(),
            incoming_available: incoming.is_some(),
            options: options.clone(),
            default: default.clone(),
            selected: selected.clone(),
        },
        Decision::PathCollision {
            path,
            incoming,
            options,
            default,
            selected,
        } => PackDecision::PathCollision {
            path: path.clone(),
            incoming: incoming.as_ref().map(path_version),
            options: options
                .iter()
                .map(|option| option.as_ref().map(path_version))
                .collect(),
            default: default.as_ref().map(path_version),
            selected: selected.as_ref().map(path_version),
        },
        Decision::SameMod {
            primary_id,
            first,
            second,
        } => PackDecision::SameMod {
            primary_id: primary_id.clone(),
            first: first.clone(),
            second: second.clone(),
        },
        Decision::LocalArchive {
            candidates,
            selected,
        } => PackDecision::LocalArchive {
            members: candidates
                .iter()
                .map(|member| LocalArchiveCandidate {
                    member_id: member.member_id.clone(),
                    name: member.name.clone(),
                })
                .collect(),
            selected: selected.clone().map(LocalArchiveAnswer::from),
        },
        Decision::PackMod {
            key,
            mod_id,
            default,
            selected,
        } => PackDecision::PackMod {
            key: key.clone(),
            mod_id: mod_id.clone(),
            default: *default,
            selected: *selected,
        },
        Decision::PackPinMismatch {
            members,
            instance,
            migrate_unavailable,
            selected,
        } => PackDecision::PackPinMismatch {
            members: members
                .iter()
                .map(|member| MismatchMember {
                    member_id: member.member_id.clone(),
                    name: member.name.clone(),
                    pins: member.pins.clone(),
                })
                .collect(),
            instance: instance.clone(),
            // The same options the CLI reports: adapt is always offered,
            // migrating only when the target can be worked out.
            options: match migrate_unavailable {
                Some(_) => vec![PinMismatch::Adapt],
                None => vec![PinMismatch::Migrate, PinMismatch::Adapt],
            },
            migrate_unavailable: migrate_unavailable.clone(),
            selected: selected.map(PinMismatch::from),
        },
        Decision::ApplyAnyway { selected } => PackDecision::ApplyAnyway {
            selected: *selected,
        },
    }
}

fn issue_view(issue: &Issue) -> PackIssue {
    match issue {
        Issue::NothingSelected { pack_name } => PackIssue::NothingSelected {
            pack_name: pack_name.clone(),
        },
        Issue::VersionDifference { identity } => PackIssue::VersionDifference {
            identity: identity.clone(),
        },
        Issue::PackPinNotMet {
            member_id,
            path,
            expected,
            actual,
        } => PackIssue::PackPinNotMet {
            member_id: member_id.clone(),
            path: path.clone(),
            expected: expected.clone(),
            actual: actual.clone(),
        },
        Issue::AdaptationUnavailable {
            member_id,
            path,
            reason,
        } => PackIssue::AdaptationUnavailable {
            member_id: member_id.clone(),
            path: path.clone(),
            reason: reason.clone(),
        },
        Issue::AdaptationUnknown {
            member_id,
            path,
            reason,
        } => PackIssue::AdaptationUnknown {
            member_id: member_id.clone(),
            path: path.clone(),
            reason: reason.clone(),
        },
        Issue::MigrationBlocker { path, reason } => PackIssue::MigrationBlocker {
            path: path.clone(),
            reason: reason.clone(),
        },
        Issue::MigrationUnavailable { reason } => PackIssue::MigrationUnavailable {
            reason: reason.clone(),
        },
        Issue::RequiredDependency {
            path,
            dependency,
            wrong_version,
        } => PackIssue::RequiredDependency {
            path: path.clone(),
            dependency: dependency.clone(),
            wrong_version: *wrong_version,
        },
        Issue::DeclaredIncompatibility { path, incompatible } => {
            PackIssue::DeclaredIncompatibility {
                path: path.clone(),
                incompatible: incompatible.clone(),
            }
        }
        Issue::CannotVerify { path, dependency } => PackIssue::CannotVerify {
            path: path.clone(),
            dependency: dependency.clone(),
        },
        Issue::RetainedDependency {
            path,
            required_by,
            dependency,
        } => PackIssue::RetainedDependency {
            path: path.clone(),
            required_by: required_by.clone(),
            dependency: dependency.clone(),
        },
        Issue::ProvidedIdCollision { id, identities } => PackIssue::ProvidedIdCollision {
            id: id.clone(),
            identities: identities.clone(),
        },
        Issue::MissingBytes { path, sha256 } => PackIssue::MissingBytes {
            path: path.clone(),
            sha256: sha256.clone(),
        },
        Issue::MissingOverride {
            identity,
            version_id,
        } => PackIssue::MissingOverride {
            identity: identity.clone(),
            version_id: version_id.clone(),
        },
    }
}

fn plan_view(plan: &Plan) -> PackPlanPreview {
    PackPlanPreview {
        applicable: plan.applicable,
        broken: plan.broken,
        already_installed: plan.already_installed,
        decisions: plan.decisions.iter().map(decision_view).collect(),
        issues: plan.issues.iter().map(issue_view).collect(),
        changes: plan
            .changes
            .iter()
            .map(|change| PackChange {
                path: change.path.clone(),
                change: change.kind.as_str(),
            })
            .collect(),
    }
}

fn outcome_view(outcome: PackApplyOutcome) -> PackApplied {
    PackApplied {
        snapshot_id: outcome.snapshot_id,
        kept_aside: outcome
            .kept_aside
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        cleanup_pending: outcome.cleanup_pending,
    }
}

fn plan_failed(message: impl std::fmt::Display) -> LauncherError {
    generic(
        ERR_PACK_UPDATE,
        format!("Pack planning task failed: {message}"),
    )
}

fn review_task_failed(error: tokio::task::JoinError) -> LauncherError {
    generic(ERR_PACK_UPDATE, format!("Pack review task failed: {error}"))
}

// Store actions can release staged files. They use the blocking pool directly
// so discard and busy checks can run even when the scheduler's lanes are full.
async fn review_store_task<T: Send + 'static>(
    work: impl FnOnce() -> LauncherResult<T> + Send + 'static,
) -> LauncherResult<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(review_task_failed)?
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// The packs merged into an instance, base pack included.
#[tauri::command]
pub async fn pack_list(app: tauri::AppHandle, instance_id: String) -> LauncherResult<PackMembers> {
    let ctx = crate::core_context(&app)?;
    let instance = crate::paths::sanitize_id(&instance_id);
    let list_ctx = ctx.clone();
    ctx.task_scheduler
        .run_blocking(BlockingPriority::UserInitiated, move || {
            list_members(&list_ctx, instance)
        })
        .await
        .map_err(review_task_failed)?
}

fn list_members(ctx: &Ctx, instance: String) -> LauncherResult<PackMembers> {
    let dir = ctx.paths.instance_dir(&instance)?;
    // `read_instance` answers a missing folder with an empty state, which would
    // read here as "this instance merges no packs": ask first, and refuse when
    // the answer is not a plain "there is a folder".
    match agora_game_api::probe::probe(&dir) {
        Probe::Present(PresentKind::Directory) => {}
        Probe::Present(_) => {
            return Err(generic(
                ERR_INSTANCE_NOT_FOUND,
                format!("Instance '{instance}' not found"),
            ))
        }
        Probe::Absent => {
            return Err(generic(
                ERR_INSTANCE_NOT_FOUND,
                format!("Instance '{instance}' not found"),
            ))
        }
        Probe::CantTell(error) => {
            return Err(generic(
                ERR_PATH,
                format!("Cannot examine the folder of '{instance}': {error}"),
            ))
        }
    }
    let conn = ctx.db_read_only().map_err(|_| {
        generic(
            ERR_LOCAL_STATE_FAILED,
            "The catalog database is unavailable.",
        )
    })?;
    let state = pack_state::read_instance(&dir, &conn, &instance)?;
    let legacy = pack_state::read_existing(&dir)?.is_none();
    Ok(PackMembers {
        instance,
        legacy,
        members: state.members,
    })
}

/// Plan one pack operation and keep the review under a new id. Nothing is
/// written to the instance.
#[tauri::command]
pub async fn pack_plan(
    app: tauri::AppHandle,
    reviews: tauri::State<'_, PackReviews>,
    instance_id: String,
    request: PackPlanRequest,
) -> LauncherResult<PackReview> {
    let ctx = crate::core_context(&app)?;
    let instance_id = crate::paths::sanitize_id(&instance_id);
    let allow_while_running = request.allow_while_running;
    let service = request.service(&ctx);
    let reviewed = match request.operation.into_plan_request() {
        PlanRequest::Operation(operation) => {
            plan_operation(&ctx, instance_id.clone(), operation, allow_while_running).await?
        }
        PlanRequest::ProviderAdd(release) => {
            let registry = crate::providers::registry(&app)?;
            service
                .plan_provider_add(&instance_id, &registry, release)
                .await?
        }
        PlanRequest::CatalogAdd {
            id,
            selection,
            accept_changed,
            allow_unverified,
        } => {
            let registry = crate::providers::registry(&app)?;
            service
                .plan_catalog_add(
                    &instance_id,
                    &registry,
                    &id,
                    selection,
                    accept_changed,
                    allow_unverified,
                )
                .await?
        }
        PlanRequest::SourceUpdate {
            members,
            allow_unverified,
            release,
        } => {
            let registry = crate::providers::registry(&app)?;
            service
                .plan_source_update(&instance_id, &registry, &members, allow_unverified, release)
                .await?
        }
    };
    let reviews = Arc::clone(reviews.inner());
    review_store_task(move || {
        let plan = plan_view(reviewed.preview());
        let warnings = reviewed.warnings().to_vec();
        let (review_id, revision) = reviews.open(instance_id, reviewed)?;
        Ok(PackReview {
            review_id,
            revision,
            plan,
            warnings,
        })
    })
    .await
}

/// Answer an open review again. Only a successful replan advances its revision.
#[tauri::command]
pub async fn pack_replan(
    app: tauri::AppHandle,
    reviews: tauri::State<'_, PackReviews>,
    review_id: String,
    choices: PackChoices,
) -> LauncherResult<PackReview> {
    let ctx = crate::core_context(&app)?;
    let choices = choices.into_review_choices();
    let reviews = Arc::clone(reviews.inner());
    // Finish the store transition even if the command's response is abandoned.
    tokio::spawn(async move {
        let start = Arc::clone(&reviews);
        let id = review_id.clone();
        let reviewed = review_store_task(move || start.begin_replan(&id)).await?;
        let scheduler = ctx.task_scheduler.clone();
        let pending = Arc::clone(&reviews);
        let id = review_id.clone();
        let outcome = scheduler
            .run_blocking(BlockingPriority::UserInitiated, move || {
                let service = PackService::new(ctx);
                match service.replan(&reviewed, &choices) {
                    Ok(next) => {
                        let plan = plan_view(next.preview());
                        let warnings = next.warnings().to_vec();
                        let revision = pending.finish_replan(&id, next, true)?;
                        Ok(PackReview {
                            review_id: id,
                            revision,
                            plan,
                            warnings,
                        })
                    }
                    Err(error) => {
                        pending.finish_replan(&id, reviewed, false)?;
                        Err(error)
                    }
                }
            })
            .await;
        match outcome {
            Ok(result) => result,
            Err(error) => {
                // The worker lost the plan, so close its busy entry.
                let _ = review_store_task(move || reviews.discard(&review_id)).await;
                Err(review_task_failed(error))
            }
        }
    })
    .await
    .map_err(review_task_failed)?
}

/// Apply the displayed revision of an open review for this instance.
/// After the confirmation matches, it is spent even if service apply fails.
/// `snapshot` is the review's "Take a snapshot first" box for this change
/// only; `None` follows the `snapshot_before_pack_changes` setting.
#[tauri::command]
pub async fn pack_apply(
    app: tauri::AppHandle,
    reviews: tauri::State<'_, PackReviews>,
    review_id: String,
    revision: u32,
    instance_id: String,
    snapshot: Option<bool>,
) -> LauncherResult<PackApplied> {
    let ctx = crate::core_context(&app)?;
    let reviews = Arc::clone(reviews.inner());
    tokio::spawn(async move {
        let reviewed =
            review_store_task(move || reviews.take_for_apply(&review_id, &instance_id, revision))
                .await?;
        let scheduler = ctx.task_scheduler.clone();
        scheduler
            .run_blocking(BlockingPriority::UserInitiated, move || {
                PackService::new(ctx)
                    .with_undo_snapshot(snapshot)
                    .apply(&reviewed)
            })
            .await
            .map_err(|error| generic(ERR_PACK_UPDATE, format!("Pack apply task failed: {error}")))?
            .map(outcome_view)
    })
    .await
    .map_err(review_task_failed)?
}

/// Forget an open review without changing the instance.
#[tauri::command]
pub async fn pack_discard(
    _app: tauri::AppHandle,
    reviews: tauri::State<'_, PackReviews>,
    review_id: String,
) -> LauncherResult<()> {
    let reviews = Arc::clone(reviews.inner());
    review_store_task(move || reviews.discard(&review_id)).await
}

/// Plan a local archive or a member change on a worker: planning hashes and
/// stages files, and a provider archive inside the .mrpack may download.
async fn plan_operation(
    ctx: &Ctx,
    instance_id: String,
    operation: PackOperation,
    while_running: bool,
) -> LauncherResult<ReviewedPackPlan> {
    let plan_ctx = ctx.clone();
    ctx.task_scheduler
        .run_blocking(BlockingPriority::UserInitiated, move || {
            PackService::new(plan_ctx)
                .with_allow_while_running(while_running)
                .plan(&instance_id, operation)
        })
        .await
        .map_err(plan_failed)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const INSTANCE: &str = "instance-1";

    fn open<T>(store: &ReviewStore<T>, plan: T) -> (String, u32) {
        store.open(INSTANCE.into(), plan).expect("open")
    }

    /// Names each test's own data root, so two tests never share one.
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    /// A clock the test moves by hand. The store's TTL is half an hour; a test
    /// that waited for it would not be a unit test.
    struct TestClock {
        base: Instant,
        offset: Arc<AtomicU64>,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                offset: Arc::new(AtomicU64::new(0)),
            }
        }

        fn advance_seconds(&self, seconds: u64) {
            self.offset.fetch_add(seconds, Ordering::SeqCst);
        }

        fn store<T>(&self) -> ReviewStore<T> {
            let base = self.base;
            let offset = self.offset.clone();
            ReviewStore::with_clock(Box::new(move || {
                base + Duration::from_secs(offset.load(Ordering::SeqCst))
            }))
        }
    }

    fn error_code(error: LauncherError) -> String {
        error.code().to_string()
    }

    #[test]
    fn a_review_is_usable_until_thirty_minutes_have_passed() {
        let clock = TestClock::new();
        let store = clock.store();
        let (id, revision) = open(&store, 7);

        clock.advance_seconds(30 * 60 - 1);
        assert_eq!(
            store
                .take_for_apply(&id, INSTANCE, revision)
                .expect("still open"),
            7
        );
    }

    #[test]
    fn a_review_older_than_thirty_minutes_is_gone_on_the_next_access() {
        let clock = TestClock::new();
        let store = clock.store();
        let (id, revision) = open(&store, 7);
        assert_eq!(store.len(), 1);

        clock.advance_seconds(30 * 60 + 1);
        // Opening another review is what drops the expired one; the expired id
        // is refused, not reopened.
        let (next, next_revision) = open(&store, 8);
        assert_eq!(store.len(), 1);
        assert_eq!(
            error_code(
                store
                    .take_for_apply(&id, INSTANCE, revision)
                    .expect_err("expired")
            ),
            ERR_NOT_REVIEWED
        );
        assert_eq!(
            store
                .take_for_apply(&next, INSTANCE, next_revision)
                .expect("the new review"),
            8
        );
    }

    #[test]
    fn an_id_nothing_was_stored_under_is_an_error() {
        let store = TestClock::new().store::<u32>();
        assert_eq!(
            error_code(
                store
                    .take_for_apply(&"0".repeat(32), INSTANCE, 0)
                    .expect_err("unknown id")
            ),
            ERR_NOT_REVIEWED
        );
    }

    #[test]
    fn a_failed_apply_still_spends_the_review() {
        let store = TestClock::new().store();
        let (id, revision) = open(&store, 7);
        let error = store
            .take_for_apply(&id, INSTANCE, revision)
            .and_then(|_reviewed| Err::<(), _>(generic(ERR_PACK_UPDATE, "apply refused")))
            .expect_err("the work failed");
        assert_eq!(error_code(error), ERR_PACK_UPDATE);
        // The review left before the work ran, so the second call cannot apply
        // the same change twice.
        assert_eq!(
            error_code(
                store
                    .take_for_apply(&id, INSTANCE, revision)
                    .expect_err("spent")
            ),
            ERR_NOT_REVIEWED
        );
    }

    #[test]
    fn replanning_keeps_the_id_and_replaces_the_stored_plan() {
        let store = TestClock::new().store();
        let (id, revision) = open(&store, 7);
        let original = store.begin_replan(&id).expect("open");
        let next_revision = store
            .finish_replan(&id, original + 1, true)
            .expect("put back");
        assert_eq!(next_revision, revision + 1);
        assert_eq!(
            store
                .take_for_apply(&id, INSTANCE, next_revision)
                .expect("still the same id"),
            8
        );
    }

    #[test]
    fn an_older_preview_cannot_apply_the_replanned_selection() {
        let store = TestClock::new().store();
        let (id, older_revision) = open(&store, 7);
        let original = store.begin_replan(&id).expect("begin replan");
        let next_revision = store
            .finish_replan(&id, original + 1, true)
            .expect("finish replan");

        let result = store.take_for_apply(&id, INSTANCE, older_revision);
        assert_eq!(
            error_code(result.expect_err("the older confirmation cannot apply")),
            ERR_NOT_REVIEWED
        );
        assert_eq!(
            error_code(
                store
                    .take_for_apply(&id, "another-instance", next_revision)
                    .expect_err("the confirmation is for the wrong instance")
            ),
            ERR_NOT_REVIEWED
        );
        assert_eq!(
            store
                .take_for_apply(&id, INSTANCE, next_revision)
                .expect("mismatches did not consume the review"),
            8
        );
    }

    #[test]
    fn discard_during_replan_prevents_the_review_from_reappearing() {
        let store = TestClock::new().store();
        let (id, revision) = open(&store, 7);
        let original = store.begin_replan(&id).expect("begin replan");
        assert_eq!(
            error_code(
                store
                    .begin_replan(&id)
                    .expect_err("replan already in progress")
            ),
            ERR_NOT_REVIEWED
        );
        assert_eq!(
            error_code(
                store
                    .take_for_apply(&id, INSTANCE, revision)
                    .expect_err("replan in progress")
            ),
            ERR_NOT_REVIEWED
        );

        // Interleave the discard's store access with the worker's replan.
        let discard = store.discard(&id);
        let completion = store.finish_replan(&id, original + 1, true);

        assert_eq!(
            error_code(
                store
                    .take_for_apply(&id, INSTANCE, revision + 1)
                    .expect_err("discarded review stayed closed")
            ),
            ERR_NOT_REVIEWED
        );
        assert_eq!(discard.map_err(error_code), Ok(()));
        assert_eq!(
            error_code(completion.expect_err("discard won")),
            ERR_NOT_REVIEWED
        );
    }

    #[test]
    fn replan_completion_cannot_reopen_an_expired_review() {
        let clock = TestClock::new();
        let store = clock.store();
        let (id, revision) = open(&store, 7);
        clock.advance_seconds(30 * 60 - 1);
        let original = store.begin_replan(&id).expect("begin replan before expiry");

        clock.advance_seconds(1);
        let completion = store.finish_replan(&id, original + 1, true);

        assert_eq!(
            error_code(
                store
                    .take_for_apply(&id, INSTANCE, revision + 1)
                    .expect_err("expired review stayed closed")
            ),
            ERR_NOT_REVIEWED
        );
        assert_eq!(
            error_code(completion.expect_err("expired before completion")),
            ERR_NOT_REVIEWED
        );
    }

    #[test]
    fn a_refused_replan_does_not_renew_the_original_preview_expiry() {
        let clock = TestClock::new();
        let store = clock.store();
        let (id, revision) = open(&store, 7);
        clock.advance_seconds(30 * 60 - 1);
        let original = store.begin_replan(&id).expect("begin replan before expiry");

        // A refused answer restores the original preview while it is still valid.
        assert_eq!(
            store
                .finish_replan(&id, original, false)
                .expect("restore original"),
            revision
        );
        clock.advance_seconds(1);

        assert_eq!(
            error_code(
                store
                    .take_for_apply(&id, INSTANCE, revision)
                    .expect_err("original preview expired")
            ),
            ERR_NOT_REVIEWED
        );
    }

    #[test]
    fn expired_staging_cleanup_does_not_hold_the_review_store_lock() {
        struct ObserveCleanup {
            store: std::sync::Weak<ReviewStore<ObserveCleanup>>,
            lock_was_free: std::sync::mpsc::Sender<bool>,
        }

        impl Drop for ObserveCleanup {
            fn drop(&mut self) {
                let store = self.store.upgrade().expect("store is still open");
                let lock_was_free = store.entries.try_lock().is_ok();
                self.lock_was_free
                    .send(lock_was_free)
                    .expect("record cleanup");
            }
        }

        let clock = TestClock::new();
        let store = Arc::new(clock.store());
        let (send, receive) = std::sync::mpsc::channel();
        let (id, revision) = open(
            &store,
            ObserveCleanup {
                store: Arc::downgrade(&store),
                lock_was_free: send,
            },
        );
        clock.advance_seconds(30 * 60);

        assert!(
            store.take_for_apply(&id, INSTANCE, revision).is_err(),
            "review expired"
        );
        assert!(receive
            .recv_timeout(Duration::from_secs(5))
            .expect("expired staging was cleaned up"));
    }

    #[test]
    fn omitted_choice_values_are_not_treated_as_explicit_deletions() {
        let explicit_deletions: PackChoices = serde_json::from_value(serde_json::json!({
            "versions": [{ "identity": { "project": "sodium" }, "sha256": null }],
            "files": [{ "path": "config/sodium.json", "sha256": null }],
            "paths": [{ "path": "mods/sodium.jar", "version": null }],
        }))
        .expect("explicit deletion choices are valid");
        let choices = explicit_deletions.into_review_choices();
        assert_eq!(
            choices
                .versions
                .get(&ContentIdentity::Project("sodium".into())),
            Some(&None)
        );
        assert_eq!(choices.files.get("config/sodium.json"), Some(&None));
        assert_eq!(choices.paths.get("mods/sodium.jar"), Some(&None));

        let omissions = [
            (
                "versions",
                serde_json::json!({
                    "versions": [{ "identity": { "project": "sodium" } }],
                }),
            ),
            (
                "files",
                serde_json::json!({
                    "files": [{ "path": "config/sodium.json" }],
                }),
            ),
            (
                "paths",
                serde_json::json!({
                    "paths": [{ "path": "mods/sodium.jar" }],
                }),
            ),
        ];
        let accepted: Vec<_> = omissions
            .into_iter()
            .filter_map(|(field, json)| {
                serde_json::from_value::<PackChoices>(json)
                    .ok()
                    .map(|_| field)
            })
            .collect();
        assert!(
            accepted.is_empty(),
            "accepted incomplete choices: {accepted:?}"
        );
    }

    #[test]
    fn an_empty_member_selection_does_not_route_to_update_all() {
        let request = serde_json::from_value::<PackOperationRequest>(serde_json::json!({
            "kind": "updateMembers",
            "members": [],
        }));
        if let Ok(request) = request {
            assert!(
                !matches!(request.into_plan_request(),
                    PlanRequest::SourceUpdate { members, .. } if members.is_empty()),
                "the service treats an empty source-update list as every member"
            );
        }
    }

    /// A catalog add goes through `plan_catalog_add`, which checks a catalog pack
    /// from a content source against its pinned plan, with the player's answers.
    #[test]
    fn a_catalog_add_carries_its_answers_to_the_curator_check() {
        let request = serde_json::from_value::<PackOperationRequest>(serde_json::json!({
            "kind": "addCatalog",
            "catalog": "cozy",
            "acceptChanged": true,
            "allowUnverified": true,
        }))
        .expect("the frontend's shape");
        assert!(matches!(
            request.into_plan_request(),
            PlanRequest::CatalogAdd { id, accept_changed: true, allow_unverified: true, .. }
                if id == "cozy"
        ));
        let plain = serde_json::from_value::<PackOperationRequest>(serde_json::json!({
            "kind": "addCatalog",
            "catalog": "cozy",
        }))
        .expect("both answers are optional");
        assert!(matches!(
            plain.into_plan_request(),
            PlanRequest::CatalogAdd {
                accept_changed: false,
                allow_unverified: false,
                ..
            }
        ));
    }

    /// The wrappers in `desktop/src/lib/tauri.ts` read these names, so a change
    /// here is a change to the frontend contract, not an internal rename.
    #[test]
    fn a_decision_reaches_the_ui_with_the_keys_the_wrappers_declare() {
        let hash = "a".repeat(64);
        let decision = PackDecision::Version {
            identity: ContentIdentity::Project("sodium".into()),
            reason: reason_str(VersionReason::RemovedVsModified),
            installed: Some(hash.clone()),
            incoming: None,
            incoming_available: false,
            options: vec![Some(hash.clone()), None],
            default: Some(hash.clone()),
            selected: None,
        };
        assert_eq!(
            serde_json::to_value(&decision).expect("serialise"),
            serde_json::json!({
                "kind": "version",
                "identity": { "project": "sodium" },
                "reason": "removed_vs_modified",
                "installed": hash,
                "incoming": null,
                "incomingAvailable": false,
                "options": [hash, null],
                "default": hash,
                "selected": null,
            })
        );
    }

    /// The operation the frontend sends is parsed by serde, so its tag and its
    /// flags are part of that same contract.
    #[test]
    fn an_operation_request_reads_the_frontend_names() {
        let request: PackOperationRequest = serde_json::from_value(serde_json::json!({
            "kind": "updateMembers",
            "members": ["member-2"],
            "allowUnverified": true,
            "release": "release-2",
        }))
        .expect("the frontend's shape");
        assert!(matches!(
            request.into_plan_request(),
            PlanRequest::SourceUpdate {
                allow_unverified: true,
                release: Some(release),
                ..
            } if release == "release-2"
        ));
        // A kind the CLI has no operation for is refused, not guessed at.
        assert!(serde_json::from_value::<PackOperationRequest>(
            serde_json::json!({ "kind": "installEverything" })
        )
        .is_err());
    }

    /// `--while-running` is the player's override for the running-game check,
    /// and every changing operation takes it: the plan request carries it, and
    /// the service the plan runs through is built with it, so an add, remove or
    /// detach while the game runs is the same question as an update (§34.7).
    #[test]
    fn every_operation_takes_allow_while_running() {
        let root = std::env::temp_dir().join(format!(
            "agora-pack-plan-request-{}-{}",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).expect("temp dir");
        let ctx = agora_core::ctx::CoreContext::for_testing(root.clone());
        for operation in [
            serde_json::json!({ "kind": "add", "archive": "pack.mrpack" }),
            serde_json::json!({ "kind": "addProvider", "provider": "modrinth", "project": "p" }),
            serde_json::json!({ "kind": "addCatalog", "catalog": "catalog-pack" }),
            serde_json::json!({ "kind": "addManifest", "manifest": "pack.json" }),
            serde_json::json!({ "kind": "updateAll" }),
            serde_json::json!({ "kind": "updateMembers", "members": ["member-2"] }),
            serde_json::json!({ "kind": "updateFromFile", "memberId": "member-2", "archive": "p.mrpack" }),
            serde_json::json!({ "kind": "remove", "memberId": "member-2" }),
            serde_json::json!({ "kind": "detach", "memberId": "member-2" }),
        ] {
            let off: PackPlanRequest =
                serde_json::from_value(serde_json::json!({ "operation": operation }))
                    .expect("the frontend's shape without the flag");
            assert!(
                !off.allow_while_running,
                "the override is off unless the player asks: {operation}"
            );
            assert!(!off.service(&ctx).allows_running(), "{operation}");

            let on: PackPlanRequest = serde_json::from_value(serde_json::json!({
                "operation": operation,
                "allowWhileRunning": true,
            }))
            .expect("the frontend's shape with the flag");
            assert!(on.allow_while_running, "{operation}");
            assert!(
                on.service(&ctx).allows_running(),
                "every operation reaches the service with the flag: {operation}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The three questions the service added for catalog packs, manifests and
    /// version mismatch (§34.4/§34.6): the tags, the "no default" and the
    /// adapt-only case all reach the UI as the wrappers declare them.
    #[test]
    fn the_new_questions_reach_the_ui_with_the_keys_the_wrappers_declare() {
        let mismatch = PackDecision::PackPinMismatch {
            members: vec![MismatchMember {
                member_id: "member-2".into(),
                name: "Optimization Kit".into(),
                pins: PackPins {
                    minecraft: Some("1.20.1".into()),
                    loader: Some("forge".into()),
                    loader_version: None,
                },
            }],
            instance: PackPins {
                minecraft: Some("1.21".into()),
                loader: Some("fabric".into()),
                loader_version: Some("0.19.5".into()),
            },
            // The loader family differs, so migrating is not offered.
            options: vec![PinMismatch::Adapt],
            migrate_unavailable: Some("The pack is a forge pack.".into()),
            selected: None,
        };
        assert_eq!(
            serde_json::to_value(&mismatch).expect("serialise"),
            serde_json::json!({
                "kind": "packPinMismatch",
                "members": [{
                    "memberId": "member-2",
                    "name": "Optimization Kit",
                    "pins": { "minecraft": "1.20.1", "loader": "forge", "loader_version": null },
                }],
                "instance": { "minecraft": "1.21", "loader": "fabric", "loader_version": "0.19.5" },
                "options": ["adapt"],
                "migrateUnavailable": "The pack is a forge pack.",
                "selected": null,
            })
        );

        let local = PackDecision::LocalArchive {
            members: vec![LocalArchiveCandidate {
                member_id: "member-2".into(),
                name: "Optimization Kit".into(),
            }],
            selected: Some(LocalArchiveAnswer::UpdateMember("member-2".into())),
        };
        assert_eq!(
            serde_json::to_value(&local).expect("serialise"),
            serde_json::json!({
                "kind": "localArchive",
                "members": [{ "memberId": "member-2", "name": "Optimization Kit" }],
                "selected": { "update_member": "member-2" },
            })
        );

        let optional = PackDecision::PackMod {
            key: "sodium-extra".into(),
            mod_id: "sodium-extra".into(),
            default: false,
            selected: false,
        };
        assert_eq!(
            serde_json::to_value(&optional).expect("serialise"),
            serde_json::json!({
                "kind": "packMod",
                "key": "sodium-extra",
                "modId": "sodium-extra",
                "default": false,
                "selected": false,
            })
        );
    }

    #[test]
    fn nothing_selected_reaches_the_ui_with_the_pack_name() {
        let issue = issue_view(&Issue::NothingSelected {
            pack_name: "Example Kit".into(),
        });
        assert_eq!(
            serde_json::to_value(issue).expect("serialise"),
            serde_json::json!({ "kind": "nothingSelected", "packName": "Example Kit" })
        );
    }

    /// The four findings the service added, and that the answers the review's
    /// `selected` fields carry go back in unchanged.
    #[test]
    fn the_new_findings_and_answers_keep_their_names() {
        let issues = [
            PackIssue::AdaptationUnavailable {
                member_id: "member-2".into(),
                path: "mods/sodium.jar".into(),
                reason: "No build for 1.21.".into(),
            },
            PackIssue::AdaptationUnknown {
                member_id: "member-2".into(),
                path: "config/sodium-options.json".into(),
                reason: "A config cannot be checked.".into(),
            },
            PackIssue::MigrationBlocker {
                path: Some("mods/x.jar".into()),
                reason: "Needs Java 21.".into(),
            },
            PackIssue::MigrationUnavailable {
                reason: "No build for 1.20.1.".into(),
            },
        ];
        let json: Vec<serde_json::Value> = issues
            .iter()
            .map(|issue| serde_json::to_value(issue).expect("serialise"))
            .collect();
        assert_eq!(
            json,
            vec![
                serde_json::json!({
                    "kind": "adaptationUnavailable",
                    "memberId": "member-2",
                    "path": "mods/sodium.jar",
                    "reason": "No build for 1.21.",
                }),
                serde_json::json!({
                    "kind": "adaptationUnknown",
                    "memberId": "member-2",
                    "path": "config/sodium-options.json",
                    "reason": "A config cannot be checked.",
                }),
                serde_json::json!({
                    "kind": "migrationBlocker",
                    "path": "mods/x.jar",
                    "reason": "Needs Java 21.",
                }),
                serde_json::json!({
                    "kind": "migrationUnavailable",
                    "reason": "No build for 1.20.1.",
                }),
            ]
        );

        // `selected` is what goes back, so the parser must read it.
        let choices: PackChoices = serde_json::from_value(serde_json::json!({
            "pinMismatch": "adapt",
            "localArchive": { "update_member": "member-2" },
            "packMods": { "sodium-extra": true },
        }))
        .expect("the frontend's answers");
        let choices = choices.into_review_choices();
        assert_eq!(choices.pin_mismatch, Some(PinMismatchChoice::Adapt));
        assert_eq!(
            choices.local_archive,
            Some(LocalArchiveChoice::UpdateMember("member-2".into()))
        );
        assert_eq!(choices.pack_mods.get("sodium-extra"), Some(&true));
    }

    #[tokio::test]
    async fn an_add_provider_modrinth_request_reaches_the_pack_archive_path() {
        use agora_core::providers::{
            ContentProvider, ProviderDescriptor, ProviderOrigin, ProviderPage, ProviderRegistry,
        };
        use agora_game_api::GameHost;
        use agora_plugin_api::provider::{
            FileHashes, InstallPlan, PackArchivePlan, PlannedDownload, ProjectDetail, ProviderSort,
            ResolveRequest, SearchRequest, VersionsRequest, VersionsResponse,
        };

        struct FakeModrinthPack;

        #[async_trait::async_trait]
        impl ContentProvider for FakeModrinthPack {
            fn descriptor(&self) -> ProviderDescriptor {
                ProviderDescriptor {
                    id: "modrinth".into(),
                    title: "Modrinth".into(),
                    description: None,
                    origin: ProviderOrigin::Official,
                    content_types: vec!["pack".into()],
                    filters: vec![],
                    sorts: vec![ProviderSort::Relevance],
                    paginates: true,
                    ranking: Default::default(),
                    download_hosts: vec!["cdn.modrinth.com".into()],
                    enabled: true,
                    unavailable_reason: None,
                }
            }

            async fn search(&self, _: SearchRequest) -> LauncherResult<ProviderPage> {
                unimplemented!()
            }

            async fn project(&self, _: &str) -> LauncherResult<ProjectDetail> {
                unimplemented!()
            }

            async fn versions(&self, _: VersionsRequest) -> LauncherResult<VersionsResponse> {
                unimplemented!()
            }

            async fn resolve(&self, _: ResolveRequest) -> LauncherResult<InstallPlan> {
                Ok(InstallPlan::PackArchive(PackArchivePlan {
                    name: Some("Fabulously Optimized".into()),
                    version_id: "39RuHh5P".into(),
                    version_number: Some("6.0.0".into()),
                    format: "mrpack".into(),
                    archive: PlannedDownload {
                        url: "https://cdn.modrinth.com/data/8Z8Pq6jV/versions/39RuHh5P/fo.mrpack"
                            .into(),
                        filename: "fo.mrpack".into(),
                        size: Some(128),
                        hashes: FileHashes {
                            sha512: Some("a".repeat(128)),
                            ..Default::default()
                        },
                    },
                }))
            }
        }

        let root = std::env::temp_dir().join(format!(
            "agora-pack-provider-modrinth-{}-{}",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).expect("temp dir");
        let ctx = agora_game_minecraft::testing_context(root.clone());
        agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        let dir = ctx.paths.instance_dir("inst").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("instance_manifest.json"),
            serde_json::to_vec(&agora_core::models::InstanceManifest {
                manifest_version: agora_core::models::CURRENT_MANIFEST_VERSION,
                game_data: Default::default(),
                instance_id: "inst".into(),
                name: "inst".into(),
                created_from_pack: None,
                pack_origin: None,
                minecraft_version: "1.21".into(),
                loader: "fabric".into(),
                loader_version: "0.15.0".into(),
                is_locked: false,
                mods: vec![],
                resourcepacks: vec![],
                shaders: vec![],
                datapacks: vec![],
                worlds: vec![],
                user_preferences: serde_json::json!({}),
            })
            .unwrap(),
        )
        .unwrap();

        let request: PackPlanRequest = serde_json::from_value(serde_json::json!({
            "operation": {
                "kind": "addProvider",
                "provider": "modrinth",
                "project": "8Z8Pq6jV",
                "version": "39RuHh5P"
            }
        }))
        .expect("frontend addProvider shape");
        let service = request.service(&ctx);
        let PlanRequest::ProviderAdd(release) = request.operation.into_plan_request() else {
            panic!("expected ProviderAdd");
        };
        let registry = ProviderRegistry::from_providers(vec![
            Arc::new(FakeModrinthPack) as Arc<dyn ContentProvider>
        ]);
        let err = service
            .plan_provider_add("inst", &registry, release)
            .await
            .err()
            .expect("stops at network gate without a test policy");
        assert_eq!(err.code(), "ERR_NETWORK_GATE_MISSING", "{err:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
