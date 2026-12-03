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
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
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
    value: T,
    created: Instant,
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

    fn lock(&self) -> LauncherResult<MutexGuard<'_, HashMap<String, Entry<T>>>> {
        self.entries
            .lock()
            .map_err(|_| generic(ERR_LOCAL_STATE_FAILED, "The pack review store is unusable."))
    }

    /// Drop every entry older than [`REVIEW_TTL`]. Called on every access, which
    /// is the only thing that has to run for a review nobody came back for to
    /// release its staged downloads.
    fn drop_expired(&self, entries: &mut HashMap<String, Entry<T>>) {
        let now = (self.now)();
        entries.retain(|_, entry| now.saturating_duration_since(entry.created) < REVIEW_TTL);
    }

    /// Keep a plan the caller has just shown the player, and answer the id it is
    /// reachable under. Random, so an id cannot be guessed into existence.
    fn open(&self, value: T) -> LauncherResult<String> {
        let id = format!("{:032x}", rand::random::<u128>());
        let mut entries = self.lock()?;
        self.drop_expired(&mut entries);
        entries.insert(
            id.clone(),
            Entry {
                value,
                created: (self.now)(),
            },
        );
        Ok(id)
    }

    /// Take a plan out for good. Absent and expired are the same answer: there
    /// is no review here any more, so the caller must not act as if there were.
    fn take(&self, id: &str) -> LauncherResult<T> {
        let mut entries = self.lock()?;
        self.drop_expired(&mut entries);
        entries.remove(id).map(|entry| entry.value).ok_or_else(|| {
            generic(
                ERR_NOT_REVIEWED,
                "This pack review is no longer open: it was applied or discarded, or it \
                 expired. Plan the change again.",
            )
        })
    }

    /// Put a plan back under an id the caller still holds (a re-answered review).
    /// The expiry clock starts again, because the plan was just replanned.
    fn put(&self, id: &str, value: T) -> LauncherResult<()> {
        let mut entries = self.lock()?;
        self.drop_expired(&mut entries);
        entries.insert(
            id.to_owned(),
            Entry {
                value,
                created: (self.now)(),
            },
        );
        Ok(())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().expect("review store").len()
    }
}

impl<T> Default for ReviewStore<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// The reviews this process has open. Tauri manages one of these.
pub type PackReviews = ReviewStore<ReviewedPackPlan>;

/// Take a review and let it be spent: it leaves the store before `work` runs, so
/// an apply that fails (or a task that panics) cannot leave a review behind that
/// a second call would apply twice.
async fn spent<T, R, F, Fut>(reviews: &ReviewStore<T>, id: &str, work: F) -> LauncherResult<R>
where
    F: FnOnce(T) -> Fut,
    Fut: Future<Output = LauncherResult<R>>,
{
    work(reviews.take(id)?).await
}

// ---------------------------------------------------------------------------
// What the frontend asks for
// ---------------------------------------------------------------------------

/// Every `PackOperation` the CLI can build, plus the two flags it has for them
/// (§34.7). `--while-running` is on the update operations only, as in the CLI:
/// an add, remove or detach while the game runs still needs the game closed.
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
    /// takes that locked release; without one the newest is chosen.
    AddCatalog {
        catalog: String,
        #[serde(default)]
        release: Option<String>,
    },
    /// Merge a pack manifest (`pack add <manifest.json>`), not an .mrpack.
    AddManifest { manifest: PathBuf },
    /// Update every member from the source it came from.
    UpdateAll {
        #[serde(default)]
        allow_unverified: bool,
        #[serde(default)]
        while_running: bool,
    },
    /// Update these members from their sources. A `release` names one locked
    /// release of one catalog member (`pack update <member> --release`); the
    /// service refuses it for any other member, so it is not offered on
    /// `updateAll`.
    UpdateMembers {
        members: Vec<String>,
        #[serde(default)]
        allow_unverified: bool,
        #[serde(default)]
        while_running: bool,
        #[serde(default)]
        release: Option<String>,
    },
    /// Update one member from a local archive instead of its source.
    UpdateFromFile {
        member_id: String,
        archive: PathBuf,
        #[serde(default)]
        while_running: bool,
    },
    /// Drop a merged member and put back the files it displaced.
    Remove { member_id: String },
    /// Stop tracking a member and keep what it installed.
    Detach { member_id: String },
}

/// The request after it is routed: the two provider operations go through the
/// service's resolving entry points, everything else straight to `plan`.
enum PlanRequest {
    Operation {
        operation: PackOperation,
        while_running: bool,
    },
    ProviderAdd(ProviderRelease),
    /// `plan_source_update`: one member per source — a content provider, or a
    /// catalog pack, which is the only source a named release means anything for.
    SourceUpdate {
        members: Vec<String>,
        allow_unverified: bool,
        while_running: bool,
        release: Option<String>,
    },
}

impl PackOperationRequest {
    fn into_plan_request(self) -> PlanRequest {
        match self {
            Self::Add { archive } => PlanRequest::Operation {
                operation: PackOperation::Add(archive),
                while_running: false,
            },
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
            Self::AddCatalog { catalog, release } => PlanRequest::Operation {
                operation: PackOperation::AddCatalog {
                    id: catalog,
                    selection: release.map_or(CatalogSelection::Latest, CatalogSelection::Release),
                },
                while_running: false,
            },
            Self::AddManifest { manifest } => PlanRequest::Operation {
                operation: PackOperation::AddManifest(manifest),
                while_running: false,
            },
            Self::UpdateAll {
                allow_unverified,
                while_running,
            } => PlanRequest::SourceUpdate {
                members: Vec::new(),
                allow_unverified,
                while_running,
                release: None,
            },
            Self::UpdateMembers {
                members,
                allow_unverified,
                while_running,
                release,
            } => PlanRequest::SourceUpdate {
                members,
                allow_unverified,
                while_running,
                release,
            },
            Self::UpdateFromFile {
                member_id,
                archive,
                while_running,
            } => PlanRequest::Operation {
                operation: PackOperation::UpdateFromFile { member_id, archive },
                while_running,
            },
            Self::Remove { member_id } => PlanRequest::Operation {
                operation: PackOperation::Remove(member_id),
                while_running: false,
            },
            Self::Detach { member_id } => PlanRequest::Operation {
                operation: PackOperation::Detach(member_id),
                while_running: false,
            },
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
    pub sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileAnswer {
    pub path: String,
    pub sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathAnswer {
    pub path: String,
    /// `null` is the absent candidate: leave the path out of the instance.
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

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// The packs merged into an instance, base pack included.
#[tauri::command]
pub async fn pack_list(app: tauri::AppHandle, instance_id: String) -> LauncherResult<PackMembers> {
    let ctx = crate::core_context(&app)?;
    let instance = crate::paths::sanitize_id(&instance_id);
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
    operation: PackOperationRequest,
) -> LauncherResult<PackReview> {
    let ctx = crate::core_context(&app)?;
    let reviewed = match operation.into_plan_request() {
        PlanRequest::Operation {
            operation,
            while_running,
        } => plan_operation(&ctx, instance_id, operation, while_running).await?,
        PlanRequest::ProviderAdd(release) => {
            let registry = crate::providers::registry(&app)?;
            PackService::new(ctx.clone())
                .plan_provider_add(&instance_id, &registry, release)
                .await?
        }
        PlanRequest::SourceUpdate {
            members,
            allow_unverified,
            while_running,
            release,
        } => {
            let registry = crate::providers::registry(&app)?;
            PackService::new(ctx.clone())
                .with_allow_while_running(while_running)
                .plan_source_update(&instance_id, &registry, &members, allow_unverified, release)
                .await?
        }
    };
    let plan = plan_view(reviewed.preview());
    let warnings = reviewed.warnings().to_vec();
    let review_id = reviews.open(reviewed)?;
    Ok(PackReview {
        review_id,
        plan,
        warnings,
    })
}

/// Answer an open review again. The id survives, the stored plan is replaced.
#[tauri::command]
pub async fn pack_replan(
    app: tauri::AppHandle,
    reviews: tauri::State<'_, PackReviews>,
    review_id: String,
    choices: PackChoices,
) -> LauncherResult<PackReview> {
    let ctx = crate::core_context(&app)?;
    let choices = choices.into_review_choices();
    let reviewed = reviews.take(&review_id)?;
    let replan_ctx = ctx.clone();
    // The original plan comes back with the outcome: a refused answer puts it
    // back rather than closing a review the player is still looking at.
    let (original, outcome) = ctx
        .task_scheduler
        .run_blocking(BlockingPriority::UserInitiated, move || {
            let outcome = PackService::new(replan_ctx).replan(&reviewed, &choices);
            (reviewed, outcome)
        })
        .await
        .map_err(plan_failed)?;
    match outcome {
        Ok(next) => {
            let plan = plan_view(next.preview());
            let warnings = next.warnings().to_vec();
            reviews.put(&review_id, next)?;
            Ok(PackReview {
                review_id,
                plan,
                warnings,
            })
        }
        Err(error) => {
            reviews.put(&review_id, original)?;
            Err(error)
        }
    }
}

/// Apply an open review. The review is spent either way: applied, or refused
/// with the reason, it is not reopened by a second call.
#[tauri::command]
pub async fn pack_apply(
    app: tauri::AppHandle,
    reviews: tauri::State<'_, PackReviews>,
    review_id: String,
) -> LauncherResult<PackApplied> {
    let ctx = crate::core_context(&app)?;
    spent(&reviews, &review_id, |reviewed| async move {
        let apply_ctx = ctx.clone();
        ctx.task_scheduler
            .run_blocking(BlockingPriority::UserInitiated, move || {
                PackService::new(apply_ctx).apply(&reviewed)
            })
            .await
            .map_err(|error| generic(ERR_PACK_UPDATE, format!("Pack apply task failed: {error}")))?
            .map(outcome_view)
    })
    .await
}

/// Forget an open review without changing the instance.
#[tauri::command]
pub async fn pack_discard(
    _app: tauri::AppHandle,
    reviews: tauri::State<'_, PackReviews>,
    review_id: String,
) -> LauncherResult<()> {
    reviews.take(&review_id).map(|_| ())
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
    use std::sync::Arc;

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

        fn store(&self) -> ReviewStore<u32> {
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
        let id = store.open(7).expect("open");

        clock.advance_seconds(30 * 60 - 1);
        assert_eq!(store.take(&id).expect("still open"), 7);
    }

    #[test]
    fn a_review_older_than_thirty_minutes_is_gone_on_the_next_access() {
        let clock = TestClock::new();
        let store = clock.store();
        let id = store.open(7).expect("open");
        assert_eq!(store.len(), 1);

        clock.advance_seconds(30 * 60 + 1);
        // Opening another review is what drops the expired one; the expired id
        // is refused, not reopened.
        let next = store.open(8).expect("open");
        assert_eq!(store.len(), 1);
        assert_eq!(
            error_code(store.take(&id).expect_err("expired")),
            ERR_NOT_REVIEWED
        );
        assert_eq!(store.take(&next).expect("the new review"), 8);
    }

    #[test]
    fn an_id_nothing_was_stored_under_is_an_error() {
        let store = TestClock::new().store();
        assert_eq!(
            error_code(store.take(&"0".repeat(32)).expect_err("unknown id")),
            ERR_NOT_REVIEWED
        );
    }

    #[tokio::test]
    async fn a_failed_apply_still_spends_the_review() {
        let store = TestClock::new().store();
        let id = store.open(7).expect("open");
        let error = spent(&store, &id, |_reviewed| async {
            Err::<(), _>(generic(ERR_PACK_UPDATE, "apply refused"))
        })
        .await
        .expect_err("the work failed");
        assert_eq!(error_code(error), ERR_PACK_UPDATE);
        // The review left before the work ran, so the second call cannot apply
        // the same change twice.
        assert_eq!(
            error_code(store.take(&id).expect_err("spent")),
            ERR_NOT_REVIEWED
        );
    }

    #[test]
    fn replanning_keeps_the_id_and_replaces_the_stored_plan() {
        let store = TestClock::new().store();
        let id = store.open(7).expect("open");
        // The same three steps `pack_replan` takes: take, replan, put back.
        let original = store.take(&id).expect("open");
        store.put(&id, original + 1).expect("put back");
        assert_eq!(store.take(&id).expect("still the same id"), 8);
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
            "whileRunning": true,
            "release": "release-2",
        }))
        .expect("the frontend's shape");
        assert!(matches!(
            request.into_plan_request(),
            PlanRequest::SourceUpdate {
                allow_unverified: true,
                while_running: true,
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
}
