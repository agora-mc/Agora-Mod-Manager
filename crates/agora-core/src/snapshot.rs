use std::collections::HashSet;
use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::app_paths::AppPaths;
use crate::lock_manager::{LockGuard, LockManager, LockResource};

use sha2::Digest;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
pub(crate) const RESTORE_MARKER: &str = ".agora_restore_in_progress";
const PRE_RESTORE_OWNER_FILE: &str = ".agora_restore_owner";
const SNAPSHOT_PENDING_MARKER: &str = ".agora_snapshot_pending";
const SNAPSHOT_FAILED_MARKER: &str = ".agora_snapshot_failed";
// Marker reads and transitions must not overlap within the owning process.
// On Windows, deleting a marker during a read can return PermissionDenied as
// well as NotFound. Keep this lock scoped to the tiny state-file operations.
static SNAPSHOT_MARKER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn snapshot_marker_guard() -> std::sync::MutexGuard<'static, ()> {
    SNAPSHOT_MARKER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// v4 added the explicit `scope` field. Before it, restore inferred which
/// roots it was allowed to replace from the *current* build's tracked-entry
/// list, which meant a pre-launch snapshot (no `saves/`) moved the player's
/// worlds aside and then deleted the backup.
const SNAPSHOT_SCHEMA_VERSION: u32 = 4;
/// First schema version that records its own scope.
const SNAPSHOT_SCOPE_SCHEMA_VERSION: u32 = 4;
const LIVE_METADATA_FINGERPRINT_SCHEMA_VERSION: u32 = 4;
const LIVE_FILE_INDEX_SCHEMA_VERSION: u32 = 1;

/// Stable identity for the exact roots covered by a snapshot receipt.
///
/// The scope is part of the reuse contract: a full backup that includes
/// `saves/` must never be mistaken for the lightweight pre-launch snapshot.
fn snapshot_scope_id(entries: &[&str]) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"agora-snapshot-scope-v1");
    for entry in entries {
        hasher.update((entry.len() as u64).to_le_bytes());
        hasher.update(entry.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: String,
    pub label: Option<String>,
    pub created_at: String,
    pub file_count: usize,
    pub size_estimate: u64,
    /// Why the snapshot exists. Absent on snapshots written before origins
    /// were recorded; [`Snapshot::effective_origin`] infers those from the label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SnapshotOrigin>,
    /// Why this entry could not be read, when it was found on disk but its
    /// manifest (or legacy ZIP) is damaged. Such an entry is listed so a person
    /// can see and delete it; it is never treated as a usable snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<String>,
}

/// Why a snapshot was taken. Retention uses it so a rotation of automatic
/// restore points never evicts one a person asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotOrigin {
    /// Created on request from the Snapshots tab or CLI.
    User,
    /// Recovery point taken before a version migration.
    Migration,
    /// Taken by Agora around a launch, install, template, merge or import.
    Automatic,
    /// Taken when the instance was locked. Revert returns to the newest one.
    /// Kept until the next lock replaces it.
    Lock,
}

impl Snapshot {
    /// The recorded origin, or for older snapshots a best guess from the
    /// label: the labels Agora itself has always used are automatic, and any
    /// other label was typed by a person.
    pub fn effective_origin(&self) -> SnapshotOrigin {
        if let Some(origin) = self.origin {
            return origin;
        }
        let Some(label) = self.label.as_deref() else {
            return SnapshotOrigin::Automatic;
        };
        if label.starts_with("migration-") {
            return SnapshotOrigin::Migration;
        }
        const AUTOMATIC_EXACT: &[&str] = &[
            "pre-launch",
            "prelaunch",
            "pre-template",
            "pack-merge",
            "before-loadout",
            "Initial import state",
            "Before launcher import update",
        ];
        const AUTOMATIC_PREFIX: &[&str] = &["pre-restore-", "crash-doctor-", "install-"];
        if AUTOMATIC_EXACT.contains(&label)
            || AUTOMATIC_PREFIX
                .iter()
                .any(|prefix| label.starts_with(prefix))
        {
            SnapshotOrigin::Automatic
        } else {
            SnapshotOrigin::User
        }
    }

    /// User-created, migration and lock snapshots: the ones automatic
    /// snapshots must never push out.
    pub fn is_preserved(&self) -> bool {
        matches!(
            self.effective_origin(),
            SnapshotOrigin::User | SnapshotOrigin::Migration | SnapshotOrigin::Lock
        )
    }

    /// A snapshot found on disk whose manifest or archive cannot be read.
    pub fn is_unreadable(&self) -> bool {
        self.unreadable.is_some()
    }
}

/// Whether an instance's initial recovery snapshot is usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotReadiness {
    Ready,
    Pending,
    Failed,
}

impl SnapshotReadiness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Pending => "pending",
            Self::Failed => "failed",
        }
    }
}

pub fn snapshot_readiness(instance_dir: &Path) -> SnapshotReadiness {
    let _guard = snapshot_marker_guard();
    // Read directly: the worker can remove the marker when it finishes. An
    // existence check followed by a read could mistake that removal for a
    // dead owner and report a failed import after a successful snapshot.
    let pending = instance_dir.join(SNAPSHOT_PENDING_MARKER);
    match fs::read_to_string(&pending) {
        Ok(owner) if owner == std::process::id().to_string() => SnapshotReadiness::Pending,
        Ok(_) => {
            // A previous process died while the background task was running.
            // Do not leave the instance permanently stuck in a pending state.
            SnapshotReadiness::Failed
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if instance_dir.join(SNAPSHOT_FAILED_MARKER).is_file() {
                SnapshotReadiness::Failed
            } else {
                SnapshotReadiness::Ready
            }
        }
        // An unreadable marker is not proof that the snapshot completed.
        Err(_) => SnapshotReadiness::Failed,
    }
}

pub fn snapshot_readiness_error(instance_dir: &Path) -> Option<String> {
    if snapshot_readiness(instance_dir) == SnapshotReadiness::Failed
        && instance_dir.join(SNAPSHOT_FAILED_MARKER).is_file()
    {
        return fs::read_to_string(instance_dir.join(SNAPSHOT_FAILED_MARKER))
            .ok()
            .filter(|message| !message.trim().is_empty());
    }
    if snapshot_readiness(instance_dir) == SnapshotReadiness::Failed
        && instance_dir.join(SNAPSHOT_PENDING_MARKER).is_file()
    {
        return Some("The snapshot worker stopped before the recovery point was finalized.".into());
    }
    None
}

pub fn mark_snapshot_pending(instance_dir: &Path) -> Result<(), String> {
    let _guard = snapshot_marker_guard();
    fs::remove_file(instance_dir.join(SNAPSHOT_FAILED_MARKER)).ok();
    fs::write(
        instance_dir.join(SNAPSHOT_PENDING_MARKER),
        std::process::id().to_string(),
    )
    .map_err(|e| format!("failed to mark snapshot as pending: {e}"))
}

pub fn mark_snapshot_ready(instance_dir: &Path) -> Result<(), String> {
    let _guard = snapshot_marker_guard();
    fs::remove_file(instance_dir.join(SNAPSHOT_PENDING_MARKER)).ok();
    fs::remove_file(instance_dir.join(SNAPSHOT_FAILED_MARKER)).ok();
    Ok(())
}

pub fn mark_snapshot_failed(instance_dir: &Path, error: &str) -> Result<(), String> {
    let _guard = snapshot_marker_guard();
    fs::remove_file(instance_dir.join(SNAPSHOT_PENDING_MARKER)).ok();
    fs::write(instance_dir.join(SNAPSHOT_FAILED_MARKER), error.as_bytes())
        .map_err(|e| format!("failed to record snapshot failure: {e}"))
}

// ---------------------------------------------------------------------------
// Mutation journal
// ---------------------------------------------------------------------------
//
// The journal is the O(1) staleness oracle for pre-launch snapshot reuse.
// Every launcher-driven instance mutation (install, removal, import, loader
// change, restore) bumps the generation.  The pre-launch snapshot receipt
// records the generation at snapshot time; when they still agree the snapshot
// is reused without walking the instance tree.  A journal gap or mismatch
// falls back to the metadata-fingerprint verification path, which rewrites
// the receipt and converges back to O(1).

const MUTATION_JOURNAL_SCHEMA_VERSION: u32 = 1;

/// How long a journal-trusted snapshot may stay in service before the
/// fingerprint verification path runs once more.  This bounds staleness from
/// mutations the launcher cannot observe (files edited outside the app) while
/// keeping the daily-launch path O(1).
const JOURNAL_TRUST_MAX_AGE: chrono::Duration = chrono::Duration::days(7);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MutationJournal {
    schema_version: u32,
    generation: u64,
}

fn mutation_journal_path(instance_dir: &Path) -> PathBuf {
    snapshots_dir(instance_dir).join("mutation-journal.json")
}

fn read_mutation_journal(instance_dir: &Path) -> Option<MutationJournal> {
    let bytes = fs::read(mutation_journal_path(instance_dir)).ok()?;
    let journal: MutationJournal = serde_json::from_slice(&bytes).ok()?;
    (journal.schema_version == MUTATION_JOURNAL_SCHEMA_VERSION).then_some(journal)
}

/// A live instance manifest's identity and its launcher mutation generation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InstanceEpoch {
    manifest: crate::recovery::FileStamp,
    generation: u64,
}

/// Read the epoch under the instance lock. A review can compare it even when a
/// restore puts back exactly the same content hashes.
pub fn instance_epoch(instance_dir: &Path) -> std::io::Result<InstanceEpoch> {
    let manifest = crate::recovery::file_stamp(&instance_dir.join("instance_manifest.json"))?
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "instance manifest missing")
        })?;
    Ok(InstanceEpoch {
        manifest,
        generation: read_mutation_journal(instance_dir).map_or(0, |journal| journal.generation),
    })
}

/// Bump the instance's mutation generation.  Called after any launcher-driven
/// change to tracked content so the next launch does not reuse a stale
/// recovery snapshot. Missing journals are created. Callers can treat the bump
/// as best effort for snapshot reuse or require it before an instance lifecycle change.
pub fn mark_instance_mutated(instance_dir: &Path) -> Result<(), String> {
    crate::staged_apply::plain_or_absent(&snapshots_dir(instance_dir))
        .map_err(|e| e.to_string())?;
    let generation = ensure_mutation_journal(instance_dir)?.saturating_add(1);
    let journal = MutationJournal {
        schema_version: MUTATION_JOURNAL_SCHEMA_VERSION,
        generation,
    };
    let bytes =
        serde_json::to_vec(&journal).map_err(|e| format!("failed to serialize journal: {e}"))?;
    atomic_write(&mutation_journal_path(instance_dir), &bytes)
}

/// Read the mutation generation, creating a generation-0 journal when none
/// exists yet so a freshly snapshotted instance converges to O(1) reuse on
/// its first verified launch.
fn ensure_mutation_journal(instance_dir: &Path) -> Result<u64, String> {
    if let Some(journal) = read_mutation_journal(instance_dir) {
        return Ok(journal.generation);
    }
    fs::create_dir_all(snapshots_dir(instance_dir))
        .map_err(|e| format!("failed to create snapshots dir: {e}"))?;
    let journal = MutationJournal {
        schema_version: MUTATION_JOURNAL_SCHEMA_VERSION,
        generation: 0,
    };
    let bytes =
        serde_json::to_vec(&journal).map_err(|e| format!("failed to serialize journal: {e}"))?;
    atomic_write(&mutation_journal_path(instance_dir), &bytes)?;
    Ok(0)
}

/// Whether a snapshot recorded by the mandatory pre-launch path can be reused
/// without any filesystem walk.  O(1): a receipt read plus a journal read.
pub fn prelaunch_snapshot_is_reusable(
    instance_dir: &Path,
    snapshot_id: &str,
    prelaunch_entries: &[&str],
) -> bool {
    let Some(validated) = read_snapshot_reuse_receipt(instance_dir, snapshot_id) else {
        return false;
    };
    let expected_scope = snapshot_scope_id(prelaunch_entries);
    if validated.scope_id.as_deref() != Some(expected_scope.as_str()) {
        return false;
    }
    let receipt = validated.receipt;

    let (Some(receipt_generation), Some(recorded_at)) =
        (receipt.mutation_generation, receipt.recorded_at.as_deref())
    else {
        // Legacy receipts without generation/age data always verify via the
        // fingerprint path, which upgrades them on the same launch.
        return false;
    };
    let journal_matches = read_mutation_journal(instance_dir)
        .is_some_and(|journal| journal.generation == receipt_generation);
    if !journal_matches {
        return false;
    }
    let within_trust_window = chrono::DateTime::parse_from_rfc3339(recorded_at)
        .map(|timestamp| {
            chrono::Utc::now().signed_duration_since(timestamp.with_timezone(&chrono::Utc))
                <= JOURNAL_TRUST_MAX_AGE
        })
        .unwrap_or(false);
    within_trust_window && snapshot_manifest_path(instance_dir, snapshot_id).is_file()
}

#[derive(Serialize, Deserialize)]
struct SnapshotManifest {
    #[serde(default = "legacy_snapshot_schema_version")]
    schema_version: u32,
    snapshot: Snapshot,
    files: Vec<SnapshotFileEntry>,
    /// The roots this snapshot is authoritative over, recorded at capture.
    ///
    /// `None` for manifests written before [`SNAPSHOT_SCOPE_SCHEMA_VERSION`];
    /// those are restored with deliberately conservative coverage, because
    /// absence of a root from `files` cannot distinguish "not covered" from
    /// "covered and empty". See [`RestoreCoverage`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<Vec<SnapshotRoot>>,
    /// Content-store item ids the captured state names, so removing an item
    /// from the store can refuse while a snapshot still needs it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    content_refs: Vec<String>,
    /// State that is not a file, written into the snapshot as data. Generic
    /// game instances use it for their load-after rules, which live in the
    /// database rather than in the instance folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<serde_json::Value>,
}

/// Data a snapshot records beside its files.
#[derive(Debug, Clone, Default)]
pub struct SnapshotAux {
    /// Content-store item ids the captured state names.
    pub content_refs: Vec<String>,
    /// State that is not a file (for example, database rows).
    pub state: Option<serde_json::Value>,
}

/// What a covered root looked like when the snapshot was taken.
///
/// `files` alone cannot express this: a root with no file entries is
/// indistinguishable from a root that was not captured at all, and an empty
/// directory is indistinguishable from one that did not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RootState {
    /// The root did not exist. Restoring removes it.
    Absent,
    Directory,
    File,
}

/// One root covered by a snapshot, and the state restore should reproduce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRoot {
    pub name: String,
    pub state: RootState,
}

/// The roots a restore is allowed to touch.
///
/// Coverage is taken from the snapshot itself, never from the running build's
/// tracked-entry list: adding a root to the default scope in a later release
/// must not retroactively give an old snapshot authority to delete it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RestoreCoverage {
    /// Schema v4+. The snapshot is authoritative over exactly these roots,
    /// including the ones it records as absent.
    Exact(Vec<SnapshotRoot>),
    /// Legacy manifests and ZIPs, which did not record their scope. Only
    /// roots with actual recorded content are replaced; every other root is
    /// preserved, because absence is not evidence that deletion was intended.
    LegacyPartial(Vec<SnapshotRoot>),
}

impl RestoreCoverage {
    fn roots(&self) -> &[SnapshotRoot] {
        match self {
            RestoreCoverage::Exact(roots) | RestoreCoverage::LegacyPartial(roots) => roots,
        }
    }

    fn is_exact(&self) -> bool {
        matches!(self, RestoreCoverage::Exact(_))
    }
}

/// Whether a restore reproduced the captured state exactly, or could only
/// guarantee that it did not destroy anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestoreCoverageKind {
    /// The snapshot recorded its own scope; covered roots now match it
    /// exactly and uncovered roots were left alone.
    Exact,
    /// A pre-v4 snapshot. Roots with recorded content were replaced; roots
    /// whose coverage could not be established were preserved as they were.
    LegacyPartial,
}

/// What a restore actually did.
///
/// A pre-launch snapshot does not cover `saves/`, so restoring one cannot undo
/// world changes — it can only leave them alone. The caller needs to be able to
/// say which of those two promises it is making, so this is reported rather
/// than inferred from a label or a file count.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreOutcome {
    pub snapshot_id: String,
    pub coverage: RestoreCoverageKind,
    /// Roots the snapshot was authoritative over and that now match it.
    pub restored_roots: Vec<String>,
    /// Roots that exist in the instance but were outside coverage, and were
    /// therefore left exactly as they were.
    pub preserved_roots: Vec<String>,
    /// Set when the restore itself committed but housekeeping afterwards did
    /// not. Live state has already changed; this must not be reported as a
    /// failure, or the user will retry an operation that already succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_warning: Option<String>,
    /// Recovery material from an earlier interrupted restore that was
    /// preserved rather than deleted, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preserved_recovery_dir: Option<String>,
    /// The snapshot taken just before the restore (a generic game instance
    /// takes one), so the restore itself can be undone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_snapshot_id: Option<String>,
    /// Things the person restoring should know about what the restore did, in words they can read.
    /// A folder the snapshot covers but the game no longer declares is restored anyway and named
    /// here (MASTER_SPEC §32.7), never restored quietly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct SnapshotFileEntry {
    relative_path: String,
    size: u64,
    /// Snapshots written before schema v2 did not record hashes.  Keep the
    /// field optional so those recovery archives remain listable/restorable;
    /// restore computes the missing hash from the archive before mutation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    /// Schema v3 stores file contents in the shared content-addressed object
    /// store instead of duplicating them in every snapshot archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blob_sha256: Option<String>,
    /// A declared state file that did not exist when the snapshot was taken.
    /// Restoring removes it, rather than leaving a file the snapshot says was
    /// absent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub absent: bool,
}

/// One state file a game-instance snapshot records as data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotInputFile {
    pub relative_path: String,
    /// `None` means the file did not exist.
    pub contents: Option<Vec<u8>>,
}

fn legacy_snapshot_schema_version() -> u32 {
    1
}

pub(crate) fn snapshots_dir(instance_dir: &Path) -> PathBuf {
    instance_dir.join(".agora_snapshots")
}

pub(crate) fn snapshot_manifest_path(instance_dir: &Path, id: &str) -> PathBuf {
    snapshots_dir(instance_dir).join(format!("{id}.json"))
}

fn snapshot_fingerprint_path(instance_dir: &Path, id: &str) -> PathBuf {
    snapshots_dir(instance_dir).join(format!("{id}.fingerprint"))
}

fn live_file_index_cache_path(instance_dir: &Path) -> PathBuf {
    snapshots_dir(instance_dir).join("live-file-index.json")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LiveFileIndexCache {
    schema_version: u32,
    entries: Vec<LiveFileIndexEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LiveFileIndexEntry {
    relative_path: String,
    size: u64,
    modified_ns: u128,
    file_identity: Option<String>,
    sha256: String,
}

/// The object store is shared by instances belonging to the same app data
/// root. Tests and callers that pass a standalone directory still get a
/// sibling object store, while normal instances resolve to `<app>/snapshot-objects`.
pub(crate) fn snapshot_objects_dir(instance_dir: &Path) -> PathBuf {
    crate::content_store::migrate::legacy_root(&snapshot_store_paths(instance_dir))
}

/// The app data root a live instance belongs to. Shared stores and the trash
/// roots are siblings of `instances/`, so the same derivation serves every scan
/// that starts from an instance directory alone.
fn snapshot_app_root(instance_dir: &Path) -> PathBuf {
    let instances_root = instance_dir.parent().unwrap_or(instance_dir);
    if instances_root
        .file_name()
        .is_some_and(|name| name == "instances")
    {
        instances_root
            .parent()
            .unwrap_or(instances_root)
            .to_path_buf()
    } else {
        instances_root.to_path_buf()
    }
}

/// The paths a capture writes through: the shared object store, the lock files and the owner
/// records all belong to the app data root the instance is in.
pub(crate) fn snapshot_store_paths(instance_dir: &Path) -> AppPaths {
    AppPaths::from_root(snapshot_app_root(instance_dir))
}

/// The legacy `snapshot-objects` location of one blob. Nothing writes here any more: it is read
/// until B3b has moved what is here into the content store.
pub(crate) fn snapshot_blob_path(instance_dir: &Path, hash: &str) -> PathBuf {
    snapshot_objects_dir(instance_dir)
        .join(&hash[..2.min(hash.len())])
        .join(hash)
}

/// Where a snapshot blob's bytes are: the one content store first, then the legacy
/// `snapshot-objects` store until it has been migrated (MASTER_SPEC §32.8).
///
/// A location counts only when it can be trusted. The content store is judged by its own rule — an
/// object it protected, of the recorded size — which is the rule `content_store::read_object_bytes`
/// applies; the legacy store is judged by its receipt or a full hash, exactly as before. A caller
/// that reads the bytes then verifies them again as it always has, so this only chooses the place.
pub(crate) fn snapshot_blob_source(
    instance_dir: &Path,
    hash: &str,
    size: u64,
) -> Result<Option<PathBuf>, String> {
    let paths = snapshot_store_paths(instance_dir);
    let canonical_hash = hash.to_ascii_lowercase();
    let content = paths.content_object_path(&canonical_hash);
    if content_blob_is_trustworthy(&content, size, &canonical_hash)? {
        return Ok(Some(content));
    }
    if crate::content_store::migrate::legacy_store_active(&paths) {
        let legacy = snapshot_blob_path(instance_dir, hash);
        if legacy_blob_metadata(&paths, &legacy)?.is_some() {
            let receipt_path = crate::artifact_receipt::receipt_path(&legacy);
            let receipt =
                snapshot_object_check(&receipt_path, fs::symlink_metadata(&receipt_path))?
                    .is_some_and(|entry| {
                        entry.is_file() && !agora_game_api::is_a_reparse_point(&entry)
                    })
                    && crate::artifact_receipt::is_verified(
                        &legacy,
                        "sha256",
                        hash,
                        i64::try_from(size).ok(),
                    );
            if receipt
                || snapshot_object_check(&legacy, check_blob_file(&legacy, hash, size))?
                    == Some(true)
            {
                return Ok(Some(legacy));
            }
        }
    }
    // Migration may have published the object after the first lookup.
    Ok(content_blob_is_trustworthy(&content, size, &canonical_hash)?.then_some(content))
}

fn content_blob_is_trustworthy(path: &Path, size: u64, hash: &str) -> Result<bool, String> {
    use crate::content_store::ContentError;

    match crate::content_store::object_is_trustworthy(path, size, hash) {
        Ok(verified) => Ok(verified),
        Err(ContentError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "could not check snapshot object {}: {error}",
            path.display()
        )),
    }
}

fn snapshot_object_check<T>(path: &Path, result: std::io::Result<T>) -> Result<Option<T>, String> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "could not check snapshot object {}: {error}",
            path.display()
        )),
    }
}

fn legacy_blob_metadata(paths: &AppPaths, blob: &Path) -> Result<Option<fs::Metadata>, String> {
    let root = crate::content_store::migrate::legacy_root(paths);
    let Some(shard) = blob.parent() else {
        return Ok(None);
    };
    if crate::content_store::migrate::object_name(&root, blob).is_none() {
        return Ok(None);
    }
    for directory in [root.as_path(), shard] {
        let Some(entry) = snapshot_object_check(directory, fs::symlink_metadata(directory))? else {
            return Ok(None);
        };
        if !entry.is_dir() || agora_game_api::is_a_reparse_point(&entry) {
            return Ok(None);
        }
    }
    Ok(snapshot_object_check(blob, fs::symlink_metadata(blob))?
        .filter(|entry| entry.is_file() && !agora_game_api::is_a_reparse_point(entry)))
}

/// Legacy v1/v2 snapshots are retained as ZIPs and remain readable.
pub(crate) fn snapshot_zip_path(instance_dir: &Path, id: &str) -> PathBuf {
    snapshots_dir(instance_dir).join(format!("{id}.zip"))
}

/// Where a restore keeps the instance's own files until it commits.
pub(crate) const PRE_RESTORE_DIR: &str = ".agora_pre_restore";
/// A restore's journal, in the instance folder.
pub(crate) const RESTORE_JOURNAL_FILE: &str = ".agora_restore_journal.json";

pub(crate) fn pre_restore_dir(instance_dir: &Path) -> PathBuf {
    instance_dir.join(PRE_RESTORE_DIR)
}

/// Whether the instance at `instance_dir` holds anything an interrupted restore leaves: its
/// journal, its marker or its backup folder (or something there that cannot be examined, which is
/// settled or refused, never skipped).
pub(crate) fn has_interrupted_restore(instance_dir: &Path) -> bool {
    [
        restore_journal_path(instance_dir),
        instance_dir.join(RESTORE_MARKER),
        pre_restore_dir(instance_dir),
    ]
    .iter()
    .any(|path| {
        !matches!(
            fs::symlink_metadata(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
    })
}

/// Return the file index stored in a snapshot. Modern immutable manifests use
/// their recorded hashes without rereading every object blob; restore still
/// verifies object bytes before mutation. Legacy entries with no recorded hash
/// are hashed from their archive bytes. This is also the
/// shared input for LKG/drift comparisons, ensuring both sides use the same
/// `mods/foo.jar` path format and the same tracked-entry set.
pub fn snapshot_file_index(
    instance_dir: &Path,
    snapshot_id: &str,
) -> Result<Vec<crate::lkg::FileEntry>, String> {
    validate_snapshot_id(snapshot_id)?;
    let manifest_path = snapshot_manifest_path(instance_dir, snapshot_id);
    if manifest_path.is_file() {
        let manifest = read_manifest_file(&manifest_path, snapshot_id)?;
        let mut result = Vec::with_capacity(manifest.files.len());
        let mut seen = HashSet::new();
        for indexed in &manifest.files {
            if indexed.absent {
                continue;
            }
            validate_relative_path(&indexed.relative_path)?;
            if !seen.insert(indexed.relative_path.clone()) {
                return Err(format!(
                    "snapshot manifest contains duplicate path {}",
                    indexed.relative_path
                ));
            }
            let blob_hash = indexed
                .blob_sha256
                .as_deref()
                .or(indexed.sha256.as_deref())
                .ok_or_else(|| {
                    format!(
                        "snapshot manifest has no content hash for {}",
                        indexed.relative_path
                    )
                })?;
            validate_blob_hash(blob_hash)?;
            result.push(crate::lkg::FileEntry {
                path: indexed.relative_path.clone(),
                sha256: indexed
                    .sha256
                    .clone()
                    .unwrap_or_else(|| blob_hash.to_string()),
                size: indexed.size,
            });
        }
        result.sort_by(|a, b| a.path.cmp(&b.path));
        return Ok(result);
    }

    let zip_path = snapshot_zip_path(instance_dir, snapshot_id);
    let file = fs::File::open(&zip_path)
        .map_err(|e| format!("failed to open snapshot {snapshot_id}: {e}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("failed to read snapshot zip: {e}"))?;
    let manifest = read_manifest(&mut archive, snapshot_id)?;

    let mut result = Vec::with_capacity(manifest.files.len());
    let mut seen = HashSet::new();
    for indexed in &manifest.files {
        validate_relative_path(&indexed.relative_path)?;
        if !seen.insert(indexed.relative_path.clone()) {
            return Err(format!(
                "snapshot manifest contains duplicate path {}",
                indexed.relative_path
            ));
        }
        let mut entry = archive.by_name(&indexed.relative_path).map_err(|e| {
            format!(
                "snapshot file {} is missing from archive: {e}",
                indexed.relative_path
            )
        })?;
        let mut contents = Vec::new();
        entry
            .read_to_end(&mut contents)
            .map_err(|e| format!("failed to read {}: {e}", indexed.relative_path))?;
        if contents.len() as u64 != indexed.size {
            return Err(format!(
                "snapshot size mismatch for {}",
                indexed.relative_path
            ));
        }
        let actual = sha256_hex(&contents);
        if let Some(expected) = &indexed.sha256 {
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "snapshot hash mismatch for {}",
                    indexed.relative_path
                ));
            }
        }
        result.push(crate::lkg::FileEntry {
            path: indexed.relative_path.clone(),
            sha256: actual,
            size: indexed.size,
        });
    }
    result.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(result)
}

/// One file a snapshot records, including a declared file the instance did not
/// have. Backup export needs the absent entries: restoring them is what removes
/// a file the captured state did not contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotFileView {
    pub relative_path: String,
    pub size: u64,
    pub sha256: Option<String>,
    pub absent: bool,
}

/// Every file entry a snapshot records, absent ones included, in path order.
pub fn snapshot_file_entries(
    instance_dir: &Path,
    snapshot_id: &str,
) -> Result<Vec<SnapshotFileView>, String> {
    validate_snapshot_id(snapshot_id)?;
    let manifest_path = snapshot_manifest_path(instance_dir, snapshot_id);
    if manifest_path.is_file() {
        let manifest = read_manifest_file(&manifest_path, snapshot_id)?;
        let mut result = Vec::with_capacity(manifest.files.len());
        let mut seen = HashSet::new();
        for indexed in &manifest.files {
            validate_relative_path(&indexed.relative_path)?;
            if !seen.insert(indexed.relative_path.clone()) {
                return Err(format!(
                    "snapshot manifest contains duplicate path {}",
                    indexed.relative_path
                ));
            }
            if !indexed.absent {
                let hash = indexed
                    .blob_sha256
                    .as_deref()
                    .or(indexed.sha256.as_deref())
                    .ok_or_else(|| {
                        format!(
                            "snapshot manifest has no content hash for {}",
                            indexed.relative_path
                        )
                    })?;
                validate_blob_hash(hash)?;
            }
            result.push(SnapshotFileView {
                relative_path: indexed.relative_path.clone(),
                size: indexed.size,
                sha256: indexed
                    .sha256
                    .clone()
                    .or_else(|| indexed.blob_sha256.clone()),
                absent: indexed.absent,
            });
        }
        result.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        return Ok(result);
    }

    // Legacy ZIP snapshots cannot record an absent file: every entry in the
    // archive is a file that existed.
    snapshot_file_index(instance_dir, snapshot_id).map(|entries| {
        entries
            .into_iter()
            .map(|entry| SnapshotFileView {
                relative_path: entry.path,
                size: entry.size,
                sha256: Some(entry.sha256),
                absent: false,
            })
            .collect()
    })
}

/// The non-file state a snapshot recorded, and the content-store item ids its
/// captured state names. A legacy ZIP or an older manifest records neither.
pub fn snapshot_aux(instance_dir: &Path, snapshot_id: &str) -> Result<SnapshotAux, String> {
    validate_snapshot_id(snapshot_id)?;
    let manifest_path = snapshot_manifest_path(instance_dir, snapshot_id);
    if manifest_path.is_file() {
        let manifest = read_manifest_file(&manifest_path, snapshot_id)?;
        return Ok(SnapshotAux {
            content_refs: manifest.content_refs,
            state: manifest.state,
        });
    }
    let zip_path = snapshot_zip_path(instance_dir, snapshot_id);
    let file = fs::File::open(&zip_path)
        .map_err(|e| format!("failed to open snapshot {snapshot_id}: {e}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("failed to read snapshot zip: {e}"))?;
    let manifest = read_manifest(&mut archive, snapshot_id)?;
    Ok(SnapshotAux {
        content_refs: manifest.content_refs,
        state: manifest.state,
    })
}

/// Scan the current live state using the exact same tracked paths as snapshot
/// creation.  Paths always use forward slashes, even on Windows.
pub fn live_file_index(
    instance_dir: &Path,
    entries: &[&str],
) -> Result<Vec<crate::lkg::FileEntry>, String> {
    let mut result = Vec::new();
    for entry_name in entries {
        let path = instance_dir.join(entry_name);
        if path.is_file() {
            let contents =
                fs::read(&path).map_err(|e| format!("failed to read live {entry_name}: {e}"))?;
            result.push(crate::lkg::FileEntry {
                path: (*entry_name).to_string(),
                sha256: sha256_hex(&contents),
                size: contents.len() as u64,
            });
        } else if path.is_dir() {
            walk_and_hash(&path, entry_name, &mut result)?;
        }
    }
    result.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(result)
}

/// Build a metadata-only identity for the tracked live state.  This is used
/// only to decide whether the last exact snapshot can be reused; whenever the
/// receipt is absent or differs, callers fall back to [`live_file_index`].
pub fn live_metadata_fingerprint(instance_dir: &Path, entries: &[&str]) -> Result<String, String> {
    live_metadata_fingerprint_scoped(instance_dir, entries)
}

/// [`live_metadata_fingerprint`] restricted to an explicit tracked-entry set
/// (e.g. the pre-launch set that excludes world data).
pub fn live_metadata_fingerprint_scoped(
    instance_dir: &Path,
    entries: &[&str],
) -> Result<String, String> {
    collect_live_file_metadata_with_fingerprint(instance_dir, entries)
        .map(|(_, fingerprint)| fingerprint)
}

/// Compare the current live state with a snapshot while reusing the durable
/// per-file index. Only files whose size, modification time, or platform file
/// identity changed are read and hashed. This is the launch-side comparison;
/// callers that explicitly request a full drift audit should continue using
/// live_file_index.
pub fn snapshot_matches_live_incremental(
    instance_dir: &Path,
    snapshot_id: &str,
    entries: &[&str],
) -> Result<bool, String> {
    snapshot_matches_live_incremental_scoped(instance_dir, snapshot_id, entries)
}

/// [`snapshot_matches_live_incremental`] restricted to an explicit
/// tracked-entry set. The reference side comes from the snapshot manifest, so
/// an old full-scope snapshot simply compares unequal against a pre-launch
/// scope and forces one replacement snapshot.
pub fn snapshot_matches_live_incremental_scoped(
    instance_dir: &Path,
    snapshot_id: &str,
    entries: &[&str],
) -> Result<bool, String> {
    validate_snapshot_id(snapshot_id)?;
    let reference = snapshot_file_index(instance_dir, snapshot_id)?;
    let reference = reference
        .into_iter()
        .map(|entry| (entry.path, (entry.sha256, entry.size)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let previous = read_live_file_index_cache(instance_dir).map(|entries| {
        entries
            .into_iter()
            .map(|entry| (entry.relative_path.clone(), entry))
            .collect::<std::collections::HashMap<_, _>>()
    });
    let current = collect_live_file_metadata(instance_dir, entries)?;
    let mut refreshed = Vec::with_capacity(current.len());
    let mut matches = current.len() == reference.len();

    for mut entry in current {
        let cached = previous.as_ref().and_then(|cache| {
            cache.get(&entry.relative_path).filter(|cached| {
                cached.size == entry.size
                    && cached.modified_ns == entry.modified_ns
                    && cached.file_identity == entry.file_identity
            })
        });
        let (hash, blob_valid) = if let Some(cached) = cached {
            (
                cached.sha256.clone(),
                snapshot_blob_is_available(instance_dir, &cached.sha256, cached.size)?,
            )
        } else {
            (hash_live_file(instance_dir, &entry.relative_path)?, true)
        };
        entry.sha256 = hash.clone();
        if !blob_valid {
            matches = false;
        }
        let reference_matches = match reference.get(&entry.relative_path) {
            Some((expected_hash, expected_size))
                if *expected_size == entry.size && expected_hash.eq_ignore_ascii_case(&hash) =>
            {
                snapshot_blob_is_available(instance_dir, expected_hash, *expected_size)?
            }
            _ => false,
        };
        if !reference_matches {
            matches = false;
        }
        refreshed.push(entry);
    }

    if matches {
        let refreshed_by_path = refreshed
            .iter()
            .map(|entry| {
                (
                    entry.relative_path.as_str(),
                    (entry.size, entry.sha256.as_str()),
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        for (path, (hash, size)) in &reference {
            let Some((entry_size, entry_hash)) = refreshed_by_path.get(path.as_str()) else {
                matches = false;
                break;
            };
            if *entry_size != *size || !entry_hash.eq_ignore_ascii_case(hash) {
                matches = false;
                break;
            }
        }
    }
    let _ = write_live_file_index_cache(instance_dir, refreshed);
    Ok(matches)
}

fn read_live_file_index_cache(instance_dir: &Path) -> Option<Vec<LiveFileIndexEntry>> {
    let bytes = fs::read(live_file_index_cache_path(instance_dir)).ok()?;
    let cache = serde_json::from_slice::<LiveFileIndexCache>(&bytes).ok()?;
    (cache.schema_version == LIVE_FILE_INDEX_SCHEMA_VERSION).then_some(cache.entries)
}

fn write_live_file_index_cache(
    instance_dir: &Path,
    entries: Vec<LiveFileIndexEntry>,
) -> Result<(), String> {
    let cache = LiveFileIndexCache {
        schema_version: LIVE_FILE_INDEX_SCHEMA_VERSION,
        entries,
    };
    let bytes = serde_json::to_vec(&cache)
        .map_err(|error| format!("failed to serialize live file index: {error}"))?;
    atomic_write(&live_file_index_cache_path(instance_dir), &bytes)
}

fn collect_live_file_metadata(
    instance_dir: &Path,
    entries: &[&str],
) -> Result<Vec<LiveFileIndexEntry>, String> {
    collect_live_file_metadata_with_fingerprint(instance_dir, entries).map(|(entries, _)| entries)
}

/// Enumerate the tracked tree once and produce both the durable file index and
/// the metadata fingerprint used by pre-launch reuse.
///
/// The previous implementation performed one traversal to create a snapshot
/// and a second traversal immediately afterward to create its reuse receipt.
/// On a cold Windows filesystem those duplicate directory walks dominate the
/// snapshot phase. Keeping both products on one traversal also avoids a second
/// metadata lookup for every file.
fn collect_live_file_metadata_with_fingerprint(
    instance_dir: &Path,
    entries: &[&str],
) -> Result<(Vec<LiveFileIndexEntry>, String), String> {
    let mut result = Vec::new();
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"agora-snapshot-metadata-v2");
    hasher.update(snapshot_scope_id(entries).as_bytes());

    for entry_name in entries {
        let path = instance_dir.join(entry_name);
        match fs::symlink_metadata(&path) {
            Ok(_) if crate::helpers::unsafe_filesystem_entry(&path) => {
                hasher.update(format!("unsupported:{entry_name}").as_bytes());
            }
            Ok(metadata) if metadata.is_file() => {
                append_metadata_record_from_metadata(&mut hasher, entry_name, &metadata);
                result.push(live_file_metadata_entry_from_metadata(
                    entry_name, &metadata,
                ));
            }
            Ok(metadata) if metadata.is_dir() => {
                append_metadata_record_from_metadata(&mut hasher, entry_name, &metadata);
                walk_file_metadata(&path, entry_name, &mut result, &mut hasher)?;
            }
            Ok(_) => {
                hasher.update(format!("unsupported:{entry_name}").as_bytes());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                hasher.update(format!("missing:{entry_name}").as_bytes());
            }
            Err(error) => {
                return Err(format!(
                    "failed to inspect tracked entry {}: {error}",
                    path.display()
                ));
            }
        }
    }
    result.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok((result, format!("{:x}", hasher.finalize())))
}

fn walk_file_metadata(
    directory: &Path,
    prefix: &str,
    result: &mut Vec<LiveFileIndexEntry>,
    hasher: &mut sha2::Sha256,
) -> Result<(), String> {
    let mut entries = fs::read_dir(directory)
        .map_err(|error| format!("failed to scan {}: {error}", directory.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("failed to scan {}: {error}", directory.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let relative = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        let file_type = entry
            .file_type()
            .map_err(|error| format!("failed to inspect {}: {error}", path.display()))?;
        // Preserve the old behaviour of ignoring symlinks and junctions
        // rather than following them outside the instance tree.
        if file_type.is_symlink() || crate::helpers::unsafe_filesystem_entry(&path) {
            continue;
        }
        let metadata = entry
            .metadata()
            .map_err(|error| format!("failed to inspect {}: {error}", path.display()))?;
        if file_type.is_dir() {
            append_metadata_record_from_metadata(hasher, &relative, &metadata);
            walk_file_metadata(&path, &relative, result, hasher)?;
        } else if file_type.is_file() {
            append_metadata_record_from_metadata(hasher, &relative, &metadata);
            result.push(live_file_metadata_entry_from_metadata(&relative, &metadata));
        }
    }
    Ok(())
}

fn live_file_metadata_entry_from_metadata(
    relative_path: &str,
    metadata: &fs::Metadata,
) -> LiveFileIndexEntry {
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    LiveFileIndexEntry {
        relative_path: relative_path.to_string(),
        size: metadata.len(),
        modified_ns,
        file_identity: metadata_file_identity(metadata),
        sha256: String::new(),
    }
}

fn append_metadata_record_from_metadata(
    hasher: &mut sha2::Sha256,
    relative: &str,
    metadata: &fs::Metadata,
) {
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    hasher.update((relative.len() as u64).to_le_bytes());
    hasher.update(relative.as_bytes());
    hasher.update([if metadata.is_dir() { 1 } else { 2 }]);
    hasher.update(metadata.len().to_le_bytes());
    hasher.update(modified_ns.to_le_bytes());
    #[cfg(unix)]
    {
        hasher.update(metadata.dev().to_le_bytes());
        hasher.update(metadata.ino().to_le_bytes());
    }
    #[cfg(windows)]
    hasher.update(metadata.creation_time().to_le_bytes());
}

#[cfg(unix)]
fn metadata_file_identity(metadata: &fs::Metadata) -> Option<String> {
    Some(format!("unix:{}:{}", metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn metadata_file_identity(metadata: &fs::Metadata) -> Option<String> {
    Some(format!(
        "windows:creation-time:{}",
        metadata.creation_time()
    ))
}

#[cfg(not(any(unix, windows)))]
fn metadata_file_identity(_metadata: &fs::Metadata) -> Option<String> {
    None
}

fn hash_live_file(instance_dir: &Path, relative_path: &str) -> Result<String, String> {
    let path = instance_dir.join(Path::new(relative_path));
    let contents =
        fs::read(&path).map_err(|error| format!("failed to read live {relative_path}: {error}"))?;
    Ok(sha256_hex(&contents))
}

fn snapshot_blob_is_available(instance_dir: &Path, hash: &str, size: u64) -> Result<bool, String> {
    if validate_blob_hash(hash).is_err() {
        return Ok(false);
    }
    Ok(snapshot_blob_source(instance_dir, hash, size)?.is_some())
}

/// Return the metadata receipt associated with a snapshot, if it is valid.
pub fn read_snapshot_metadata_fingerprint(
    instance_dir: &Path,
    snapshot_id: &str,
    entries: &[&str],
) -> Option<String> {
    read_snapshot_metadata_fingerprint_scoped(instance_dir, snapshot_id, entries)
}

/// Return a snapshot fingerprint only when it was created for the same
/// tracked-entry scope as the caller.
pub fn read_snapshot_metadata_fingerprint_scoped(
    instance_dir: &Path,
    snapshot_id: &str,
    entries: &[&str],
) -> Option<String> {
    let validated = read_snapshot_reuse_receipt(instance_dir, snapshot_id)?;
    let expected_scope = snapshot_scope_id(entries);
    (validated.scope_id.as_deref() == Some(expected_scope.as_str()))
        .then_some(validated.receipt.fingerprint)
}

/// Complete durable reuse receipt for a snapshot: the metadata fingerprint of
/// the live state at verification time, plus the mutation-journal generation
/// and recording timestamp that power O(1) pre-launch reuse.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotReuseReceipt {
    pub fingerprint: String,
    pub mutation_generation: Option<u64>,
    pub recorded_at: Option<String>,
}

#[derive(Debug, Clone)]
struct ValidatedSnapshotReuseReceipt {
    receipt: SnapshotReuseReceipt,
    scope_id: Option<String>,
}

fn read_snapshot_reuse_receipt(
    instance_dir: &Path,
    snapshot_id: &str,
) -> Option<ValidatedSnapshotReuseReceipt> {
    if validate_snapshot_id(snapshot_id).is_err() {
        return None;
    }
    let bytes = fs::read(snapshot_fingerprint_path(instance_dir, snapshot_id)).ok()?;
    let receipt: SnapshotMetadataFingerprint = serde_json::from_slice(&bytes).ok()?;
    if receipt.schema_version != LIVE_METADATA_FINGERPRINT_SCHEMA_VERSION
        || receipt.snapshot_id != snapshot_id
    {
        return None;
    }

    let manifest_path = snapshot_manifest_path(instance_dir, snapshot_id);
    if !crate::artifact_receipt::is_verified(
        &manifest_path,
        "sha256",
        &receipt.snapshot_manifest_sha256,
        None,
    ) {
        // Legacy or invalidated manifest receipt: pay for one full read, then
        // persist a metadata-bound verification receipt for future cold
        // launches. Normal launches never read/hash the large manifest again.
        let manifest_bytes = fs::read(&manifest_path).ok()?;
        if sha256_hex(&manifest_bytes) != receipt.snapshot_manifest_sha256 {
            return None;
        }
        let _ = crate::artifact_receipt::record_verified(
            &manifest_path,
            "sha256",
            &receipt.snapshot_manifest_sha256,
            None,
        );
    }

    Some(ValidatedSnapshotReuseReceipt {
        receipt: SnapshotReuseReceipt {
            fingerprint: receipt.fingerprint,
            mutation_generation: receipt.mutation_generation,
            recorded_at: receipt.recorded_at,
        },
        scope_id: receipt.scope_id,
    })
}

/// Persist the metadata identity for a snapshot.  Failure is reported to the
/// caller, but launch code may safely treat it as a cache miss on the next run.
/// The receipt also records the current mutation-journal generation and
/// timestamp so the next launch can reuse the snapshot in O(1).
pub fn write_snapshot_metadata_fingerprint(
    instance_dir: &Path,
    snapshot_id: &str,
    fingerprint: &str,
    entries: &[&str],
) -> Result<(), String> {
    write_snapshot_metadata_fingerprint_scoped(instance_dir, snapshot_id, fingerprint, entries)
}

/// Persist a reuse receipt bound to both the immutable snapshot manifest and
/// the exact tracked-entry scope used to produce its fingerprint.
pub fn write_snapshot_metadata_fingerprint_scoped(
    instance_dir: &Path,
    snapshot_id: &str,
    fingerprint: &str,
    entries: &[&str],
) -> Result<(), String> {
    validate_snapshot_id(snapshot_id)?;
    let manifest_path = snapshot_manifest_path(instance_dir, snapshot_id);
    let manifest_bytes = fs::read(&manifest_path)
        .map_err(|error| format!("failed to read snapshot manifest for fingerprint: {error}"))?;
    let snapshot_manifest_sha256 = sha256_hex(&manifest_bytes);
    // Ensure the journal exists so the recorded generation is stable across
    // launches; a fresh instance converges to O(1) reuse immediately.
    let mutation_generation = ensure_mutation_journal(instance_dir).ok();
    let receipt = SnapshotMetadataFingerprint {
        schema_version: LIVE_METADATA_FINGERPRINT_SCHEMA_VERSION,
        snapshot_id: snapshot_id.to_string(),
        fingerprint: fingerprint.to_string(),
        snapshot_manifest_sha256: snapshot_manifest_sha256.clone(),
        mutation_generation,
        recorded_at: Some(chrono::Utc::now().to_rfc3339()),
        scope_id: Some(snapshot_scope_id(entries)),
    };
    let bytes = serde_json::to_vec(&receipt)
        .map_err(|error| format!("failed to serialize snapshot fingerprint: {error}"))?;
    atomic_write(
        &snapshot_fingerprint_path(instance_dir, snapshot_id),
        &bytes,
    )?;
    // The manifest is immutable after publication. Record its verified state
    // so prelaunch_snapshot_is_reusable only needs metadata checks next time.
    let _ = crate::artifact_receipt::record_verified(
        &manifest_path,
        "sha256",
        &snapshot_manifest_sha256,
        None,
    );
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
struct SnapshotMetadataFingerprint {
    schema_version: u32,
    snapshot_id: String,
    fingerprint: String,
    snapshot_manifest_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mutation_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recorded_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope_id: Option<String>,
}

fn walk_and_hash(
    directory: &Path,
    prefix: &str,
    result: &mut Vec<crate::lkg::FileEntry>,
) -> Result<(), String> {
    let mut entries = fs::read_dir(directory)
        .map_err(|e| format!("failed to scan {}: {e}", directory.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to scan {}: {e}", directory.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_string();
        let relative = format!("{prefix}/{name}");
        let file_type = entry
            .file_type()
            .map_err(|e| format!("failed to inspect {}: {e}", entry.path().display()))?;
        if file_type.is_dir() {
            walk_and_hash(&entry.path(), &relative, result)?;
        } else if file_type.is_file() {
            let contents = fs::read(entry.path())
                .map_err(|e| format!("failed to read live {relative}: {e}"))?;
            result.push(crate::lkg::FileEntry {
                path: relative,
                sha256: sha256_hex(&contents),
                size: contents.len() as u64,
            });
        }
    }
    Ok(())
}

/// Create a snapshot of an instance directory.
///
/// New snapshots consist of a small immutable manifest under
/// `<instance_dir>/.agora_snapshots/<id>.json`. File contents are streamed once
/// into SHA-256 named objects in the shared snapshot object store. This avoids
/// Deflate CPU cost and lets unchanged files be reused by later snapshots.
/// Legacy ZIP snapshots are still understood by restore and listing.
///
/// The full [`TRACKED_ENTRIES`] scope (including `saves/`) is captured, which
/// is the right policy for install rollback points, imports, and explicit
/// backups. The mandatory pre-launch path should use
/// [`create_snapshot_scoped`] with [`PRELAUNCH_TRACKED_ENTRIES`] instead.
pub fn create_snapshot(
    instance_dir: &Path,
    label: Option<&str>,
    entries: &[&str],
) -> Result<Snapshot, String> {
    create_snapshot_with_origin(instance_dir, label, entries, SnapshotOrigin::Automatic)
}

/// [`create_snapshot`] recording why it was taken. Callers acting on a
/// person's request, or preserving a migration's pre-state, pass
/// [`SnapshotOrigin::User`] / [`SnapshotOrigin::Migration`] so automatic
/// snapshots never evict it.
pub fn create_snapshot_with_origin(
    instance_dir: &Path,
    label: Option<&str>,
    entries: &[&str],
    origin: SnapshotOrigin,
) -> Result<Snapshot, String> {
    create_snapshot_scoped_with_origin(instance_dir, label, entries, origin)
}

/// [`create_snapshot`] restricted to an explicit tracked-entry set.
pub fn create_snapshot_scoped(
    instance_dir: &Path,
    label: Option<&str>,
    entries: &[&str],
) -> Result<Snapshot, String> {
    create_snapshot_scoped_with_origin(instance_dir, label, entries, SnapshotOrigin::Automatic)
}

/// [`create_snapshot_scoped`] recording why it was taken.
pub fn create_snapshot_scoped_with_origin(
    instance_dir: &Path,
    label: Option<&str>,
    entries: &[&str],
    origin: SnapshotOrigin,
) -> Result<Snapshot, String> {
    create_snapshot_full(
        instance_dir,
        label,
        entries,
        origin,
        &SnapshotAux::default(),
    )
}

/// [`create_snapshot_scoped_with_origin`] that also records state which is not
/// a file, and the content-store items the captured state names.
pub fn create_snapshot_full(
    instance_dir: &Path,
    label: Option<&str>,
    entries: &[&str],
    origin: SnapshotOrigin,
    aux: &SnapshotAux,
) -> Result<Snapshot, String> {
    create_snapshot_full_with_pause(instance_dir, label, entries, origin, aux, None)
}

/// Where a capture can be paused, so a test can run a collection in the window between deciding to
/// reuse an object and publishing the manifest that names it (MASTER_SPEC §32.8). Production always
/// passes `None`.
pub(crate) type CapturePause = std::sync::Arc<dyn Fn() + Send + Sync>;

/// [`create_snapshot_full`] with a pause the test seam installs.
pub(crate) fn create_snapshot_full_with_pause(
    instance_dir: &Path,
    label: Option<&str>,
    entries: &[&str],
    origin: SnapshotOrigin,
    aux: &SnapshotAux,
    pause: Option<&CapturePause>,
) -> Result<Snapshot, String> {
    let id = uuid::Uuid::new_v4().to_string();
    // The store this capture writes through, decided once before the first folder exists.
    let paths = snapshot_store_paths(instance_dir);

    fs::create_dir_all(snapshots_dir(instance_dir))
        .map_err(|e| format!("failed to create snapshots dir: {e}"))?;

    let previous = read_live_file_index_cache(instance_dir)
        .unwrap_or_default()
        .into_iter()
        .map(|entry| (entry.relative_path.clone(), entry))
        .collect::<std::collections::BTreeMap<_, _>>();
    let (current, metadata_fingerprint) =
        collect_live_file_metadata_with_fingerprint(instance_dir, entries)?;

    // What every captured file's object will be, decided before anything is placed: the pending
    // record has to name all of them, or a collection running during the capture could free an
    // object between the file that reuses it and the manifest that publishes it.
    struct Planned {
        entry: LiveFileIndexEntry,
        sha256: String,
        size: u64,
        /// A new or changed file is staged and hashed once outside the store lock. Placement syncs
        /// it before rename. A file the cache says is unchanged needs no advance staging.
        staged: Option<crate::content_store::StagedObject>,
    }
    let mut planned: Vec<Planned> = Vec::with_capacity(current.len());
    for entry in current {
        let cached = previous.get(&entry.relative_path).filter(|cached| {
            cached.size == entry.size
                && cached.modified_ns == entry.modified_ns
                && cached.file_identity == entry.file_identity
        });
        match cached {
            // What the cache says is not the same question as what the store holds: the object may
            // have been collected since the cache was written, and this capture has published no
            // record yet. So the cache decides only what has to be staged; the store is asked
            // again, under its lock, before the capture leans on an object it did not place.
            Some(cached) => planned.push(Planned {
                entry,
                sha256: cached.sha256.clone(),
                size: cached.size,
                staged: None,
            }),
            None => {
                let source = instance_dir.join(Path::new(&entry.relative_path));
                let staged = crate::content_store::stage_object_from_file(&paths, &source)
                    .map_err(|e| e.to_string())?;
                if staged.size != entry.size {
                    return Err(format!(
                        "{} changed while it was being captured (the walk saw {} bytes, reading it \
                         got {}); take the snapshot again",
                        entry.relative_path, entry.size, staged.size
                    ));
                }
                planned.push(Planned {
                    entry,
                    sha256: staged.sha256.clone(),
                    size: staged.size,
                    staged: Some(staged),
                });
            }
        }
    }

    // The seam sits in the window the pending record exists to close: the capture has decided what
    // each file reuses or adds, and has not yet published the record that names those objects.
    if let Some(pause) = pause {
        pause();
    }

    let hashes: Vec<String> = planned.iter().map(|plan| plan.sha256.clone()).collect();
    let pending =
        crate::content_store::pending::begin_pending_use(&paths, &hashes, "snapshot capture")?;

    let mut files: Vec<SnapshotFileEntry> = Vec::with_capacity(planned.len());
    let mut live_index = Vec::with_capacity(planned.len());
    let mut total_size: u64 = 0;

    for plan in planned {
        let Planned {
            entry,
            sha256,
            size,
            staged,
        } = plan;
        match staged {
            Some(staged) => staged.place(&paths).map_err(|e| e.to_string())?,
            None => {
                // Nothing was staged, so this capture is reusing an object already in a store. Ask
                // the store, not the cache: a collection is free to have taken it before this
                // capture registered anything, and a manifest that names a blob nobody placed is a
                // restore that cannot happen. Placing it again is the answer.
                if !snapshot_blob_is_available(instance_dir, &sha256, size)? {
                    let source = instance_dir.join(Path::new(&entry.relative_path));
                    let (placed_hash, placed_size) =
                        crate::content_store::place_object_from_file(&paths, &source)
                            .map_err(|e| e.to_string())?;
                    if placed_hash != sha256 || placed_size != size {
                        return Err(format!(
                            "{} changed while it was being captured (expected {sha256} of {size} \
                             bytes, stored {placed_hash} of {placed_size}); take the snapshot again",
                            entry.relative_path
                        ));
                    }
                }
            }
        }
        let mut entry = entry;
        entry.sha256 = sha256.clone();
        files.push(SnapshotFileEntry {
            relative_path: entry.relative_path.clone(),
            size,
            sha256: Some(sha256.clone()),
            blob_sha256: Some(sha256),
            absent: false,
        });
        live_index.push(entry);
        total_size += size;
    }

    let snapshot = Snapshot {
        id: id.clone(),
        label: label.map(String::from),
        created_at: chrono::Utc::now().to_rfc3339(),
        file_count: files.len(),
        size_estimate: total_size,
        origin: Some(origin),
        unreadable: None,
    };

    let manifest = SnapshotManifest {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        snapshot: snapshot.clone(),
        files,
        scope: Some(capture_root_states(instance_dir, entries)?),
        content_refs: aux.content_refs.clone(),
        state: aux.state.clone(),
    };

    let manifest_json = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("failed to serialize manifest: {e}"))?;
    // The manifest names every object this capture reused or added, so publishing it and dropping
    // the pending record happen under one hold of the store lock: a collection sees the record or
    // the manifest, and never the moment in between.
    pending
        .published(|| atomic_write(&snapshot_manifest_path(instance_dir, &id), &manifest_json))?;
    let _ = write_live_file_index_cache(instance_dir, live_index);
    // Reuse the fingerprint produced by the same traversal that built the
    // snapshot. This removes the former second full tree walk.
    let _ = write_snapshot_metadata_fingerprint_scoped(
        instance_dir,
        &id,
        &metadata_fingerprint,
        entries,
    );
    mark_snapshot_ready(instance_dir)?;
    Ok(snapshot)
}

/// Create a snapshot whose entries are declared state files supplied as data,
/// rather than a walk of the instance's folders.
///
/// Generic game instances use this: a state file may live beside content
/// (Cyberpunk's `mods/modlist.txt`), so capturing its folder would also copy
/// mod bytes. The contents land in the same object store and manifest a walked
/// snapshot uses.
///
/// `folders` names the scope entries that are folders (the folders the game's package declares,
/// plus the shared loadout store). Every other captured path is recorded as the file it is, so a
/// snapshot of `user/Plugins.txt` records that file and not the folder `user` around it: a restore
/// of a folder owns everything in it, including files the game never declared (MASTER_SPEC §32.7).
pub fn create_snapshot_from_data(
    instance_dir: &Path,
    label: Option<&str>,
    files: &[SnapshotInputFile],
    origin: SnapshotOrigin,
    aux: &SnapshotAux,
    folders: &[&str],
) -> Result<Snapshot, String> {
    let id = uuid::Uuid::new_v4().to_string();
    // The store this capture writes through, decided once before the first folder exists.
    let paths = snapshot_store_paths(instance_dir);
    fs::create_dir_all(snapshots_dir(instance_dir))
        .map_err(|e| format!("failed to create snapshots dir: {e}"))?;

    let mut entries = Vec::with_capacity(files.len());
    let mut total_size = 0u64;
    // The bytes are in hand, so every hash is known before the first object lands: one pending
    // record covers them all until the manifest that names them is published.
    let hashes: Vec<String> = files
        .iter()
        .filter_map(|file| file.contents.as_deref())
        .map(sha256_hex)
        .collect();
    let pending =
        crate::content_store::pending::begin_pending_use(&paths, &hashes, "snapshot capture")?;
    let mut roots: std::collections::BTreeMap<String, RootState> =
        std::collections::BTreeMap::new();
    for file in files {
        validate_relative_path(&file.relative_path)?;
        let first = file
            .relative_path
            .split('/')
            .next()
            .unwrap_or_default()
            .to_string();
        // What the snapshot recorded is what it captured: a declared folder as that folder, and a
        // mapped file as the file itself. Recording `user` for a captured `user/Plugins.txt` would
        // claim a folder the game never declared, and everything else in it becomes something the
        // restore — and its undo — own. `folders` are the declarations, so a plain comparison of
        // the first component is exact enough: the same definition supplies both strings.
        let (name, state) = if folders.iter().any(|folder| *folder == first) {
            (first, RootState::Directory)
        } else {
            (file.relative_path.clone(), RootState::File)
        };
        roots.entry(name).or_insert(state);
        match &file.contents {
            Some(bytes) => {
                let (hash, size) = crate::content_store::place_object_from_bytes(&paths, bytes)
                    .map_err(|e| e.to_string())?;
                total_size += size;
                entries.push(SnapshotFileEntry {
                    relative_path: file.relative_path.clone(),
                    size,
                    sha256: Some(hash.clone()),
                    blob_sha256: Some(hash),
                    absent: false,
                });
            }
            None => entries.push(SnapshotFileEntry {
                relative_path: file.relative_path.clone(),
                size: 0,
                sha256: None,
                blob_sha256: None,
                absent: true,
            }),
        }
    }
    let scope = roots
        .into_iter()
        .map(|(name, state)| SnapshotRoot { name, state })
        .collect();
    let snapshot = Snapshot {
        id: id.clone(),
        label: label.map(String::from),
        created_at: chrono::Utc::now().to_rfc3339(),
        file_count: entries.iter().filter(|entry| !entry.absent).count(),
        size_estimate: total_size,
        origin: Some(origin),
        unreadable: None,
    };
    let manifest = SnapshotManifest {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        snapshot: snapshot.clone(),
        files: entries,
        scope: Some(scope),
        content_refs: aux.content_refs.clone(),
        state: aux.state.clone(),
    };
    let manifest_json = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("failed to serialize manifest: {e}"))?;
    pending
        .published(|| atomic_write(&snapshot_manifest_path(instance_dir, &id), &manifest_json))?;
    mark_snapshot_ready(instance_dir)?;
    Ok(snapshot)
}

/// Restore a snapshot created by [`create_snapshot_from_data`]: verify every
/// blob first, then write each declared file atomically. A file the snapshot
/// recorded as absent is removed.
///
/// This is the data-snapshot mechanism and it stays file-level on purpose: a generic game's state
/// files live beside content, so the files of a declared folder are restored one by one and a file
/// created since the capture is left alone. Whole-root snapshots go through
/// [`restore_snapshot`], which replaces whole folders (MASTER_SPEC §32.7).
pub fn restore_snapshot_data(
    instance_dir: &Path,
    snapshot_id: &str,
) -> Result<Vec<String>, String> {
    restore_snapshot_data_with(instance_dir, snapshot_id, &|_, _| Ok(None))
}

/// How a restore writes one file: the snapshot's own bytes, or what the caller says instead.
///
/// A restore is the only writer of the live files it replaces, so a caller that must never let a
/// stale value reach the disk — an instance's pin after a restore, MASTER_SPEC §32.8 — hands in a
/// function that says what that file holds. Returning `None` writes the snapshot's bytes, and the
/// bytes handed in are always the verified snapshot bytes, so an override changes what is written
/// and not what was checked.
pub type RestoreFileOverride<'a> = dyn Fn(&str, &[u8]) -> Result<Option<Vec<u8>>, String> + 'a;

/// [`restore_snapshot_data`] with one file's contents overridden as it is written, so there is no
/// moment at which the disk holds the value the caller refuses to keep.
pub fn restore_snapshot_data_with(
    instance_dir: &Path,
    snapshot_id: &str,
    overridden: &RestoreFileOverride<'_>,
) -> Result<Vec<String>, String> {
    validate_snapshot_id(snapshot_id)?;
    let manifest_path = snapshot_manifest_path(instance_dir, snapshot_id);
    // Fail closed (§32.13): only "the operating system said not found" means this is not a data
    // snapshot. A path that cannot be examined is its own error.
    match agora_game_api::probe(&manifest_path) {
        agora_game_api::Probe::Present(_) => {}
        agora_game_api::Probe::Absent => {
            return Err(format!("snapshot {snapshot_id} is not a data snapshot"))
        }
        agora_game_api::Probe::CantTell(error) => {
            return Err(format!(
                "cannot tell what is at {}, so this snapshot cannot be restored: {error}",
                manifest_path.display()
            ))
        }
    }
    let manifest = read_manifest_file(&manifest_path, snapshot_id)?;
    let mut staged: Vec<(&SnapshotFileEntry, Vec<u8>)> = Vec::new();
    for entry in &manifest.files {
        validate_relative_path(&entry.relative_path)?;
        if entry.absent {
            continue;
        }
        let blob_hash = entry
            .blob_sha256
            .as_deref()
            .or(entry.sha256.as_deref())
            .ok_or_else(|| {
                format!(
                    "snapshot manifest has no content hash for {}",
                    entry.relative_path
                )
            })?;
        validate_blob_hash(blob_hash)?;
        let blob_path = snapshot_blob_source(instance_dir, blob_hash, entry.size)?.ok_or_else(|| {
            format!(
                "failed to open snapshot object for {}: no object store holds {blob_hash} of {} bytes whose bytes match the hash (missing, or a hash mismatch)",
                entry.relative_path, entry.size
            )
        })?;
        let bytes = fs::read(&blob_path).map_err(|e| {
            format!(
                "failed to open snapshot object for {}: {e}",
                entry.relative_path
            )
        })?;
        if bytes.len() as u64 != entry.size {
            return Err(format!(
                "snapshot size mismatch for {}",
                entry.relative_path
            ));
        }
        if !sha256_hex(&bytes).eq_ignore_ascii_case(blob_hash) {
            return Err(format!(
                "snapshot hash mismatch for {}: object is corrupted or modified",
                entry.relative_path
            ));
        }
        staged.push((entry, bytes));
    }

    let mut restored = Vec::with_capacity(manifest.files.len());
    for (entry, bytes) in staged {
        // The write goes through the strict path rules: a folder on the way that a link has
        // replaced since the capture refuses the write instead of landing outside the instance
        // (MASTER_SPEC §32.3, §32.7).
        let live = live_target(instance_dir, &entry.relative_path)?;
        let bytes = match overridden(&entry.relative_path, &bytes)? {
            Some(replaced) => replaced,
            None => bytes,
        };
        if let Some(parent) = live.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        atomic_write(&live, &bytes)?;
        restored.push(entry.relative_path.clone());
    }
    for entry in &manifest.files {
        if !entry.absent {
            continue;
        }
        let live = live_target(instance_dir, &entry.relative_path)?;
        // Fail closed (§32.13): only "the operating system said not found" means there is nothing
        // to remove. A path that cannot be examined is its own error.
        match agora_game_api::probe(&live) {
            agora_game_api::Probe::Present(agora_game_api::PresentKind::Directory) => {
                return Err(format!(
                    "snapshot says {} was absent, but a folder is there",
                    entry.relative_path
                ))
            }
            agora_game_api::Probe::Present(_) => {
                fs::remove_file(&live)
                    .map_err(|e| format!("failed to remove {}: {e}", entry.relative_path))?;
            }
            agora_game_api::Probe::Absent => {}
            agora_game_api::Probe::CantTell(error) => {
                return Err(format!(
                    "failed to inspect {} while restoring: {error}",
                    entry.relative_path
                ))
            }
        }
        restored.push(entry.relative_path.clone());
    }
    Ok(restored)
}

/// Where a snapshot path belongs in the instance, checked against the strict path rules so a link
/// standing in for a folder on the way cannot take the write outside.
fn live_target(instance_dir: &Path, relative_path: &str) -> Result<PathBuf, String> {
    let strict =
        agora_game_api::StrictRelPath::new(relative_path.to_string()).map_err(|error| {
            format!(
                "the snapshot records '{relative_path}', which cannot be written: {}",
                error.reason
            )
        })?;
    agora_game_api::join_under(instance_dir, &strict)
        .map_err(|error| format!("refusing to restore '{relative_path}': {error}"))
}

pub(crate) fn blob_file_matches(path: &Path, expected_hash: &str, expected_size: u64) -> bool {
    matches!(
        check_blob_file(path, expected_hash, expected_size),
        Ok(true)
    )
}

fn check_blob_file(path: &Path, expected_hash: &str, expected_size: u64) -> std::io::Result<bool> {
    let file = fs::File::open(path)?;
    if file.metadata()?.len() != expected_size {
        return Ok(false);
    }
    let mut reader = BufReader::new(file);
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(expected_hash))
}

fn atomic_write(path: &Path, contents: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("snapshot metadata path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create snapshot metadata directory: {e}"))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("snapshot");
    let temp = parent.join(format!(
        ".{file_name}.{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));

    let write_result = (|| {
        let mut file = fs::File::create(&temp)
            .map_err(|e| format!("failed to create snapshot metadata: {e}"))?;
        file.write_all(contents)
            .map_err(|e| format!("failed to write snapshot metadata: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync snapshot metadata: {e}"))
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }

    crate::recovery::durable_rename(&temp, path, true).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("failed to commit snapshot metadata: {error}")
    })
}

/// Restore an instance to a snapshot.
///
/// The archive is completely extracted and hash-verified before any live file
/// is moved.  Tracked top-level entries are then exchanged with same-volume
/// renames.  If any exchange fails, every partially promoted snapshot entry is
/// displaced before the pre-restore entries are moved back, so rollback never
/// depends on renaming over a non-empty destination.
pub fn restore_snapshot(
    instance_dir: &Path,
    snapshot_id: &str,
    known_roots: &[&str],
) -> Result<RestoreOutcome, String> {
    restore_snapshot_impl(instance_dir, snapshot_id, known_roots, None)
}

/// The scope a restore of this snapshot would cover.
///
/// Callers use this to size an undo snapshot to the same roots the restore
/// will replace — copying worlds to undo a configuration-only restore is pure
/// cost — and to tell the user what the restore can and cannot promise.
pub fn restore_scope(instance_dir: &Path, snapshot_id: &str) -> Result<Vec<String>, String> {
    Ok(restore_scope_entries(instance_dir, snapshot_id)?
        .iter()
        .map(|entry| entry.name.clone())
        .collect())
}

/// [`restore_scope`] with what each entry is: a folder the game declares, or a file it maps.
///
/// The difference is what the notice needs — a recorded folder the game dropped and a recorded
/// file it dropped are told apart, and named as what they are (MASTER_SPEC §32.7).
pub fn restore_scope_entries(
    instance_dir: &Path,
    snapshot_id: &str,
) -> Result<Vec<SnapshotRoot>, String> {
    validate_snapshot_id(snapshot_id)?;
    let manifest_path = snapshot_manifest_path(instance_dir, snapshot_id);
    // Fail closed (§32.13): only "the operating system said not found" means this snapshot predates
    // manifests. A path that cannot be examined is its own error, not a fall back to the archive.
    let manifest = match agora_game_api::probe(&manifest_path) {
        agora_game_api::Probe::Present(_) => read_manifest_file(&manifest_path, snapshot_id)?,
        agora_game_api::Probe::Absent => {
            let file = fs::File::open(snapshot_zip_path(instance_dir, snapshot_id))
                .map_err(|e| format!("failed to open snapshot zip: {e}"))?;
            let mut archive = zip::ZipArchive::new(file)
                .map_err(|e| format!("failed to read snapshot zip: {e}"))?;
            read_manifest(&mut archive, snapshot_id)?
        }
        agora_game_api::Probe::CantTell(error) => {
            return Err(format!(
                "cannot tell what is at {}, so this snapshot's scope cannot be read: {error}",
                manifest_path.display()
            ))
        }
    };
    Ok(resolve_restore_coverage(&manifest)?.roots().to_vec())
}

/// The sentence that tells the user a restore put back state the game no longer declares.
///
/// The comparison is the scope question, so a recorded folder is owned by a declaration that is it
/// or holds it, and a recorded file by a declaration that names it or names the folder it lives in.
/// `None` means the declaration in force still owns it, or holds something inside it.
pub(crate) fn untracked_notice(
    declared: &[&str],
    entry: &SnapshotRoot,
    game: &str,
) -> Option<String> {
    if scope_contains(declared, &entry.name) {
        return None;
    }
    let what = match entry.state {
        RootState::Directory => "folder",
        RootState::File | RootState::Absent => "file",
    };
    Some(format!(
        "{what} '{}' is no longer tracked by {game}; restored from the snapshot anyway",
        entry.name
    ))
}

fn restore_snapshot_impl(
    instance_dir: &Path,
    snapshot_id: &str,
    known_roots: &[&str],
    fail_after_promotions: Option<usize>,
) -> Result<RestoreOutcome, String> {
    validate_snapshot_id(snapshot_id)?;
    let recovered = recover_interrupted_restore(instance_dir)?;
    let preserved_recovery_dir = recovered.kept.clone();
    let manifest_path = snapshot_manifest_path(instance_dir, snapshot_id);
    let zip_path = snapshot_zip_path(instance_dir, snapshot_id);
    // Fail closed (§32.13): only "the operating system said not found" means this snapshot is not
    // there. An unreadable location is its own answer, never "nothing found".
    let mut found = false;
    for path in [&manifest_path, &zip_path] {
        match agora_game_api::probe(path) {
            agora_game_api::Probe::Present(_) => found = true,
            agora_game_api::Probe::Absent => {}
            agora_game_api::Probe::CantTell(error) => {
                return Err(format!(
                "cannot tell what is at {}, so snapshot {snapshot_id} cannot be checked: {error}",
                path.display()
            ))
            }
        }
    }
    if !found {
        return Err(format!("snapshot {snapshot_id} not found"));
    }

    let restore_id = uuid::Uuid::new_v4().to_string();
    let extract_dir = instance_dir.join(format!(".agora_restore_extract_{restore_id}"));
    fs::create_dir_all(&extract_dir).map_err(|e| format!("failed to create extract dir: {e}"))?;

    // Everything below this point is validated before a single live file
    // moves: a corrupt blob or an out-of-scope path must leave the instance
    // untouched.
    let (manifest, extracted_files) =
        match extract_and_verify(instance_dir, snapshot_id, &extract_dir) {
            Ok(extracted) => extracted,
            Err(error) => {
                let _ = fs::remove_dir_all(&extract_dir);
                return Err(error);
            }
        };
    let coverage = match resolve_restore_coverage(&manifest) {
        Ok(coverage) => coverage,
        Err(error) => {
            let _ = fs::remove_dir_all(&extract_dir);
            return Err(error);
        }
    };

    // A manifest that records a file by path is a data snapshot (generic games). It is restored
    // file by file, on purpose: restoring it as whole folders would replace folders it does not
    // own. Refuse here rather than move a folder the snapshot never covered.
    if let Some(entry) = coverage.roots().iter().find(|root| root.name.contains('/')) {
        let _ = fs::remove_dir_all(&extract_dir);
        return Err(format!(
            "snapshot {snapshot_id} records the file '{}', so it is restored file by file, not as \
             whole folders",
            entry.name
        ));
    }

    let covered: Vec<String> = coverage
        .roots()
        .iter()
        .map(|root| root.name.clone())
        .collect();
    let original = capture_root_states(
        instance_dir,
        &covered.iter().map(String::as_str).collect::<Vec<_>>(),
    )?;

    let pre_dir = pre_restore_dir(instance_dir);
    // Fail closed (§32.13): a backup folder that cannot be examined is reported, not treated as
    // absent — the material in it may be the only copy of what a previous restore moved aside.
    match agora_game_api::probe(&pre_dir) {
        // recover_interrupted_restore has already dealt with any recognised
        // recovery material, so anything still here is unaccounted for.
        agora_game_api::Probe::Present(_) => {
            preserve_orphaned_recovery_dir(instance_dir, &pre_dir)?;
        }
        agora_game_api::Probe::Absent => {}
        agora_game_api::Probe::CantTell(error) => {
            return Err(format!(
                "cannot tell what is at {}, so this restore will not start over it: {error}",
                pre_dir.display()
            ))
        }
    }
    fs::create_dir_all(&pre_dir).map_err(|e| format!("failed to create pre-restore dir: {e}"))?;
    atomic_write(&pre_dir.join(PRE_RESTORE_OWNER_FILE), restore_id.as_bytes())
        .map_err(|e| format!("failed to write pre-restore owner marker: {e}"))?;

    // Write the ownership marker before the journal so every journal on disk has a matching
    // ownership proof from the moment it is created until after it is retired.
    let marker_path = instance_dir.join(RESTORE_MARKER);
    atomic_write(&marker_path, restore_id.as_bytes())
        .map_err(|e| format!("failed to write restore marker: {e}"))?;

    // The journal is durable before the first destructive step, so an
    // interruption at any point below can be reconstructed.
    let mut journal = RestoreJournal {
        schema_version: RESTORE_JOURNAL_SCHEMA_VERSION,
        restore_id: restore_id.clone(),
        snapshot_id: snapshot_id.to_string(),
        original: original.clone(),
        target: coverage.roots().to_vec(),
        committed: false,
        promoted: Vec::new(),
        backups: Vec::new(),
    };
    journal.write(instance_dir)?;
    // What a failure below has to make way for: every root moved aside or promoted so far.
    let displace = |promoted: &[String], moved: &[String]| -> Vec<String> {
        promoted.iter().chain(moved).cloned().collect()
    };

    // Every root the snapshot covers is replaced the same way — moved aside, then the captured
    // root promoted in its place — whatever the game declares today. A folder the game no longer
    // tracks belongs to the snapshot that captured it (MASTER_SPEC §32.7); giving it a second,
    // file-by-file restore is what left it half restored after an interruption, and what left a
    // failed pack update's files behind. What a restore may touch is the snapshot's recorded scope,
    // not the declaration in force, which only governs future captures.
    let staged_roots = snapshot_roots(&manifest);
    let mut moved_current = Vec::new();
    for entry_name in &covered {
        let src = instance_dir.join(entry_name);
        // Whether the root is there decides whether it is moved aside; "I could not look" is not
        // "it is not there" (§32.13), so an unreadable one stops the restore before anything moves.
        let present = match agora_game_api::probe(&src) {
            agora_game_api::Probe::Present(_) => true,
            agora_game_api::Probe::Absent => false,
            agora_game_api::Probe::CantTell(error) => {
                let rollback = undo_restore(
                    instance_dir,
                    &pre_dir,
                    &displace(&[], &moved_current),
                    &moved_current,
                    &journal.promoted,
                    &restore_id,
                );
                let _ = fs::remove_dir_all(&extract_dir);
                finish_rollback_records(instance_dir, &pre_dir, &rollback);
                return Err(combine_restore_error(
                    format!(
                        "cannot tell whether {entry_name} is there, so it was not replaced: {error}"
                    ),
                    rollback,
                ));
            }
        };
        if present {
            let dst = pre_dir.join(entry_name);
            let backup_result = entry_identity(&src)
                .map_err(|e| format!("cannot tell which file {entry_name} is: {e}"))
                .and_then(|identity| {
                    identity.ok_or_else(|| format!("{entry_name} vanished before backup"))
                })
                .and_then(|identity| {
                    journal.backups.push(BackupRoot {
                        name: entry_name.clone(),
                        identity,
                    });
                    journal.write(instance_dir)
                })
                .and_then(|()| move_entry(&src, &dst));
            if let Err(error) = backup_result {
                let rollback = undo_restore(
                    instance_dir,
                    &pre_dir,
                    &displace(&[], &moved_current),
                    &moved_current,
                    &journal.promoted,
                    &restore_id,
                );
                let _ = fs::remove_dir_all(&extract_dir);
                finish_rollback_records(instance_dir, &pre_dir, &rollback);
                return Err(combine_restore_error(
                    format!("failed to move current {entry_name} into backup: {error}"),
                    rollback,
                ));
            }
            moved_current.push(entry_name.clone());
        }
    }

    let mut promoted = Vec::new();
    for entry_name in &covered {
        // A covered root with no staged content is one the snapshot recorded
        // as absent. Moving it aside above already produced that state.
        if !staged_roots.contains(entry_name.as_str()) {
            continue;
        }

        let src = extract_dir.join(entry_name);
        let dst = instance_dir.join(entry_name);
        let root_prefix = format!("{entry_name}/");
        let root_files: Vec<PromotedFile> = extracted_files
            .iter()
            .filter(|file| {
                file.relative_path == *entry_name || file.relative_path.starts_with(&root_prefix)
            })
            .cloned()
            .collect();
        // The root is recorded (as the file on disk it is, together with its extracted file list
        // and hashes) before it is moved in, so a rollback after a crash never deletes player
        // edits inside a promoted folder.
        let promote_result = identity_of(&src)
            .map_err(|e| format!("cannot tell which file the staged {entry_name} is: {e}"))
            .and_then(|identity| {
                identity.ok_or_else(|| format!("the staged {entry_name} is not there"))
            })
            .and_then(|identity| {
                journal.promoted.push(PromotedRoot {
                    name: entry_name.clone(),
                    identity,
                    files: root_files,
                });
                journal.write(instance_dir)
            })
            .and_then(|()| {
                if fail_after_promotions == Some(promoted.len()) {
                    Err("injected restore promotion failure".to_string())
                } else {
                    move_entry(&src, &dst)
                }
            });
        if let Err(error) = promote_result {
            let rollback = undo_restore(
                instance_dir,
                &pre_dir,
                &displace(&promoted, &moved_current),
                &moved_current,
                &journal.promoted,
                &restore_id,
            );
            let _ = fs::remove_dir_all(&extract_dir);
            finish_rollback_records(instance_dir, &pre_dir, &rollback);
            return Err(combine_restore_error(
                format!("failed to promote restored {entry_name}: {error}"),
                rollback,
            ));
        }
        promoted.push(entry_name.clone());
    }

    // Commit. Past this line the restore has happened, and any later failure
    // is a cleanup problem rather than a restore failure.
    journal.committed = true;
    journal.write(instance_dir)?;

    let cleanup_warning = match finish_committed_restore(instance_dir, &journal) {
        Ok(finished) => finished.kept.map(|kept| {
            format!(
                "restore applied; what its backup folder held that its journal does not name \
                 was kept at {}",
                kept.display()
            )
        }),
        Err(error) => Some(error),
    };
    let _ = fs::remove_dir_all(&extract_dir);

    // Tracked roots that still exist but were outside this snapshot's
    // authority. `saves` lands here for every pre-launch snapshot, which is
    // exactly the fact the caller needs to surface.
    let mut preserved_roots: Vec<String> = known_roots
        .iter()
        .filter(|name| !covered.iter().any(|root| root == *name))
        .filter(|name| fs::symlink_metadata(instance_dir.join(name)).is_ok())
        .map(|name| (*name).to_string())
        .collect();
    preserved_roots.sort();

    Ok(RestoreOutcome {
        snapshot_id: snapshot_id.to_string(),
        coverage: if coverage.is_exact() {
            RestoreCoverageKind::Exact
        } else {
            RestoreCoverageKind::LegacyPartial
        },
        restored_roots: covered,
        preserved_roots,
        cleanup_warning,
        preserved_recovery_dir: preserved_recovery_dir.map(|path| path.display().to_string()),
        undo_snapshot_id: None,
        // The kept folder is `preserved_recovery_dir`; the roots an earlier rollback left in
        // place are said here.
        notices: recovery_notes(&RestoreRecovery {
            kept: None,
            left_in_place: recovered.left_in_place,
        }),
    })
}

/// Clear the transaction's own artefacts after a committed restore.
///
/// Reported separately from the restore result: if this fails the instance is
/// already restored, and telling the caller the restore failed would invite a
/// retry of an operation that has already succeeded.
///
/// Only backups proven to belong to this restore (by `.agora_pre_restore`'s owner marker and
/// `journal.backups` identities) are deleted: anything else in the backup folder is kept aside.
/// The journal is retired before removing the last ownership proof (`RESTORE_MARKER`).
fn finish_committed_restore(
    instance_dir: &Path,
    journal: &RestoreJournal,
) -> Result<RestoreRecovery, String> {
    crate::staged_apply::plain_directory(instance_dir).map_err(|e| e.to_string())?;
    let pre_dir = pre_restore_dir(instance_dir);
    let mut kept = Kept::new(instance_dir);
    if folder_present(&pre_dir)
        .map_err(|e| format!("restore applied, but backup cleanup failed: {e}"))?
    {
        verify_pre_restore_owner(&pre_dir, &journal.restore_id)
            .map_err(|e| format!("restore applied, but backup cleanup failed: {e}"))?;
        let recorded: Vec<&str> = journal
            .original
            .iter()
            .filter(|root| root.state != RootState::Absent)
            .map(|root| root.name.as_str())
            .collect();
        clear_pre_restore_folder(&pre_dir, &recorded, &journal.backups, &mut kept)
            .map_err(|e| format!("restore applied, but backup cleanup failed: {e}"))?;
    }
    // Invalidate old snapshot receipts and reviews before retiring the restore record.
    let _ = mark_instance_mutated(instance_dir);
    remove_record(&restore_journal_path(instance_dir))
        .map_err(|e| format!("restore applied, but journal cleanup failed: {e}"))?;
    remove_record(&instance_dir.join(RESTORE_MARKER))
        .map_err(|e| format!("restore applied, but marker cleanup failed: {e}"))?;
    Ok(kept.into_recovery())
}

/// Complete rollback from a process interruption before starting any new
/// restore. Only roots with an actual backup are displaced, so roots that had
/// not yet moved when the process stopped remain untouched.
/// Returns the path of any recovery material that was preserved rather than
/// consumed, so the caller can tell the user where it went.
///
/// The journal is evidence read from disk, not a plan to trust: every root it names must be one a
/// snapshot may have ([`validate_scope_root`]), and the marker beside it must name its restore.
/// Recovery moves only below a plain instance folder and between plain folders of its own; a link
/// in the place of one would carry its moves outside the instance. Any of these refuses before
/// anything moves.
pub(crate) fn recover_interrupted_restore(instance_dir: &Path) -> Result<RestoreRecovery, String> {
    let marker = instance_dir.join(RESTORE_MARKER);
    let pre_dir = pre_restore_dir(instance_dir);
    crate::staged_apply::plain_directory(instance_dir).map_err(|e| e.to_string())?;

    let Some(journal) = RestoreJournal::read(instance_dir)? else {
        let backup = folder_present(&pre_dir)?;
        // No journal. Either nothing was interrupted, or an older build was
        // interrupted and left a marker we cannot interpret.
        if !agora_game_api::probe(&marker).is_absent() {
            // A pre-journal marker records that *something* was in flight but
            // not what. Guessing here is what produced mixed states, so
            // preserve the evidence and refuse rather than improvise.
            let preserved = if backup {
                Some(preserve_orphaned_recovery_dir(instance_dir, &pre_dir)?)
            } else {
                None
            };
            fs::remove_file(&marker)
                .map_err(|e| format!("failed to clear legacy restore marker: {e}"))?;
            return Err(match preserved {
                Some(path) => format!(
                    "A previous restore was interrupted by an older version and its outcome cannot be determined. \
                     The recovery material was preserved at {} — check it before retrying.",
                    path.display()
                ),
                None => "A previous restore was interrupted by an older version and left no recovery material; \
                         the instance may be in a mixed state."
                    .to_string(),
            });
        }
        if backup {
            // An orphaned backup with no marker at all. The old code deleted
            // this. Under the pre-v4 restore bug it is where the instance's
            // only surviving worlds would be, so it is preserved instead.
            return Ok(RestoreRecovery {
                kept: Some(preserve_orphaned_recovery_dir(instance_dir, &pre_dir)?),
                left_in_place: Vec::new(),
            });
        }
        return Ok(RestoreRecovery::default());
    };

    let journal_path = restore_journal_path(instance_dir);
    let nothing_moved = |why: String| {
        format!(
            "the restore journal {} {why}, so the interrupted restore is not undone \
             automatically; nothing was moved",
            journal_path.display()
        )
    };
    // The restore id names the rollback's own folder, so it is a plain name too.
    if journal.restore_id.is_empty()
        || !journal
            .restore_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(nothing_moved(format!(
            "has the restore id {:?}, which is not one a restore writes",
            journal.restore_id
        )));
    }
    for name in journal
        .original
        .iter()
        .chain(&journal.target)
        .map(|root| &root.name)
        .chain(journal.promoted.iter().map(|root| &root.name))
        .chain(journal.backups.iter().map(|root| &root.name))
    {
        validate_scope_root(name).map_err(|error| nothing_moved(format!("names {error}")))?;
    }
    // The marker MUST be present as a plain file and name this restore: a missing marker cannot
    // prove ownership and needs a hand rather than being accepted silently.
    match fs::symlink_metadata(&marker) {
        Ok(meta) if meta.is_file() && !agora_game_api::is_a_reparse_point(&meta) => {}
        Ok(_) => {
            return Err(nothing_moved(format!(
                "has a marker {} that is not a plain file",
                marker.display()
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(nothing_moved(format!(
                "is missing its restore marker {}, so ownership cannot be verified",
                marker.display()
            )))
        }
        Err(error) => {
            return Err(nothing_moved(format!(
                "has a marker {} that cannot be examined ({error})",
                marker.display()
            )))
        }
    }
    match fs::read(&marker) {
        Ok(bytes) if bytes == journal.restore_id.as_bytes() => {}
        Ok(_) => {
            return Err(nothing_moved(format!(
                "belongs to restore {}, and the marker {} names another",
                journal.restore_id,
                marker.display()
            )))
        }
        Err(error) => {
            return Err(nothing_moved(format!(
                "has a marker {} that cannot be read ({error})",
                marker.display()
            )))
        }
    }
    let has_pre_dir = folder_present(&pre_dir).map_err(nothing_moved)?;
    if has_pre_dir {
        verify_pre_restore_owner(&pre_dir, &journal.restore_id).map_err(nothing_moved)?;
    }

    if journal.committed {
        // The restore landed; only cleanup was interrupted. Finishing it is
        // idempotent and must not touch live state.
        return finish_committed_restore(instance_dir, &journal);
    }

    // Uncommitted: undo it. `original` is authoritative, including for roots
    // that did not exist before the restore — those have no backup entry, and
    // one is removed only when the journal proves the restore promoted it.
    let promoted: Vec<String> = journal
        .original
        .iter()
        .filter(|root| {
            root.state == RootState::Absent
                // "Not found" is the only answer that means the root is not there to undo. An
                // unreadable one is treated as present, so rollback reports it rather than
                // silently leaving a promoted root in place (§32.13).
                && !agora_game_api::probe(instance_dir.join(&root.name)).is_absent()
        })
        .map(|root| root.name.clone())
        .collect();
    let mut backed_up: Vec<String> = Vec::new();
    for root in journal
        .original
        .iter()
        .filter(|root| root.state != RootState::Absent)
    {
        let backup_path = pre_dir.join(&root.name);
        match agora_game_api::probe(&backup_path) {
            agora_game_api::Probe::Present(_) => {
                if !backup_is_proven(&pre_dir, &root.name, &journal.backups)
                    .map_err(nothing_moved)?
                {
                    return Err(nothing_moved(format!(
                        "has a backup for '{}' without matching operation-bound proof",
                        root.name
                    )));
                }
                backed_up.push(root.name.clone());
            }
            // A root with no backup had not moved when the process stopped; nothing to put back.
            agora_game_api::Probe::Absent => {}
            agora_game_api::Probe::CantTell(error) => {
                return Err(format!(
                    "cannot tell whether the backup of '{}' is there, so the interrupted restore \
                     is not undone automatically: {error}",
                    root.name
                ))
            }
        }
    }
    let mut displace = promoted;
    displace.extend(backed_up.iter().cloned());

    let mut kept = Kept::new(instance_dir);
    rollback_restore(
        instance_dir,
        &pre_dir,
        &displace,
        &backed_up,
        &journal.promoted,
        &format!("interrupted-{}", journal.restore_id),
        &mut kept,
    )?;
    // Every backup went back: whatever the backup folder still holds is not the restore's.
    clear_pre_restore_folder(&pre_dir, &[], &[], &mut kept)
        .map_err(|e| format!("failed to clean recovered restore backup: {e}"))?;
    remove_record(&journal_path).map_err(|e| format!("failed to clear restore journal: {e}"))?;
    remove_record(&marker).map_err(|e| format!("failed to clear restore marker: {e}"))?;
    Ok(kept.into_recovery())
}

/// Whether the restore's own folder at `path` is there: a plain folder, or nothing. A link, a file
/// or a place that cannot be examined is refused, so recovery never moves anything through it.
fn folder_present(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Ok(metadata) if metadata.is_dir() && !agora_game_api::is_a_reparse_point(&metadata) => {
            Ok(true)
        }
        Ok(_) => Err(format!(
            "has {} as something other than a plain folder (a link, or a file), which recovery \
             does not write through",
            path.display()
        )),
        Err(error) => Err(format!(
            "cannot tell what is at {} ({error})",
            path.display()
        )),
    }
}

/// Move the entry `from` to `to`, never replacing anything at `to`, between folders that are both
/// plain (never links). The entry itself may be a link: it moves as one, its target untouched.
fn move_entry(from: &Path, to: &Path) -> Result<(), String> {
    for folder in [from.parent(), to.parent()].into_iter().flatten() {
        crate::staged_apply::plain_directory(folder).map_err(|e| e.to_string())?;
    }
    crate::recovery::durable_rename_no_replace(from, to)
        .map_err(|e| format!("could not move {} to {}: {e}", from.display(), to.display()))
}

/// Remove a record file; one that is already gone is fine.
fn remove_record(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        done => done,
    }
}

/// Which file on disk is at `path`, without following a link: `None` when nothing is there. A
/// restore promotes only plain folders and files it extracted, so anything else is an error.
fn identity_of(path: &Path) -> std::io::Result<Option<crate::recovery::PathIdentity>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
        Ok(metadata) if agora_game_api::is_a_reparse_point(&metadata) => Err(
            std::io::Error::other("a link is not a root a restore promotes"),
        ),
        Ok(metadata) if metadata.is_dir() => crate::recovery::path_identity(path),
        Ok(_) => Ok(crate::recovery::file_stamp(path)?.map(|stamp| stamp.identity)),
    }
}

/// Identity of an entry moved into `.agora_pre_restore` (links allowed as entries, never followed).
fn entry_identity(path: &Path) -> std::io::Result<Option<crate::recovery::PathIdentity>> {
    crate::recovery::entry_identity(path)
}

/// Verify `.agora_pre_restore` carries this restore's operation-bound owner marker as a plain file.
fn verify_pre_restore_owner(pre_dir: &Path, restore_id: &str) -> Result<(), String> {
    let owner_path = pre_dir.join(PRE_RESTORE_OWNER_FILE);
    match fs::symlink_metadata(&owner_path) {
        Ok(meta) if meta.is_file() && !agora_game_api::is_a_reparse_point(&meta) => {}
        Ok(_) => {
            return Err(format!(
                "backup folder {} has an owner marker that is not a plain file",
                pre_dir.display()
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "backup folder {} is missing its restore owner marker",
                pre_dir.display()
            ))
        }
        Err(error) => {
            return Err(format!(
                "cannot examine backup owner marker {}: {error}",
                owner_path.display()
            ))
        }
    }
    let bytes = fs::read(&owner_path).map_err(|e| {
        format!(
            "cannot read backup owner marker {}: {e}",
            owner_path.display()
        )
    })?;
    if bytes != restore_id.as_bytes() {
        return Err(format!(
            "backup folder {} belongs to another restore",
            pre_dir.display()
        ));
    }
    Ok(())
}

/// Whether the entry `name` inside `.agora_pre_restore` matches the identity recorded in
/// `backups` before the restore moved it aside.
fn backup_is_proven(pre_dir: &Path, name: &str, backups: &[BackupRoot]) -> Result<bool, String> {
    let Some(recorded) = backups.iter().find(|backup| backup.name == name) else {
        return Ok(false);
    };
    match entry_identity(&pre_dir.join(name)) {
        Ok(Some(identity)) => Ok(identity == recorded.identity),
        Ok(None) => Ok(false),
        Err(error) => Err(format!("cannot verify backup '{name}': {error}")),
    }
}

/// Whether the live `name` is provably the root this restore promoted AND every file and folder
/// inside it still matches what the restore extracted (`proof.files`). Anything else (a file the
/// player added or edited after a crash, a link, an unreadable entry, or a journal without file
/// proofs) returns `false`, so rollback preserves it instead of deleting it.
fn promoted_by_the_restore(path: &Path, name: &str, proofs: &[PromotedRoot]) -> bool {
    let Some(proof) = proofs.iter().find(|proof| proof.name == name) else {
        return false;
    };
    if proof.files.is_empty() {
        return false;
    }
    match identity_of(path) {
        Ok(Some(identity)) if identity == proof.identity => {}
        _ => return false,
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) if !agora_game_api::is_a_reparse_point(&meta) => meta,
        _ => return false,
    };
    if meta.is_file() {
        if proof.files.len() != 1 || proof.files[0].relative_path != name {
            return false;
        }
        return matches!(
            check_blob_file(path, &proof.files[0].sha256, proof.files[0].size),
            Ok(true)
        );
    }
    if !meta.is_dir() {
        return false;
    }
    let expected_files: std::collections::HashMap<&str, &PromotedFile> = proof
        .files
        .iter()
        .map(|file| (file.relative_path.as_str(), file))
        .collect();
    let mut expected_dirs: HashSet<String> = HashSet::new();
    for file in &proof.files {
        let mut cursor = file.relative_path.as_str();
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            expected_dirs.insert(parent.to_string());
            cursor = parent;
        }
    }
    let mut seen_files: HashSet<String> = HashSet::new();
    let mut stack = vec![(path.to_path_buf(), name.to_string())];
    while let Some((dir, dir_rel)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => return false,
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let entry_path = entry.path();
            let Some(entry_name) = entry.file_name().to_str().map(str::to_owned) else {
                return false;
            };
            let entry_meta = match fs::symlink_metadata(&entry_path) {
                Ok(m) if !agora_game_api::is_a_reparse_point(&m) => m,
                _ => return false,
            };
            let rel = format!("{dir_rel}/{entry_name}");
            if entry_meta.is_dir() {
                if !expected_dirs.contains(&rel) {
                    return false;
                }
                stack.push((entry_path, rel));
            } else if entry_meta.is_file() {
                let Some(expected) = expected_files.get(rel.as_str()) else {
                    return false;
                };
                if !matches!(
                    check_blob_file(&entry_path, &expected.sha256, expected.size),
                    Ok(true)
                ) {
                    return false;
                }
                seen_files.insert(rel);
            } else {
                return false;
            }
        }
    }
    seen_files.len() == expected_files.len()
}

/// What settling an interrupted restore left that the user should hear about.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RestoreRecovery {
    /// Where what no journal proves is the restore's was kept (moved aside, never deleted).
    pub(crate) kept: Option<PathBuf>,
    /// Roots the journal recorded as absent before the restore and that rollback cannot prove
    /// the restore promoted: the player's (or the game's) own, left in place untouched.
    pub(crate) left_in_place: Vec<String>,
}

/// Where recovery keeps what no journal proves is the restore's: a folder of its own in the
/// instance, made the first time something is kept, never deleted by Agora, and reported. It also
/// notes the roots rollback left in place because they are not the restore's.
struct Kept<'a> {
    instance_dir: &'a Path,
    folder: Option<PathBuf>,
    left_in_place: Vec<String>,
}

impl<'a> Kept<'a> {
    fn new(instance_dir: &'a Path) -> Self {
        Self {
            instance_dir,
            folder: None,
            left_in_place: Vec::new(),
        }
    }

    /// Move the entry `from` into the kept folder's `group` (where it was: the instance, the
    /// backup folder, the displacement folder), under its own name.
    fn keep(&mut self, from: &Path, group: &str) -> Result<PathBuf, String> {
        let folder = match &self.folder {
            Some(folder) => folder.clone(),
            None => {
                let folder = self
                    .instance_dir
                    .join(format!(".agora_restore_kept_{}", uuid::Uuid::new_v4()));
                fs::create_dir(&folder)
                    .map_err(|e| format!("could not create {}: {e}", folder.display()))?;
                self.folder = Some(folder.clone());
                folder
            }
        };
        let group = folder.join(group);
        match fs::create_dir(&group) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("could not create {}: {error}", group.display())),
        }
        let name = from
            .file_name()
            .ok_or_else(|| format!("{} has no name to keep it under", from.display()))?;
        let to = group.join(name);
        move_entry(from, &to)?;
        Ok(to)
    }

    fn into_recovery(self) -> RestoreRecovery {
        RestoreRecovery {
            kept: self.folder,
            left_in_place: self.left_in_place,
        }
    }
}

/// Remove a proven backup entry without ever following links (a link itself is unlinked as a link;
/// a plain directory is walked and removed entry by entry).
fn remove_plain_backup_entry(path: &Path) -> Result<(), String> {
    let kind = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot examine {}: {e}", path.display()))?;
    if kind.is_dir() && !agora_game_api::is_a_reparse_point(&kind) {
        let entries = fs::read_dir(path)
            .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
            .map_err(|e| format!("cannot list {}: {e}", path.display()))?;
        for entry in entries {
            remove_plain_backup_entry(&entry.path())?;
        }
        fs::remove_dir(path).map_err(|e| format!("could not remove {}: {e}", path.display()))
    } else {
        fs::remove_file(path)
            .or_else(|_| fs::remove_dir(path))
            .map_err(|e| format!("could not remove {}: {e}", path.display()))
    }
}

/// Empty `.agora_pre_restore` and remove it: an entry `proven_names` names whose on-disk identity
/// matches `backups` is deleted without following links; anything else is kept aside, never
/// deleted. A folder that is not there is fine; one that is not a plain folder is refused.
fn clear_pre_restore_folder(
    folder: &Path,
    proven_names: &[&str],
    backups: &[BackupRoot],
    kept: &mut Kept<'_>,
) -> Result<(), String> {
    if !folder_present(folder)? {
        return Ok(());
    }
    let entries = fs::read_dir(folder)
        .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
        .map_err(|e| format!("cannot list {}: {e}", folder.display()))?;
    for entry in entries {
        let path = entry.path();
        if entry.file_name() == PRE_RESTORE_OWNER_FILE {
            continue;
        }
        let proven = entry
            .file_name()
            .to_str()
            .is_some_and(|name| proven_names.contains(&name))
            && entry
                .file_name()
                .to_str()
                .map(|name| backup_is_proven(folder, name, backups))
                .transpose()?
                .unwrap_or(false);
        if !proven {
            kept.keep(&path, "backup")?;
            continue;
        }
        remove_plain_backup_entry(&path)?;
    }
    remove_record(&folder.join(PRE_RESTORE_OWNER_FILE)).map_err(|e| {
        format!(
            "could not remove {}: {e}",
            folder.join(PRE_RESTORE_OWNER_FILE).display()
        )
    })?;
    fs::remove_dir(folder).map_err(|e| format!("could not remove {}: {e}", folder.display()))?;
    crate::recovery::sync_parent(folder).map_err(|e| format!("{}: {e}", folder.display()))
}

/// Empty the rollback displacement folder `.agora_failed_restore_<id>` and remove it: only
/// displaced promoted roots whose contents still match `proofs` are deleted file-by-file; anything
/// else is kept aside, never deleted.
fn clear_failed_restore_dir(
    folder: &Path,
    displaced: &[&str],
    proofs: &[PromotedRoot],
    kept: &mut Kept<'_>,
) -> Result<(), String> {
    if !folder_present(folder)? {
        return Ok(());
    }
    let entries = fs::read_dir(folder)
        .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
        .map_err(|e| format!("cannot list {}: {e}", folder.display()))?;
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name().to_str().map(str::to_owned);
        let proven = name
            .as_deref()
            .is_some_and(|n| displaced.contains(&n) && promoted_by_the_restore(&path, n, proofs));
        if !proven {
            kept.keep(&path, "displaced")?;
            continue;
        }
        remove_plain_backup_entry(&path)?;
    }
    fs::remove_dir(folder).map_err(|e| format!("could not remove {}: {e}", folder.display()))?;
    crate::recovery::sync_parent(folder).map_err(|e| format!("{}: {e}", folder.display()))
}

fn extract_and_verify(
    instance_dir: &Path,
    snapshot_id: &str,
    extract_dir: &Path,
) -> Result<(SnapshotManifest, Vec<PromotedFile>), String> {
    let manifest_path = snapshot_manifest_path(instance_dir, snapshot_id);
    if manifest_path.is_file() {
        let manifest = read_manifest_file(&manifest_path, snapshot_id)?;
        let mut seen = HashSet::new();
        let mut extracted = Vec::new();
        for file_entry in &manifest.files {
            if file_entry.absent {
                continue;
            }
            validate_relative_path(&file_entry.relative_path)?;
            if !seen.insert(file_entry.relative_path.clone()) {
                return Err(format!(
                    "snapshot manifest contains duplicate path {}",
                    file_entry.relative_path
                ));
            }
            let blob_hash = file_entry
                .blob_sha256
                .as_deref()
                .or(file_entry.sha256.as_deref())
                .ok_or_else(|| {
                    format!(
                        "snapshot manifest has no content hash for {}",
                        file_entry.relative_path
                    )
                })?;
            validate_blob_hash(blob_hash)?;
            let blob_path =
                snapshot_blob_source(instance_dir, blob_hash, file_entry.size)?.ok_or_else(|| {
                    format!(
                        "failed to open snapshot object for {}: no object store holds {blob_hash} of {} bytes whose bytes match the hash (missing, or a hash mismatch)",
                        file_entry.relative_path, file_entry.size
                    )
                })?;
            let input = fs::File::open(&blob_path).map_err(|e| {
                format!(
                    "failed to open snapshot object for {}: {e}",
                    file_entry.relative_path
                )
            })?;
            let mut reader = BufReader::new(input);
            let output = extract_dir.join(Path::new(&file_entry.relative_path));
            if let Some(parent) = output.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create restore staging directory: {e}"))?;
            }
            let output_file = fs::File::create(&output)
                .map_err(|e| format!("failed to stage {}: {e}", file_entry.relative_path))?;
            let mut writer = BufWriter::new(output_file);
            let mut hasher = sha2::Sha256::new();
            let mut size = 0u64;
            let mut buffer = vec![0u8; 1024 * 1024];
            loop {
                let read = reader
                    .read(&mut buffer)
                    .map_err(|e| format!("failed to read snapshot object: {e}"))?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                writer
                    .write_all(&buffer[..read])
                    .map_err(|e| format!("failed to stage {}: {e}", file_entry.relative_path))?;
                size += read as u64;
            }
            writer
                .flush()
                .map_err(|e| format!("failed to flush {}: {e}", file_entry.relative_path))?;
            writer
                .get_ref()
                .sync_all()
                .map_err(|e| format!("failed to sync {}: {e}", file_entry.relative_path))?;
            let actual_hash = format!("{:x}", hasher.finalize());
            if size != file_entry.size {
                return Err(format!(
                    "snapshot size mismatch for {}",
                    file_entry.relative_path
                ));
            }
            if !actual_hash.eq_ignore_ascii_case(blob_hash) {
                return Err(format!(
                    "snapshot hash mismatch for {}: object is corrupted or modified",
                    file_entry.relative_path
                ));
            }
            if let Some(expected) = &file_entry.sha256 {
                if !actual_hash.eq_ignore_ascii_case(expected) {
                    return Err(format!(
                        "snapshot hash mismatch for {}: object is corrupted or modified",
                        file_entry.relative_path
                    ));
                }
            }
            extracted.push(PromotedFile {
                relative_path: file_entry.relative_path.clone(),
                size,
                sha256: actual_hash,
            });
        }
        return Ok((manifest, extracted));
    }

    let zip_path = snapshot_zip_path(instance_dir, snapshot_id);
    let file = fs::File::open(zip_path).map_err(|e| format!("failed to open snapshot zip: {e}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("failed to read snapshot zip: {e}"))?;

    let manifest = read_manifest(&mut archive, snapshot_id)?;

    let mut seen = HashSet::new();
    let mut extracted = Vec::new();
    for file_entry in &manifest.files {
        validate_relative_path(&file_entry.relative_path)?;
        if !seen.insert(file_entry.relative_path.clone()) {
            return Err(format!(
                "snapshot manifest contains duplicate path {}",
                file_entry.relative_path
            ));
        }

        let mut entry = archive.by_name(&file_entry.relative_path).map_err(|e| {
            format!(
                "snapshot file {} is missing from archive: {e}",
                file_entry.relative_path
            )
        })?;
        if entry.is_dir() {
            return Err(format!(
                "snapshot path {} is a directory, expected a file",
                file_entry.relative_path
            ));
        }

        let mut contents = Vec::new();
        entry
            .read_to_end(&mut contents)
            .map_err(|e| format!("failed to read {}: {e}", file_entry.relative_path))?;
        if contents.len() as u64 != file_entry.size {
            return Err(format!(
                "snapshot size mismatch for {}: expected {}, got {}",
                file_entry.relative_path,
                file_entry.size,
                contents.len()
            ));
        }

        let actual_hash = sha256_hex(&contents);
        if let Some(expected_hash) = &file_entry.sha256 {
            if !actual_hash.eq_ignore_ascii_case(expected_hash) {
                return Err(format!(
                    "snapshot hash mismatch for {}: archive is corrupted or modified",
                    file_entry.relative_path
                ));
            }
        }

        let output = extract_dir.join(Path::new(&file_entry.relative_path));
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create restore staging directory: {e}"))?;
        }
        let mut output_file = fs::File::create(&output)
            .map_err(|e| format!("failed to stage {}: {e}", file_entry.relative_path))?;
        output_file
            .write_all(&contents)
            .map_err(|e| format!("failed to stage {}: {e}", file_entry.relative_path))?;
        output_file
            .sync_all()
            .map_err(|e| format!("failed to sync {}: {e}", file_entry.relative_path))?;
        extracted.push(PromotedFile {
            relative_path: file_entry.relative_path.clone(),
            size: contents.len() as u64,
            sha256: actual_hash,
        });
    }

    Ok((manifest, extracted))
}

fn read_manifest_file(path: &Path, snapshot_id: &str) -> Result<SnapshotManifest, String> {
    let content =
        fs::read_to_string(path).map_err(|e| format!("failed to read snapshot manifest: {e}"))?;
    let manifest: SnapshotManifest = serde_json::from_str(&content)
        .map_err(|e| format!("failed to parse snapshot manifest: {e}"))?;
    validate_manifest(&manifest, snapshot_id)?;
    Ok(manifest)
}

/// What a verification receipt beside a snapshot or an object is called, appended to its name.
pub(crate) const VERIFIED_RECEIPT_SUFFIX: &str = ".agora-verified";

/// Whether this file name looks like a snapshot manifest, as opposed to the helper files that live
/// beside one (`live-file-index.json`, `mutation-journal.json`) or a verification receipt.
///
/// Not a path validator: it compares whole file names, and the folder they are in is chosen by the
/// caller.
pub(crate) fn looks_like_snapshot_manifest(name: &str) -> bool {
    let Some(id) = name.strip_suffix(".json") else {
        return false;
    };
    !id.to_ascii_lowercase().ends_with(VERIFIED_RECEIPT_SUFFIX)
        && !id.eq_ignore_ascii_case("live-file-index")
        && !id.eq_ignore_ascii_case("mutation-journal")
}

/// Every object hash and content-store item id one snapshot manifest names, read fresh.
///
/// This is the collector's view of a snapshot: it never trusts a cached index, and it fails with the
/// reason rather than returning an empty list, because an unreadable manifest may name any object.
pub(crate) fn snapshot_manifest_references(
    path: &Path,
    snapshot_id: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    let manifest = read_manifest_file(path, snapshot_id)?;
    let hashes = manifest
        .files
        .iter()
        .filter_map(|file| file.blob_sha256.as_deref().or(file.sha256.as_deref()))
        .filter(|hash| validate_blob_hash(hash).is_ok())
        // Object names are lowercase hex, and a manifest may carry either case: a collection that
        // compared them as written would free an object a snapshot still names (MASTER_SPEC §32.8).
        .map(str::to_ascii_lowercase)
        .collect();
    Ok((hashes, manifest.content_refs.clone()))
}

fn validate_manifest(manifest: &SnapshotManifest, snapshot_id: &str) -> Result<(), String> {
    if manifest.schema_version == 0 || manifest.schema_version > SNAPSHOT_SCHEMA_VERSION {
        return Err(format!(
            "unsupported snapshot schema version {} (maximum supported is {})",
            manifest.schema_version, SNAPSHOT_SCHEMA_VERSION
        ));
    }
    if manifest.snapshot.id != snapshot_id {
        return Err(format!(
            "snapshot identity mismatch: requested {snapshot_id}, archive contains {}",
            manifest.snapshot.id
        ));
    }
    Ok(())
}

pub(crate) fn validate_blob_hash(hash: &str) -> Result<(), String> {
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("snapshot contains an invalid content hash".into());
    }
    Ok(())
}

fn read_manifest(
    archive: &mut zip::ZipArchive<fs::File>,
    snapshot_id: &str,
) -> Result<SnapshotManifest, String> {
    let manifest: SnapshotManifest = {
        let mut entry = archive
            .by_name("manifest.json")
            .map_err(|e| format!("snapshot manifest is missing: {e}"))?;
        let mut content = String::new();
        entry
            .read_to_string(&mut content)
            .map_err(|e| format!("failed to read snapshot manifest: {e}"))?;
        serde_json::from_str(&content)
            .map_err(|e| format!("failed to parse snapshot manifest: {e}"))?
    };

    validate_manifest(&manifest, snapshot_id)?;
    Ok(manifest)
}

pub(crate) fn validate_relative_path(relative_path: &str) -> Result<(), String> {
    if relative_path.is_empty() || relative_path.contains('\\') {
        return Err(format!("invalid snapshot path {relative_path:?}"));
    }
    let path = Path::new(relative_path);
    if path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(format!("unsafe snapshot path {relative_path:?}"));
    }
    let root = path
        .components()
        .next()
        .and_then(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .ok_or_else(|| format!("invalid snapshot path {relative_path:?}"))?;
    // The scope itself is validated separately (against the snapshot's own
    // recorded roots). This guard only keeps a path out of Agora's own
    // coordination folders, whatever the game's scope is.
    if root.starts_with(".agora")
        && root != LOADOUTS_SCOPE_ROOT
        && root != crate::pack_state::DISPLACED_DIR
    {
        return Err(format!(
            "snapshot path is inside Agora's own state: {relative_path}"
        ));
    }
    Ok(())
}

/// The shared loadout store, which a generic game instance's snapshot covers.
pub(crate) const LOADOUTS_SCOPE_ROOT: &str = ".agora_loadouts";

pub(crate) fn validate_snapshot_id(snapshot_id: &str) -> Result<(), String> {
    if snapshot_id.is_empty()
        || snapshot_id == "."
        || snapshot_id == ".."
        || snapshot_id.contains('/')
        || snapshot_id.contains('\\')
    {
        return Err("invalid snapshot id".into());
    }
    // Every valid ID must produce a manifest the collector will read (MASTER_SPEC §32.8).
    if !looks_like_snapshot_manifest(&format!("{snapshot_id}.json")) {
        return Err(format!(
            "invalid snapshot id {snapshot_id}: the manifest name is reserved"
        ));
    }
    Ok(())
}

/// Whether a declared folder (or mapped file) is `path` or holds it, comparing component by
/// component with the platform's case rule (MASTER_SPEC §32.3).
///
/// This is the question a restore asks about a recorded scope entry: a declaration of `state/config`
/// covers `state/config/a.toml` and the entry `state/config`, a declaration of `characters` covers
/// the entry `characters` and every file under it — and a declaration of `user/Plugins.txt` covers
/// that file, never the folder `user` around it (MASTER_SPEC §32.7).
pub(crate) fn scope_contains(declared: &[&str], path: &str) -> bool {
    declared.iter().any(|folder| {
        agora_game_api::same_spelling(Path::new(folder), Path::new(path))
            || is_under(Path::new(path), Path::new(folder))
    })
}

/// Whether `path` is inside `folder` (strictly, not equal): the game contract's comparison, so the
/// path rules have one home (MASTER_SPEC §32.3).
fn is_under(path: &Path, folder: &Path) -> bool {
    agora_game_api::is_inside(path, folder)
}

fn snapshot_roots(manifest: &SnapshotManifest) -> HashSet<&str> {
    manifest
        .files
        .iter()
        .filter_map(|entry| entry.relative_path.split('/').next())
        .collect()
}

/// The recovery scope an operation needs, given the paths it plans to write.
///
/// A snapshot can only undo what it captured, so an operation's rollback point
/// is only trustworthy when
///
/// ```text
/// writes(operation) ⊆ coverage(snapshot)
/// ```
///
/// The launcher used to satisfy that by hoping a hand-maintained list of
/// tracked directories happened to include everything every operation touched.
/// It did not: pack overrides may write `defaultconfigs/` and `kubejs/`, which
/// nothing captured, so a failed update rolled back to a snapshot that never
/// held those files and left the partial write behind while reporting success.
///
/// Deriving the scope from the operation's own plan removes the coupling. A
/// pack that introduces a new root gets coverage because the operation said it
/// would write there, not because someone remembered to extend a constant.
///
/// "Writes" includes creation, deletion, replacement, and both sides of a
/// rename — pass every path the operation may touch, not just the new ones.
pub fn recovery_scope_for_writes<'a>(
    base: &[&'a str],
    writes: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<String>, String> {
    let mut roots: Vec<String> = base.iter().map(|name| (*name).to_string()).collect();
    let mut seen: HashSet<String> = roots.iter().cloned().collect();
    for relative in writes {
        let root = write_root(relative)?;
        if seen.insert(root.clone()) {
            roots.push(root);
        }
    }
    roots.sort();
    Ok(roots)
}

/// Paths an operation plans to write that the given scope would not recover.
///
/// Returned rather than asserted so the caller can name them in an error before
/// touching live state.
pub fn uncovered_writes<'a>(
    scope: &[&str],
    writes: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<String>, String> {
    let covered: HashSet<&str> = scope.iter().copied().collect();
    let mut uncovered = Vec::new();
    for relative in writes {
        let root = write_root(relative)?;
        if !covered.contains(root.as_str()) && !uncovered.contains(&relative.to_string()) {
            uncovered.push(relative.to_string());
        }
    }
    Ok(uncovered)
}

/// The top-level root a relative write path belongs to.
fn write_root(relative: &str) -> Result<String, String> {
    let normalized = relative.replace('\\', "/");
    let root = normalized.split('/').next().unwrap_or_default();
    validate_scope_root(root)?;
    Ok(root.to_string())
}

/// Record the live state of each scope root at capture time.
///
/// Uses `symlink_metadata` so a link is classified as what it is rather than
/// as whatever it points at. The lookup is injected so a failing one can be exercised (see
/// [`capture_root_states`]).
///
/// A root that cannot be examined is cannot-tell, not absent (§32.13). What this records decides
/// whether a restore moves the root aside and whether an interruption removes it, so "I could not
/// look" must never become "it is not there".
fn capture_root_states_with(
    instance_dir: &Path,
    entries: &[&str],
    metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<Vec<SnapshotRoot>, String> {
    let mut states = Vec::with_capacity(entries.len());
    for name in entries {
        let root = instance_dir.join(name);
        // The injected lookup answers "is it there, and what is it"; a result that says "there is
        // something but I will not describe it" is the only case left over, and it is cannot-tell.
        let state = match metadata(&root) {
            Ok(metadata) if metadata.is_dir() => RootState::Directory,
            Ok(_) => RootState::File,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => RootState::Absent,
            Err(error) => {
                return Err(format!(
                    "cannot tell whether '{}' is there, so this snapshot cannot record what it \
                     owns: {error}",
                    root.display()
                ))
            }
        };
        states.push(SnapshotRoot {
            name: (*name).to_string(),
            state,
        });
    }
    Ok(states)
}

/// [`capture_root_states_with`] against the live filesystem.
fn capture_root_states(instance_dir: &Path, entries: &[&str]) -> Result<Vec<SnapshotRoot>, String> {
    capture_root_states_with(instance_dir, entries, |path| fs::symlink_metadata(path))
}

/// Decide which roots this snapshot may replace.
///
/// v4+ manifests carry their scope, so coverage is exact. Anything older is
/// restored conservatively: only roots that actually contain recorded content
/// are replaced. That can leave a stale root behind, which the caller reports
/// as a partial restore — the alternative is deleting a root the snapshot may
/// never have covered, which is how worlds were lost.
fn resolve_restore_coverage(manifest: &SnapshotManifest) -> Result<RestoreCoverage, String> {
    if let Some(scope) = &manifest.scope {
        for root in scope {
            // A scope entry is a folder the game declares or a file its definition maps, and a
            // nested entry is always the file (MASTER_SPEC §32.7).
            if root.name.contains('/') {
                validate_relative_path(&root.name)?;
                if root.state != RootState::File {
                    return Err(format!(
                        "snapshot scope records '{}' as a folder, but a nested entry is a file",
                        root.name
                    ));
                }
            } else {
                validate_scope_root(&root.name)?;
            }
        }
        let mut seen = HashSet::new();
        for root in scope {
            if !seen.insert(root.name.as_str()) {
                return Err(format!("snapshot scope lists {} twice", root.name));
            }
        }
        // Every recorded file must be inside a covered entry — a folder that holds it, or the file
        // itself — or the manifest is internally inconsistent and must not be applied.
        for entry in &manifest.files {
            let covered = scope
                .iter()
                .any(|root| scope_contains(&[root.name.as_str()], &entry.relative_path));
            if !covered {
                return Err(format!(
                    "snapshot contains {} which is outside its recorded scope",
                    entry.relative_path
                ));
            }
        }
        return Ok(RestoreCoverage::Exact(scope.clone()));
    }

    if manifest.schema_version >= SNAPSHOT_SCOPE_SCHEMA_VERSION {
        // A manifest that claims to record its scope but does not is damaged.
        // Silently downgrading it to legacy handling would hide the damage.
        return Err(format!(
            "snapshot manifest claims schema {} but records no scope",
            manifest.schema_version
        ));
    }

    let mut roots: Vec<SnapshotRoot> = Vec::new();
    let mut seen = HashSet::new();
    for entry in &manifest.files {
        let name = entry.relative_path.split('/').next().unwrap_or_default();
        validate_scope_root(name)?;
        if seen.insert(name.to_string()) {
            // A legacy manifest only proves a root existed, never that it was
            // absent, so every inferred root is content-bearing.
            let state = if entry.relative_path.contains('/') {
                RootState::Directory
            } else {
                RootState::File
            };
            roots.push(SnapshotRoot {
                name: name.to_string(),
                state,
            });
        }
    }
    Ok(RestoreCoverage::LegacyPartial(roots))
}

/// Version 2 dropped the file-by-file retired-root fields: a journal from version 1 named roots
/// whose rollback is now a root rename, so its `original`/`target` no longer describe what recovery
/// would do. A version 1 journal is therefore not interpreted at all — it is refused and preserved
/// like a pre-journal marker, instead of being replayed under rules it was not written for.
const RESTORE_JOURNAL_SCHEMA_VERSION: u32 = 2;

pub(crate) fn restore_journal_path(instance_dir: &Path) -> PathBuf {
    instance_dir.join(RESTORE_JOURNAL_FILE)
}

/// Everything recovery needs to reconstruct an interrupted restore.
///
/// The previous design wrote a plain-text marker and inferred the transaction
/// from whatever happened to be sitting in the backup directory. That cannot
/// represent a root which was *absent* before the restore: such a root has no
/// backup entry, so a crash after promoting it left the promotion in place
/// with nothing recording that it should be undone.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RestoreJournal {
    schema_version: u32,
    restore_id: String,
    snapshot_id: String,
    /// Root states as they were before the restore began.
    original: Vec<SnapshotRoot>,
    /// Root states the restore intends to produce.
    target: Vec<SnapshotRoot>,
    /// Set once every promotion has landed. Before this, recovery rolls back;
    /// after it, recovery only finishes cleanup.
    committed: bool,
    /// Each root the restore promoted, recorded just before it was moved in, together with the
    /// extracted files and hashes. Rollback removes a live root only when it is still the file
    /// recorded here and every entry inside it matches `files`; anything else is preserved.
    #[serde(default)]
    promoted: Vec<PromotedRoot>,
    /// Each pre-restore root moved into `.agora_pre_restore`, recorded just before moving it.
    #[serde(default)]
    backups: Vec<BackupRoot>,
}

/// One file a restore extracted into a promoted root, with its verified size and SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PromotedFile {
    relative_path: String,
    size: u64,
    sha256: String,
}

/// A root a restore promoted, as the file on disk it is (a move keeps a file's identity).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PromotedRoot {
    name: String,
    identity: crate::recovery::PathIdentity,
    #[serde(default)]
    files: Vec<PromotedFile>,
}

/// A pre-restore root backed up into `.agora_pre_restore`, recorded before moving it aside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BackupRoot {
    name: String,
    identity: crate::recovery::PathIdentity,
}

impl RestoreJournal {
    fn write(&self, instance_dir: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("failed to serialize restore journal: {e}"))?;
        atomic_write(&restore_journal_path(instance_dir), &bytes)
    }

    /// The journal, `None` only when there is none (§32.13): one that cannot be read, parsed or
    /// that another schema wrote is an error, so recovery refuses and keeps it with the evidence
    /// rather than reading it as "nothing was interrupted".
    fn read(instance_dir: &Path) -> Result<Option<Self>, String> {
        let path = restore_journal_path(instance_dir);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "the restore journal {} could not be read ({error}); it and the restore's \
                     backup folder were kept",
                    path.display()
                ))
            }
        };
        let journal: RestoreJournal = serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "the restore journal {} cannot be used ({error}); it and the restore's backup \
                 folder were kept",
                path.display()
            )
        })?;
        if journal.schema_version != RESTORE_JOURNAL_SCHEMA_VERSION {
            return Err(format!(
                "the restore journal {} was written by another version (schema {}); it and the \
                 restore's backup folder were kept",
                path.display(),
                journal.schema_version
            ));
        }
        Ok(Some(journal))
    }
}

/// Move an unrecognised recovery directory aside instead of deleting it.
///
/// An orphaned `.agora_pre_restore` is evidence that a restore was interrupted.
/// Under the pre-v4 behaviour it is also exactly where the only surviving copy
/// of an instance's worlds would be. Deleting it — which is what the old code
/// did whenever the marker was missing — can therefore destroy the very data
/// the backup existed to protect.
fn preserve_orphaned_recovery_dir(instance_dir: &Path, pre_dir: &Path) -> Result<PathBuf, String> {
    let preserved = instance_dir.join(format!(".agora_orphaned_backup_{}", uuid::Uuid::new_v4()));
    move_entry(pre_dir, &preserved).map_err(|e| {
        format!(
            "found recovery material at {} but could not preserve it: {e}",
            pre_dir.display()
        )
    })?;
    Ok(preserved)
}

/// Scope roots must be plain top-level names, and must never name the
/// launcher's own coordination state. A name the strict path rule refuses is refused too: a
/// drive-relative `C:` joined to the instance folder names a path outside it.
pub(crate) fn validate_scope_root(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || (name.starts_with(".agora")
            && name != LOADOUTS_SCOPE_ROOT
            && name != crate::pack_state::DISPLACED_DIR)
        || agora_game_api::RelPath::strict(name).is_err()
    {
        return Err(format!("invalid snapshot scope root {name:?}"));
    }
    Ok(())
}

pub(crate) fn sha256_hex(contents: &[u8]) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(contents);
    format!("{:x}", hasher.finalize())
}

pub(crate) fn atomic_write_pub(path: &Path, contents: &[u8]) -> Result<(), String> {
    atomic_write(path, contents)
}

/// Reverse a failed restore without renaming over live destinations.
///
/// `displace` names the roots whose live entry makes way first (what the restore promoted, and
/// whatever stands where a backup goes back). A live entry is removed only when `proofs` show it is
/// the root the restore promoted; anything else is kept aside in `kept`, never deleted. Then each
/// root in `moved_current` gets its backup back. The displacement folder is this rollback's own
/// new folder: one already there (a rollback that could not finish) refuses it. If rollback itself
/// fails, both the backup and displaced paths are retained and named in the returned error so
/// recovery never silently loses the protected state.
fn rollback_restore(
    instance_dir: &Path,
    pre_dir: &Path,
    displace: &[String],
    moved_current: &[String],
    proofs: &[PromotedRoot],
    restore_id: &str,
    kept: &mut Kept<'_>,
) -> Result<(), String> {
    let failed_dir = instance_dir.join(format!(".agora_failed_restore_{restore_id}"));
    crate::staged_apply::plain_directory(instance_dir).map_err(|e| e.to_string())?;
    fs::create_dir(&failed_dir).map_err(|e| {
        format!(
            "rollback cannot start: its displacement folder {} could not be made ({e})",
            failed_dir.display()
        )
    })?;

    let mut errors = Vec::new();
    let mut displaced: Vec<&str> = Vec::new();
    for entry_name in displace.iter().rev() {
        let live = instance_dir.join(entry_name);
        // Fail closed: only "not found" means there is nothing to displace (§32.13).
        match agora_game_api::probe(&live) {
            agora_game_api::Probe::Absent => continue,
            agora_game_api::Probe::CantTell(error) => {
                errors.push(format!(
                    "cannot tell whether the partial restore of {entry_name} is there: {error}"
                ));
                continue;
            }
            agora_game_api::Probe::Present(_) => {}
        }
        if !promoted_by_the_restore(&live, entry_name, proofs) {
            // Not provably the restore's: it is the player's (or the game's). A root that was
            // absent before the restore is left where it is, untouched: the pre-restore state plus
            // the player's own work. One whose backup goes back needs its place, so it is kept
            // aside instead; never deleted either way.
            if !moved_current.contains(entry_name) {
                kept.left_in_place.push(entry_name.clone());
            } else if let Err(e) = kept.keep(&live, "instance") {
                errors.push(format!("could not keep {entry_name} aside: {e}"));
            }
            continue;
        }
        match move_entry(&live, &failed_dir.join(entry_name)) {
            Ok(()) => displaced.push(entry_name),
            Err(e) => errors.push(format!(
                "could not displace partial restore {entry_name}: {e}"
            )),
        }
    }

    for entry_name in moved_current.iter().rev() {
        let backup = pre_dir.join(entry_name);
        let live = instance_dir.join(entry_name);
        // A backup that is a link is present as a link: `exists()` follows it, and a folder the
        // person replaced with a link to a path that no longer exists would read as missing — the
        // rollback would report failure and leave the link in the backup folder (§32.13).
        match agora_game_api::probe(&backup) {
            agora_game_api::Probe::Present(_) => {}
            agora_game_api::Probe::Absent => {
                errors.push(format!("rollback backup is missing for {entry_name}"));
                continue;
            }
            agora_game_api::Probe::CantTell(error) => {
                errors.push(format!(
                    "cannot tell whether the rollback backup of {entry_name} is there: {error}"
                ));
                continue;
            }
        }
        match agora_game_api::probe(&live) {
            agora_game_api::Probe::Absent => {}
            agora_game_api::Probe::Present(_) => {
                errors.push(format!(
                    "rollback destination still exists for {entry_name}"
                ));
                continue;
            }
            agora_game_api::Probe::CantTell(error) => {
                errors.push(format!(
                    "cannot tell whether {entry_name} is still there to be replaced back: {error}"
                ));
                continue;
            }
        }
        if let Err(e) = move_entry(&backup, &live) {
            errors.push(format!("could not restore original {entry_name}: {e}"));
        }
    }

    if errors.is_empty() {
        // Only what this rollback displaced as proven (and still matching `proofs`) is deleted.
        if let Err(error) = clear_failed_restore_dir(&failed_dir, &displaced, proofs, kept) {
            eprintln!("[snapshot] the rollback's displacement folder was not cleared: {error}");
        }
        Ok(())
    } else {
        Err(format!(
            "rollback incomplete; original data remains in {} and partial data in {}{}: {}",
            pre_dir.display(),
            failed_dir.display(),
            kept.folder
                .as_ref()
                .map(|folder| format!(
                    " (what was not the restore's is kept at {})",
                    folder.display()
                ))
                .unwrap_or_default(),
            errors.join("; ")
        ))
    }
}

/// [`rollback_restore`] for a restore that failed in this process: returns where anything that was
/// not the restore's was kept, for the error to name.
fn undo_restore(
    instance_dir: &Path,
    pre_dir: &Path,
    displace: &[String],
    moved_current: &[String],
    proofs: &[PromotedRoot],
    restore_id: &str,
) -> Result<RestoreRecovery, String> {
    let mut kept = Kept::new(instance_dir);
    rollback_restore(
        instance_dir,
        pre_dir,
        displace,
        moved_current,
        proofs,
        restore_id,
        &mut kept,
    )?;
    Ok(kept.into_recovery())
}

fn combine_restore_error(primary: String, rollback: Result<RestoreRecovery, String>) -> String {
    match rollback {
        Ok(recovery) => format!(
            "{primary}; original instance state was restored{}",
            recovery_notes(&recovery)
                .iter()
                .map(|note| format!("; {note}"))
                .collect::<String>()
        ),
        Err(rollback_error) => format!("{primary}; {rollback_error}"),
    }
}

/// What a settled restore left for the user to know, one sentence each.
pub(crate) fn recovery_notes(recovery: &RestoreRecovery) -> Vec<String> {
    let mut notes = Vec::new();
    if !recovery.left_in_place.is_empty() {
        notes.push(format!(
            "{} did not exist before the restore and is not the restore's, so it was left in \
             place",
            recovery.left_in_place.join(", ")
        ));
    }
    if let Some(kept) = &recovery.kept {
        notes.push(format!(
            "what was not the restore's was kept aside, not deleted, at {}",
            kept.display()
        ));
    }
    notes
}

/// Clean up `.agora_pre_restore` (keeping anything unexpected aside), then retire the restore
/// journal BEFORE removing the last ownership proof (`RESTORE_MARKER`).
///
/// A rollback that could not finish keeps all of them: the journal names the pre-restore state, so
/// recovery — or the person, with the paths the error printed — can still act on what is left
/// (MASTER_SPEC §32.11). Removing it would make the failed transaction look like one that never
/// started.
fn finish_rollback_records(
    instance_dir: &Path,
    pre_dir: &Path,
    rollback: &Result<RestoreRecovery, String>,
) {
    if rollback.is_ok() {
        let mut kept = Kept::new(instance_dir);
        let _ = clear_pre_restore_folder(pre_dir, &[], &[], &mut kept);
        let _ = remove_record(&restore_journal_path(instance_dir));
        let _ = remove_record(&instance_dir.join(RESTORE_MARKER));
    }
}

/// The lock snapshots of an instance (taken when it was locked), in no particular order.
pub fn lock_snapshots(instance_dir: &Path) -> Result<Vec<Snapshot>, String> {
    Ok(list_snapshots(instance_dir)?
        .into_iter()
        .filter(|snapshot| snapshot.effective_origin() == SnapshotOrigin::Lock)
        .collect())
}

/// List all snapshots for an instance.
pub fn list_snapshots(instance_dir: &Path) -> Result<Vec<Snapshot>, String> {
    list_snapshots_with(instance_dir, |path| fs::symlink_metadata(path))
}

/// Whether snapshot `snapshot_id` is there (its manifest or its archive). A location that cannot be
/// examined is an error, never "not there": a caller that forgets a snapshot it cannot find must
/// not forget one it only could not see.
pub fn snapshot_present(instance_dir: &Path, snapshot_id: &str) -> Result<bool, String> {
    validate_snapshot_id(snapshot_id)?;
    let mut found = false;
    for path in [
        snapshot_manifest_path(instance_dir, snapshot_id),
        snapshot_zip_path(instance_dir, snapshot_id),
    ] {
        match agora_game_api::probe(&path) {
            agora_game_api::Probe::Present(_) => found = true,
            agora_game_api::Probe::Absent => {}
            agora_game_api::Probe::CantTell(error) => {
                return Err(format!(
                "cannot tell what is at {}, so snapshot {snapshot_id} cannot be checked: {error}",
                path.display()
            ))
            }
        }
    }
    Ok(found)
}

/// Whether a restore holds the instance: its marker is there. A marker that cannot be checked is an
/// error, never "no restore", so a caller that waits for restores does not go ahead in one.
pub fn restore_in_progress(instance_dir: &Path) -> Result<bool, String> {
    restore_in_progress_with(instance_dir, |path| fs::symlink_metadata(path))
}

fn restore_in_progress_with(
    instance_dir: &Path,
    metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<bool, String> {
    let marker = instance_dir.join(RESTORE_MARKER);
    match metadata(&marker) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "cannot check restore marker {}: {error}",
            marker.display()
        )),
    }
}

/// Listing with the metadata lookups injected, so a failed lookup can be
/// exercised without depending on the OS to fail on cue. The public wrapper
/// always stats the real filesystem.
fn list_snapshots_with(
    instance_dir: &Path,
    metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<Vec<Snapshot>, String> {
    if restore_in_progress_with(instance_dir, &metadata)? {
        return Err(
            "Previous restore was interrupted. Check .agora_pre_restore/ for backed-up files."
                .into(),
        );
    }

    let dir = snapshots_dir(instance_dir);
    match metadata(&dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "failed to inspect snapshots dir {}: {error}",
                dir.display()
            ))
        }
    }

    let mut snapshots = Vec::new();

    let entries = fs::read_dir(&dir).map_err(|e| format!("failed to read snapshots dir: {e}"))?;

    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read entry: {e}"))?;
        let path = entry.path();
        // These are Agora's own side files in the same folder, not snapshots.
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if name.ends_with(".agora-verified.json")
            || name == "live-file-index.json"
            || name == "mutation-journal.json"
        {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        let read = match path.extension().and_then(|e| e.to_str()) {
            Some("json") => read_manifest_file(&path, id).map(|manifest| manifest.snapshot),
            Some("zip") => fs::File::open(&path)
                .map_err(|e| format!("failed to open snapshot zip: {e}"))
                .and_then(|file| {
                    zip::ZipArchive::new(file)
                        .map_err(|e| format!("failed to read snapshot zip: {e}"))
                })
                .and_then(|mut archive| read_manifest(&mut archive, id).map(|m| m.snapshot)),
            _ => continue,
        };
        match read {
            Ok(snapshot) => snapshots.push(snapshot),
            Err(error) => {
                // List a damaged snapshot rather than hiding it: the user can
                // see it and delete it. It is never treated as usable.
                let created_at = fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| {
                        let duration = modified.duration_since(UNIX_EPOCH).ok()?;
                        chrono::DateTime::<chrono::Utc>::from_timestamp(
                            i64::try_from(duration.as_secs()).ok()?,
                            0,
                        )
                    })
                    .map(|at| at.to_rfc3339())
                    .unwrap_or_default();
                snapshots.push(Snapshot {
                    id: id.to_string(),
                    label: None,
                    created_at,
                    file_count: 0,
                    size_estimate: 0,
                    origin: None,
                    unreadable: Some(error),
                });
            }
        }
    }

    snapshots.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(snapshots)
}

/// Delete a snapshot. A user-requested delete waits briefly for a passing instance move or scan;
/// if the lock is still busy it refuses, with the holder named in the retry message.
pub fn delete_snapshot(instance_dir: &Path, snapshot_id: &str) -> Result<(), String> {
    delete_snapshot_collecting(instance_dir, snapshot_id, None).map(|_| ())
}

/// [`delete_snapshot`] whose result carries what the collection did with the objects the snapshot
/// no longer holds: what it reclaimed, what it kept and why. Deleting the snapshot succeeds either
/// way; showing the report is the adapter's job (MASTER_SPEC §32.8).
pub fn delete_snapshot_with_report(
    instance_dir: &Path,
    snapshot_id: &str,
) -> Result<crate::content_store::collect::CollectReport, String> {
    delete_snapshot_collecting(instance_dir, snapshot_id, None)
}

/// Delete one snapshot and then collect what it no longer holds (MASTER_SPEC §32.8).
///
/// The collector's lock order decides this one: the content store first, then instance locations,
/// held from the collection's first listing to its last delete. `grace` is the collector's grace
/// period for a newly written object; `None` is the hour production uses, and a test passes zero to
/// see what deleting the last snapshot frees.
pub(crate) fn delete_snapshot_collecting(
    instance_dir: &Path,
    snapshot_id: &str,
    grace: Option<std::time::Duration>,
) -> Result<crate::content_store::collect::CollectReport, String> {
    let manager = LockManager::new(snapshot_store_paths(instance_dir).locks_root());
    let store = manager
        .acquire(LockResource::ContentStore, "snapshot-delete")
        .map_err(|error| format!("snapshot delete could not lock the content store: {error}"))?;
    let locations = lock_snapshot_locations(instance_dir, "snapshot-delete", true)?;
    delete_snapshot_with(
        instance_dir,
        snapshot_id,
        list_snapshot_scan_dir,
        &locations,
        &store,
        grace,
    )
}

/// Delete a snapshot whose caller already holds InstanceLocations and the content-store lock, then
/// collect.
///
/// The guards are proof the non-reentrant locks are held: retention takes them once for a whole
/// round and passes them to every delete, so no delete tries to take either again. Store first,
/// then locations, is the collector's order, and a caller that has one without the other refuses
/// rather than reaching for it here (MASTER_SPEC §32.8).
pub(super) fn delete_snapshot_with(
    instance_dir: &Path,
    snapshot_id: &str,
    _list_dir: impl Fn(&Path) -> std::io::Result<Vec<std::io::Result<PathBuf>>>,
    locations: &LockGuard,
    store: &LockGuard,
    grace: Option<std::time::Duration>,
) -> Result<crate::content_store::collect::CollectReport, String> {
    delete_snapshot_records(instance_dir, snapshot_id)?;
    finish_snapshot_delete(instance_dir, snapshot_id, locations, store, grace)
}

/// Remove one snapshot's own records — its manifest or zip, the receipt beside it and its
/// fingerprint — and judge no object.
///
/// Separated from the collection so a batch (retention's whole plan) removes everything it is going
/// to remove first, then runs **one** collection over the result: per-snapshot collections made a
/// round of retention free objects a later eviction still named inside the same round
/// (MASTER_SPEC §32.8).
pub(super) fn delete_snapshot_records(
    instance_dir: &Path,
    snapshot_id: &str,
) -> Result<(), String> {
    validate_snapshot_id(snapshot_id)?;
    let manifest_path = snapshot_manifest_path(instance_dir, snapshot_id);
    let zip_path = snapshot_zip_path(instance_dir, snapshot_id);
    if !manifest_path.exists() && !zip_path.exists() {
        return Err(format!("snapshot {snapshot_id} not found"));
    }
    if manifest_path.is_file() {
        fs::remove_file(&manifest_path)
            .map_err(|e| format!("failed to delete snapshot manifest: {e}"))?;
        if let Some(name) = manifest_path.file_name().and_then(|name| name.to_str()) {
            let _ = fs::remove_file(
                manifest_path.with_file_name(format!("{name}.agora-verified.json")),
            );
        }
    } else {
        fs::remove_file(&zip_path).map_err(|e| format!("failed to delete snapshot zip: {e}"))?;
    }
    let _ = fs::remove_file(snapshot_fingerprint_path(instance_dir, snapshot_id));
    Ok(())
}

/// Collect after a snapshot (or a whole batch of them) has been removed, and tidy an empty
/// snapshots folder. The report says what the collection freed, or why it freed nothing.
fn finish_snapshot_delete(
    instance_dir: &Path,
    snapshot_id: &str,
    _locations: &LockGuard,
    store: &LockGuard,
    grace: Option<std::time::Duration>,
) -> Result<crate::content_store::collect::CollectReport, String> {
    // Nothing names this snapshot's objects now: the one collection decides whether any record
    // still does, and says why it kept them if it cannot tell.
    let report = crate::content_store::collect::collect_at_instance(
        instance_dir,
        &crate::content_store::collect::CollectRequest {
            store: crate::content_store::collect::LockRequest::Held,
            locations: crate::content_store::collect::LockRequest::Held,
            grace,
            ignore_unreadable_snapshots: false,
            pause: None,
        },
    )
    .map_err(|error| format!("snapshot {snapshot_id} was deleted, but {error}"))?;
    let _ = store;

    let dir = snapshots_dir(instance_dir);
    if dir.exists()
        && dir
            .read_dir()
            .map(|mut d| d.next().is_none())
            .unwrap_or(false)
    {
        let _ = fs::remove_dir(&dir);
    }
    Ok(report)
}

/// Take instance locations for snapshot cleanup. `wait` uses the short bounded wait for operations
/// where a passing collision should resolve itself; without it a busy lock is refused at once.
pub(crate) fn lock_snapshot_locations(
    instance_dir: &Path,
    operation: &str,
    wait: bool,
) -> Result<LockGuard, String> {
    let manager = LockManager::new(snapshot_store_paths(instance_dir).locks_root());
    let acquired = if wait {
        manager.wait_instance_locations(operation)
    } else {
        manager.try_instance_locations(operation)
    };
    acquired.map_err(|error| format!("snapshot cleanup could not lock instance locations: {error}"))
}

pub(super) fn list_snapshot_scan_dir(dir: &Path) -> std::io::Result<Vec<std::io::Result<PathBuf>>> {
    fs::read_dir(dir).map(|entries| {
        entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect()
    })
}

/// Return the physical storage estimate used by retention for a snapshot.
/// Shared objects may be counted by more than one snapshot, which is
/// intentionally conservative for a size-cap policy.
pub fn snapshot_storage_size(instance_dir: &Path, snapshot_id: &str) -> Result<u64, String> {
    validate_snapshot_id(snapshot_id)?;
    let path = snapshot_manifest_path(instance_dir, snapshot_id);
    let Some(manifest_size) = snapshot_file_size(&path)? else {
        let zip = snapshot_zip_path(instance_dir, snapshot_id);
        return snapshot_file_size(&zip)?
            .ok_or_else(|| format!("snapshot archive {} is missing", zip.display()));
    };
    let manifest = read_manifest_file(&path, snapshot_id)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let paths = snapshot_store_paths(instance_dir);
    let legacy_active = crate::content_store::migrate::legacy_store_active(&paths);
    let mut size = manifest_size;
    for file in manifest.files.iter().filter(|file| !file.absent) {
        let hash = file
            .blob_sha256
            .as_deref()
            .or(file.sha256.as_deref())
            .ok_or_else(|| format!("snapshot has no content hash for {}", file.relative_path))?;
        validate_blob_hash(hash)?;
        // Count physical bytes even when a blob is damaged.
        if legacy_active {
            let legacy = snapshot_blob_path(instance_dir, hash);
            if let Some(metadata) = legacy_blob_metadata(&paths, &legacy)? {
                size += metadata.len();
                continue;
            }
        }
        let content = paths.content_object_path(&hash.to_ascii_lowercase());
        size += snapshot_file_size(&content)?
            .ok_or_else(|| format!("snapshot object {} is missing", content.display()))?;
    }
    Ok(size)
}

fn snapshot_file_size(path: &Path) -> Result<Option<u64>, String> {
    match fs::symlink_metadata(path) {
        Ok(entry) if entry.is_file() && !agora_game_api::is_a_reparse_point(&entry) => {
            Ok(Some(entry.len()))
        }
        Ok(_) => Err(format!("{} is not a plain file", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not measure {}: {error}", path.display())),
    }
}

/// Remove content-addressed objects that no owner record names any more (MASTER_SPEC §32.8).
///
/// This is the same collection that a snapshot delete and an item removal run; it is the entry point
/// for a caller that only wants the sweep. Garbage collection is best-effort at lifecycle
/// boundaries: a refusal here leaves objects for the next one, and restore correctness never depends
/// on it.
pub fn prune_unreferenced_objects(instance_dir: &Path) -> Result<(), String> {
    prune_unreferenced_objects_with_grace(instance_dir, None)
}

/// [`prune_unreferenced_objects`] with the collector's grace period chosen: `None` is the hour
/// production uses, and a test passes zero to see what a sweep frees.
pub(crate) fn prune_unreferenced_objects_with_grace(
    instance_dir: &Path,
    grace: Option<std::time::Duration>,
) -> Result<(), String> {
    prune_unreferenced_objects_with_pause(instance_dir, grace, None)
}

/// [`prune_unreferenced_objects_with_grace`] with the collector's pause installed: the test hook
/// fires once every owner record has been listed and before the first delete.
pub(crate) fn prune_unreferenced_objects_with_pause(
    instance_dir: &Path,
    grace: Option<std::time::Duration>,
    pause: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
) -> Result<(), String> {
    let report = crate::content_store::collect::collect_at_instance(
        instance_dir,
        &crate::content_store::collect::CollectRequest {
            store: crate::content_store::collect::LockRequest::Wait,
            locations: crate::content_store::collect::LockRequest::Try,
            grace,
            ignore_unreadable_snapshots: false,
            pause,
        },
    )?;
    if report.refused() {
        return Err(format!(
            "nothing was swept from the content store: {}",
            report.refusal_reasons()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;
    use zip::CompressionMethod;

    /// The Minecraft folders the fixtures model (core no longer knows them).
    const TRACKED: &[&str] = &[
        "mods",
        "config",
        "defaultconfigs",
        "kubejs",
        "resourcepacks",
        "shaderpacks",
        "datapacks",
        "saves",
        "options.txt",
        "instance_manifest.json",
    ];
    const PRELAUNCH: &[&str] = &[
        "mods",
        "config",
        "defaultconfigs",
        "kubejs",
        "resourcepacks",
        "shaderpacks",
        "datapacks",
        "options.txt",
        "instance_manifest.json",
    ];

    // Test-only defaults so the fixtures read the way they did before the
    // Minecraft scope moved into the Minecraft package.
    fn prelaunch_tracked_entries() -> &'static [&'static str] {
        PRELAUNCH
    }
    fn create_snapshot(dir: &Path, label: Option<&str>) -> Result<Snapshot, String> {
        super::create_snapshot(dir, label, TRACKED)
    }
    #[allow(dead_code)]
    fn create_snapshot_with_origin(
        dir: &Path,
        label: Option<&str>,
        origin: SnapshotOrigin,
    ) -> Result<Snapshot, String> {
        super::create_snapshot_with_origin(dir, label, TRACKED, origin)
    }
    fn restore_snapshot(dir: &Path, id: &str) -> Result<RestoreOutcome, String> {
        super::restore_snapshot(dir, id, TRACKED)
    }
    fn restore_snapshot_impl(
        dir: &Path,
        id: &str,
        fail_after: Option<usize>,
    ) -> Result<RestoreOutcome, String> {
        super::restore_snapshot_impl(dir, id, TRACKED, fail_after)
    }
    #[allow(dead_code)]
    fn live_file_index(dir: &Path) -> Result<Vec<crate::lkg::FileEntry>, String> {
        super::live_file_index(dir, TRACKED)
    }
    fn live_metadata_fingerprint(dir: &Path) -> Result<String, String> {
        super::live_metadata_fingerprint(dir, TRACKED)
    }
    fn prelaunch_snapshot_is_reusable(dir: &Path, id: &str) -> bool {
        super::prelaunch_snapshot_is_reusable(dir, id, PRELAUNCH)
    }
    fn snapshot_matches_live_incremental(dir: &Path, id: &str) -> Result<bool, String> {
        super::snapshot_matches_live_incremental(dir, id, TRACKED)
    }
    fn read_snapshot_metadata_fingerprint(dir: &Path, id: &str) -> Option<String> {
        super::read_snapshot_metadata_fingerprint(dir, id, TRACKED)
    }
    fn write_snapshot_metadata_fingerprint(
        dir: &Path,
        id: &str,
        fingerprint: &str,
    ) -> Result<(), String> {
        super::write_snapshot_metadata_fingerprint(dir, id, fingerprint, TRACKED)
    }

    fn make_instance(tmp: &TempDir) -> PathBuf {
        let dir = tmp.path().join("instance");
        fs::create_dir_all(dir.join("mods")).unwrap();
        fs::create_dir_all(dir.join("config")).unwrap();
        fs::create_dir_all(dir.join("resourcepacks")).unwrap();
        fs::create_dir_all(dir.join("shaderpacks")).unwrap();
        fs::write(dir.join("mods").join("test.jar"), b"mod content").unwrap();
        fs::write(dir.join("config").join("settings.toml"), b"key=value").unwrap();
        fs::write(dir.join("options.txt"), b"render_distance=12").unwrap();
        dir
    }

    fn count_snapshot_objects(instance_dir: &Path) -> usize {
        // Snapshots write into the one content store; a store captured before the migration still
        // holds its blobs in `snapshot-objects`. Count both, so a test about reachability is the
        // same test before and after the move.
        let object_stores = [
            snapshot_objects_dir(instance_dir),
            snapshot_store_paths(instance_dir).content_objects_dir(),
        ];
        object_stores
            .iter()
            .filter_map(|root| fs::read_dir(root).ok())
            .flat_map(|prefixes| prefixes.filter_map(Result::ok))
            .map(|prefix| {
                fs::read_dir(prefix.path())
                    .map(|entries| entries.filter_map(Result::ok).count())
                    .unwrap_or(0)
            })
            .sum()
    }

    /// Make `link` point at `target`: a junction on Windows (no administrator needed) and a
    /// symlink elsewhere. Returns whether the link exists, so a test can fail rather than pass
    /// without exercising it.
    fn make_folder_link(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false);
            made && std::fs::symlink_metadata(link)
                .map(|metadata| metadata.file_type().is_symlink())
                .unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    /// Whether any object store still holds a file with this object name: the snapshots write into
    /// the content store, and a store captured before the migration is in `snapshot-objects`.
    fn blob_exists_in_any_store(instance_dir: &Path, hash: &str) -> bool {
        snapshot_blob_path(instance_dir, hash).is_file()
            || snapshot_store_paths(instance_dir)
                .content_object_path(hash)
                .is_file()
    }

    fn hash_of_first_blob(dir: &Path, id: &str) -> String {
        let manifest = read_manifest_file(&snapshot_manifest_path(dir, id), id).unwrap();
        manifest
            .files
            .iter()
            .filter_map(|file| file.blob_sha256.as_deref().or(file.sha256.as_deref()))
            .next()
            .expect("snapshot records a blob hash")
            .to_string()
    }

    /// Two instances with identical content, so their snapshots share one blob
    /// in the app-wide object store. The instances live under `<data>/instances`
    /// so the reachability scan derives the right app root.
    fn two_instances_sharing_a_blob(tmp: &TempDir) -> (PathBuf, PathBuf, String, Snapshot) {
        let instances = tmp.path().join("instances");
        let a = instances.join("inst-a");
        let b = instances.join("inst-b");
        for dir in [&a, &b] {
            fs::create_dir_all(dir.join("mods")).unwrap();
            fs::write(dir.join("mods").join("shared.jar"), b"same bytes in both").unwrap();
        }
        let snap_a = create_snapshot(&a, Some("a")).unwrap();
        let _snap_b = create_snapshot(&b, Some("b")).unwrap();
        let hash = hash_of_first_blob(&a, &snap_a.id);
        (a, b, hash, snap_a)
    }

    #[test]
    fn review_a_manifest_naming_a_malformed_hash_keeps_the_objects_it_names() {
        let tmp = TempDir::new().unwrap();
        let instances = tmp.path().join("instances");
        let a = instances.join("inst-a");
        fs::create_dir_all(a.join("mods")).unwrap();
        fs::write(a.join("mods").join("kept.jar"), b"keep me").unwrap();
        let snap = create_snapshot(&a, Some("a")).unwrap();
        let hash = hash_of_first_blob(&a, &snap.id);

        // A record that names an object it cannot spell is still a record: the entries it names
        // properly keep their objects, and the malformed name matches no object at all.
        let manifest_path = snapshot_manifest_path(&a, &snap.id);
        let mut manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        manifest["files"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "relative_path": "mods/other.jar",
                "size": 3,
                "sha256": "not-a-sha256",
                "blob_sha256": "not-a-sha256",
            }));
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

        super::prune_unreferenced_objects_with_grace(&a, Some(std::time::Duration::ZERO)).unwrap();
        assert!(
            blob_exists_in_any_store(&a, &hash),
            "a manifest that names an object must keep it, whatever else it spells wrong"
        );
    }

    #[test]
    fn a_snapshot_is_present_absent_or_an_error_never_guessed() {
        let tmp = TempDir::new().unwrap();
        let inst = tmp.path().join("inst");
        fs::create_dir_all(&inst).unwrap();
        assert_eq!(super::snapshot_present(&inst, "snap-1"), Ok(false));
        fs::create_dir_all(snapshot_manifest_path(&inst, "snap-1").parent().unwrap()).unwrap();
        fs::write(snapshot_manifest_path(&inst, "snap-1"), b"{}").unwrap();
        assert_eq!(super::snapshot_present(&inst, "snap-1"), Ok(true));
        assert!(super::snapshot_present(&inst, "../escape").is_err());
    }

    /// "Cannot tell" whether a restore holds the instance is an error, never "no restore": every
    /// caller that skips work during a restore would otherwise go ahead in the middle of one.
    #[test]
    fn a_restore_marker_that_cannot_be_checked_is_an_error_not_absent() {
        let tmp = TempDir::new().unwrap();
        let inst = tmp.path().join("inst");
        fs::create_dir_all(&inst).unwrap();
        let marker = inst.join(RESTORE_MARKER);
        let error = super::restore_in_progress_with(&inst, |path| {
            if path == marker {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                fs::symlink_metadata(path)
            }
        })
        .expect_err("cannot tell is not \"no restore\"");
        assert!(error.contains(RESTORE_MARKER), "{error}");

        assert_eq!(super::restore_in_progress(&inst), Ok(false));
        fs::write(&marker, b"{}").unwrap();
        assert_eq!(super::restore_in_progress(&inst), Ok(true));
    }

    #[test]
    fn review_list_snapshots_refuses_when_snapshot_folder_metadata_fails() {
        let tmp = TempDir::new().unwrap();
        let inst = tmp.path().join("inst");
        fs::create_dir_all(&inst).unwrap();
        let snapshots = snapshots_dir(&inst);
        let error = super::list_snapshots_with(&inst, |path| {
            if path == snapshots {
                Err(std::io::Error::other("metadata unavailable"))
            } else {
                fs::symlink_metadata(path)
            }
        })
        .expect_err("cannot tell whether snapshots exist, so listing must fail");
        assert!(
            error.to_string().contains("metadata unavailable"),
            "the reason is reported: {error}"
        );
    }

    #[test]
    fn review_delete_keeps_blob_when_an_instance_location_is_a_link() {
        let tmp = TempDir::new().unwrap();
        let (a, b, hash, snap_a) = two_instances_sharing_a_blob(&tmp);
        // The other instance is reached through a link. Which objects it holds cannot be judged
        // without following a tree this collection was not asked about, so nothing is deleted.
        let link = tmp.path().join("instances").join("linked");
        if !make_folder_link(&b, &link) {
            eprintln!(
                "skipped: this process cannot create a folder link, so the check does not run"
            );
            return;
        }
        fs::remove_file(snapshot_manifest_path(&a, &snap_a.id)).unwrap();

        let error =
            super::prune_unreferenced_objects_with_grace(&a, Some(std::time::Duration::ZERO))
                .expect_err("a linked instance must stop the collection");
        assert!(
            error.contains("is a link") && error.contains(&link.display().to_string()),
            "the refusal names the link: {error}"
        );
        assert!(
            blob_exists_in_any_store(&a, &hash),
            "a collection that cannot judge a linked instance must delete nothing"
        );
    }

    #[test]
    fn review_delete_keeps_blob_referenced_only_from_each_trash_root() {
        for trash_root in ["recently-deleted", "recently-deleted-games"] {
            let tmp = TempDir::new().unwrap();
            let (a, b, hash, snap_a) = two_instances_sharing_a_blob(&tmp);
            assert!(
                blob_exists_in_any_store(&a, &hash),
                "setup: shared blob should exist"
            );

            // The other snapshot travels with its instance into Recently
            // deleted; its `.agora_snapshots` folder is inside the moved folder.
            let trashed = tmp.path().join(trash_root).join("entry-b").join("instance");
            fs::create_dir_all(trashed.parent().unwrap()).unwrap();
            fs::rename(&b, &trashed).unwrap();

            delete_snapshot(&a, &snap_a.id).unwrap();
            assert!(
                blob_exists_in_any_store(&a, &hash),
                "{trash_root}: blob needed only by a trashed snapshot was deleted"
            );
        }
    }

    #[test]
    fn review_delete_keeps_blob_when_a_trash_root_cannot_be_listed() {
        let tmp = TempDir::new().unwrap();
        let instances = tmp.path().join("instances");
        let a = instances.join("inst-a");
        fs::create_dir_all(a.join("mods")).unwrap();
        fs::write(a.join("mods").join("only.jar"), b"only here").unwrap();
        let snap = create_snapshot(&a, Some("a")).unwrap();
        let hash = hash_of_first_blob(&a, &snap.id);

        // The root exists but cannot be listed (a file where a directory was
        // expected). There may be a snapshot in it: "can't tell" keeps the blob.
        fs::write(tmp.path().join("recently-deleted"), b"not a directory").unwrap();

        delete_snapshot(&a, &snap.id).unwrap();
        assert!(
            blob_exists_in_any_store(&a, &hash),
            "an unreadable trash root must keep the blob"
        );
    }

    // Shared blobs live in one app-wide object store. An unreadable sibling
    // manifest must count as "may still reference this blob".
    #[test]
    fn review_delete_keeps_shared_blob_when_another_manifest_is_unreadable() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("inst-a");
        let b = tmp.path().join("inst-b");
        for dir in [&a, &b] {
            fs::create_dir_all(dir.join("mods")).unwrap();
            fs::write(dir.join("mods").join("shared.jar"), b"same bytes in both").unwrap();
        }
        let snap_a = create_snapshot(&a, Some("a")).unwrap();
        let snap_b = create_snapshot(&b, Some("b")).unwrap();

        let manifest_a =
            read_manifest_file(&snapshot_manifest_path(&a, &snap_a.id), &snap_a.id).unwrap();
        let hash = manifest_a
            .files
            .iter()
            .filter_map(|file| file.blob_sha256.as_deref().or(file.sha256.as_deref()))
            .next()
            .expect("snapshot a records a blob hash")
            .to_string();
        assert!(
            blob_exists_in_any_store(&a, &hash),
            "setup: shared blob should exist before delete"
        );

        // Snapshot b still needs the blob, but its manifest cannot be read
        // right now (a sharing violation or a half-written file looks the same).
        fs::write(snapshot_manifest_path(&b, &snap_b.id), b"{ not json").unwrap();

        delete_snapshot(&a, &snap_a.id).unwrap();

        assert!(
            blob_exists_in_any_store(&a, &hash),
            "shared blob {hash} was removed while snapshot {} may still need it",
            snap_b.id
        );
    }

    #[test]
    fn prune_unreferenced_objects_keeps_blobs_when_a_manifest_is_unreadable() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("inst-a");
        let b = tmp.path().join("inst-b");
        for dir in [&a, &b] {
            fs::create_dir_all(dir.join("mods")).unwrap();
            fs::write(dir.join("mods").join("shared.jar"), b"same bytes in both").unwrap();
        }
        let snap_a = create_snapshot(&a, Some("a")).unwrap();
        let snap_b = create_snapshot(&b, Some("b")).unwrap();
        let before = count_snapshot_objects(&a);
        assert!(before > 0);

        // Healthy store: everything is referenced, nothing is pruned.
        prune_unreferenced_objects(&a).unwrap();
        assert_eq!(count_snapshot_objects(&a), before);

        // Snapshot a goes away; b's manifest is unreadable: keep every blob.
        fs::remove_file(snapshot_manifest_path(&a, &snap_a.id)).unwrap();
        fs::write(snapshot_manifest_path(&b, &snap_b.id), b"{ not json").unwrap();
        prune_unreferenced_objects(&a).unwrap();
        assert_eq!(count_snapshot_objects(&a), before);
    }

    #[test]
    fn delete_still_removes_blobs_nothing_references_and_ignores_helper_json() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("inst-a");
        fs::create_dir_all(a.join("mods")).unwrap();
        fs::write(a.join("mods").join("only.jar"), b"only here").unwrap();
        let snap = create_snapshot(&a, Some("a")).unwrap();
        // Helper files that are not manifests must not block cleanup.
        fs::write(snapshots_dir(&a).join("live-file-index.json"), b"garbage").unwrap();
        fs::write(snapshots_dir(&a).join("mutation-journal.json"), b"garbage").unwrap();
        assert!(count_snapshot_objects(&a) > 0);
        delete_snapshot_collecting(&a, &snap.id, Some(std::time::Duration::ZERO)).unwrap();
        assert!(!snapshot_objects_dir(&a).exists() || count_snapshot_objects(&a) == 0);
    }

    #[test]
    fn create_and_list_snapshot() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);

        let snap = create_snapshot(&inst, Some("before-update")).unwrap();
        assert_eq!(snap.label.as_deref(), Some("before-update"));
        assert!(snap.file_count > 0);
        assert!(snap.size_estimate > 0);

        let snaps = list_snapshots(&inst).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].id, snap.id);
    }

    #[test]
    fn snapshots_reuse_content_addressed_objects() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);

        let first = create_snapshot(&inst, Some("first")).unwrap();
        let object_count = count_snapshot_objects(&inst);
        let second = create_snapshot(&inst, Some("second")).unwrap();

        assert_ne!(first.id, second.id);
        assert_eq!(count_snapshot_objects(&inst), object_count);
        assert_eq!(
            snapshot_file_index(&inst, &first.id).unwrap(),
            snapshot_file_index(&inst, &second.id).unwrap()
        );
    }

    #[test]
    fn incremental_snapshot_reuses_unchanged_file_hashes() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);

        let first = create_snapshot(&inst, Some("first")).unwrap();
        let first_index = snapshot_file_index(&inst, &first.id).unwrap();
        fs::write(inst.join("options.txt"), b"render_distance=20").unwrap();

        assert!(!snapshot_matches_live_incremental(&inst, &first.id).unwrap());
        let second = create_snapshot(&inst, Some("second")).unwrap();
        let second_index = snapshot_file_index(&inst, &second.id).unwrap();
        let first_mod = first_index
            .iter()
            .find(|entry| entry.path == "mods/test.jar")
            .unwrap();
        let second_mod = second_index
            .iter()
            .find(|entry| entry.path == "mods/test.jar")
            .unwrap();
        assert_eq!(first_mod, second_mod);
        assert!(snapshot_matches_live_incremental(&inst, &second.id).unwrap());
    }

    #[test]
    fn snapshot_fingerprint_is_bound_to_its_manifest() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let snapshot = create_snapshot(&inst, Some("bound")).unwrap();
        let fingerprint = live_metadata_fingerprint(&inst).unwrap();
        write_snapshot_metadata_fingerprint(&inst, &snapshot.id, &fingerprint).unwrap();

        assert_eq!(
            read_snapshot_metadata_fingerprint(&inst, &snapshot.id).as_deref(),
            Some(fingerprint.as_str())
        );

        let manifest_path = snapshot_manifest_path(&inst, &snapshot.id);
        let mut manifest = fs::read(&manifest_path).unwrap();
        manifest.push(b'\n');
        fs::write(manifest_path, manifest).unwrap();
        assert!(read_snapshot_metadata_fingerprint(&inst, &snapshot.id).is_none());
    }

    #[test]
    fn prelaunch_scope_excludes_saves() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        fs::create_dir_all(inst.join("saves").join("world1")).unwrap();
        fs::write(
            inst.join("saves").join("world1").join("level.dat"),
            b"world data",
        )
        .unwrap();

        let scoped =
            create_snapshot_scoped(&inst, Some("pre-launch"), prelaunch_tracked_entries()).unwrap();
        let index = snapshot_file_index(&inst, &scoped.id).unwrap();
        assert!(index.iter().all(|entry| !entry.path.starts_with("saves/")));

        let full = create_snapshot(&inst, Some("backup")).unwrap();
        let full_index = snapshot_file_index(&inst, &full.id).unwrap();
        assert!(full_index
            .iter()
            .any(|entry| entry.path.starts_with("saves/")));
    }

    /// Restoring a pre-launch recovery point must not touch world data.
    ///
    /// The pre-launch scope deliberately omits `saves/`, so a restore that
    /// assumes the full [`TRACKED_ENTRIES`] scope moves worlds into the
    /// pre-restore backup, never promotes them back, and then deletes the
    /// backup — destroying every world in the instance.
    #[test]
    fn restoring_a_prelaunch_snapshot_preserves_worlds() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let world = inst.join("saves").join("world1");
        fs::create_dir_all(&world).unwrap();
        fs::write(world.join("level.dat"), b"world data").unwrap();
        fs::write(world.join("region.mca"), b"region data").unwrap();

        let scoped =
            create_snapshot_scoped(&inst, Some("pre-launch"), prelaunch_tracked_entries()).unwrap();

        // The player then plays: worlds change, and a mod is broken.
        fs::write(world.join("level.dat"), b"world data after playing").unwrap();
        fs::write(inst.join("mods").join("test.jar"), b"broken mod").unwrap();

        restore_snapshot(&inst, &scoped.id).unwrap();

        // In-scope content is rolled back...
        assert_eq!(
            fs::read(inst.join("mods").join("test.jar")).unwrap(),
            b"mod content"
        );
        // ...and out-of-scope worlds are left exactly as the game left them.
        assert_eq!(
            fs::read(world.join("level.dat")).unwrap(),
            b"world data after playing"
        );
        assert_eq!(fs::read(world.join("region.mca")).unwrap(), b"region data");
        assert!(!inst.join(".agora_pre_restore").exists());
    }

    #[test]
    fn a_recovery_scope_grows_to_cover_the_paths_an_operation_declares() {
        let scope = recovery_scope_for_writes(
            &["mods", "config"],
            [
                "kubejs/server_scripts/a.js",
                "mods/x.jar",
                "brand_new/y.cfg",
            ],
        )
        .unwrap();
        assert!(scope.contains(&"kubejs".to_string()));
        assert!(scope.contains(&"brand_new".to_string()));
        // Already-covered roots are not duplicated.
        assert_eq!(scope.iter().filter(|r| *r == "mods").count(), 1);
    }

    #[test]
    fn uncovered_writes_names_the_paths_a_scope_cannot_recover() {
        let uncovered = uncovered_writes(
            &["mods", "config"],
            ["mods/x.jar", "kubejs/a.js", "defaultconfigs/b.toml"],
        )
        .unwrap();
        assert_eq!(uncovered, vec!["kubejs/a.js", "defaultconfigs/b.toml"]);

        assert!(uncovered_writes(&["mods"], ["mods/x.jar"])
            .unwrap()
            .is_empty());
    }

    /// A write path must not be able to name the launcher's own state, or an
    /// operation could "cover" — and therefore replace — the object store.
    #[test]
    fn a_write_path_cannot_name_private_launcher_state() {
        assert!(recovery_scope_for_writes(&["mods"], [".agora_snapshots/x"]).is_err());
        assert!(uncovered_writes(&["mods"], ["../escape"]).is_err());
    }

    #[test]
    fn mutation_journal_bumps_and_reads_generation() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        mark_instance_mutated(&inst).unwrap();
        mark_instance_mutated(&inst).unwrap();
        assert_eq!(read_mutation_journal(&inst).unwrap().generation, 2);
    }

    #[test]
    fn prelaunch_reuse_follows_mutation_journal() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let snapshot =
            create_snapshot_scoped(&inst, Some("pre-launch"), prelaunch_tracked_entries()).unwrap();
        // Scoped snapshot creation now writes the reuse receipt from the same
        // tree traversal.
        assert!(prelaunch_snapshot_is_reusable(&inst, &snapshot.id));

        mark_instance_mutated(&inst).unwrap();
        assert!(!prelaunch_snapshot_is_reusable(&inst, &snapshot.id));
    }

    #[test]
    fn snapshot_metadata_receipts_can_be_replaced() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let snapshot = create_snapshot(&inst, Some("replace-receipt")).unwrap();

        write_snapshot_metadata_fingerprint(&inst, &snapshot.id, "first").unwrap();
        write_snapshot_metadata_fingerprint(&inst, &snapshot.id, "second").unwrap();

        assert_eq!(
            read_snapshot_metadata_fingerprint(&inst, &snapshot.id).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn prelaunch_reuse_rejects_a_full_scope_receipt() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let snapshot =
            create_snapshot_scoped(&inst, Some("pre-launch"), prelaunch_tracked_entries()).unwrap();
        assert!(prelaunch_snapshot_is_reusable(&inst, &snapshot.id));

        let full_scope_fingerprint = live_metadata_fingerprint(&inst).unwrap();
        write_snapshot_metadata_fingerprint(&inst, &snapshot.id, &full_scope_fingerprint).unwrap();

        assert!(!prelaunch_snapshot_is_reusable(&inst, &snapshot.id));
    }

    #[test]
    fn legacy_receipt_without_generation_is_not_journal_reused() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let snapshot =
            create_snapshot_scoped(&inst, Some("pre-launch"), prelaunch_tracked_entries()).unwrap();
        let manifest_bytes = fs::read(snapshot_manifest_path(&inst, &snapshot.id)).unwrap();
        let receipt = serde_json::json!({
            "schema_version": LIVE_METADATA_FINGERPRINT_SCHEMA_VERSION,
            "snapshot_id": snapshot.id,
            "fingerprint": "legacy-fingerprint",
            "snapshot_manifest_sha256": sha256_hex(&manifest_bytes),
        });
        fs::write(
            snapshot_fingerprint_path(&inst, &snapshot.id),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        assert!(!prelaunch_snapshot_is_reusable(&inst, &snapshot.id));
    }

    #[test]
    fn restore_bumps_the_mutation_journal() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        mark_instance_mutated(&inst).unwrap();
        let before = read_mutation_journal(&inst).unwrap().generation;
        let snap = create_snapshot(&inst, None).unwrap();
        fs::write(inst.join("mods").join("test.jar"), b"modified").unwrap();
        restore_snapshot(&inst, &snap.id).unwrap();
        assert!(read_mutation_journal(&inst).unwrap().generation > before);
    }

    #[test]
    fn snapshot_readiness_markers_are_transitional() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);

        assert_eq!(snapshot_readiness(&inst), SnapshotReadiness::Ready);
        mark_snapshot_pending(&inst).unwrap();
        assert_eq!(snapshot_readiness(&inst), SnapshotReadiness::Pending);
        mark_snapshot_failed(&inst, "test failure").unwrap();
        assert_eq!(snapshot_readiness(&inst), SnapshotReadiness::Failed);
        assert_eq!(
            snapshot_readiness_error(&inst).as_deref(),
            Some("test failure")
        );
        mark_snapshot_ready(&inst).unwrap();
        assert_eq!(snapshot_readiness(&inst), SnapshotReadiness::Ready);
    }

    #[test]
    fn snapshot_completion_does_not_report_a_failed_worker() {
        let tmp = TempDir::new().unwrap();
        let inst = tmp.path();
        let boundary = std::sync::Barrier::new(2);
        let observations = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut observations = Vec::new();
                for _ in 0..1024 {
                    boundary.wait();
                    observations.push(snapshot_readiness(inst));
                    boundary.wait();
                }
                observations
            });
            for _ in 0..1024 {
                mark_snapshot_pending(inst).unwrap();
                boundary.wait();
                mark_snapshot_ready(inst).unwrap();
                // Do not publish another pending marker while the reader is
                // still observing this completion.
                boundary.wait();
            }
            reader.join().unwrap()
        });
        assert!(
            observations
                .iter()
                .all(|state| *state != SnapshotReadiness::Failed),
            "a live worker finishing its snapshot must remain Pending or become Ready"
        );
        assert_eq!(snapshot_readiness(inst), SnapshotReadiness::Ready);
    }

    #[test]
    fn snapshot_readiness_rejects_invalid_or_unreadable_pending_markers() {
        let tmp = TempDir::new().unwrap();
        let marker = tmp.path().join(SNAPSHOT_PENDING_MARKER);
        for owner in ["0", "", "invalid-owner"] {
            fs::write(&marker, owner).unwrap();
            assert_eq!(snapshot_readiness(tmp.path()), SnapshotReadiness::Failed);
        }

        fs::remove_file(&marker).unwrap();
        // A directory at the marker path makes read_to_string fail on every
        // platform, including test environments running as an administrator.
        fs::create_dir(&marker).unwrap();
        assert_eq!(snapshot_readiness(tmp.path()), SnapshotReadiness::Failed);
    }

    /// The crash answer's test flow takes this full snapshot, so a world changed during the
    /// test must be put back with it.
    #[test]
    fn a_full_snapshot_restores_a_world_changed_during_a_test() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let world = inst.join("saves").join("world1");
        fs::create_dir_all(&world).unwrap();
        fs::write(world.join("level.dat"), b"world before the test").unwrap();

        let snap = create_snapshot(&inst, Some("crash-doctor-test")).unwrap();
        fs::write(world.join("level.dat"), b"world changed by the test").unwrap();

        let outcome = restore_snapshot(&inst, &snap.id).unwrap();

        assert!(outcome.restored_roots.iter().any(|root| root == "saves"));
        assert_eq!(
            fs::read(world.join("level.dat")).unwrap(),
            b"world before the test"
        );
    }

    #[test]
    fn restore_snapshot_preserves_content() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);

        let snap = create_snapshot(&inst, None).unwrap();

        fs::write(inst.join("mods").join("test.jar"), b"modified").unwrap();
        fs::write(inst.join("options.txt"), b"modified").unwrap();

        restore_snapshot(&inst, &snap.id).unwrap();

        assert_eq!(
            fs::read(inst.join("mods").join("test.jar")).unwrap(),
            b"mod content"
        );
        assert_eq!(
            fs::read(inst.join("options.txt")).unwrap(),
            b"render_distance=12"
        );

        assert!(!inst.join(".agora_pre_restore").exists());
    }

    #[test]
    fn snapshot_is_immutable() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);

        let snap = create_snapshot(&inst, None).unwrap();

        fs::write(inst.join("mods").join("test.jar"), b"changed").unwrap();

        let manifest =
            read_manifest_file(&snapshot_manifest_path(&inst, &snap.id), &snap.id).unwrap();
        let hash = manifest
            .files
            .iter()
            .find(|file| file.relative_path == "mods/test.jar")
            .unwrap()
            .blob_sha256
            .as_deref()
            .unwrap();
        let content = fs::read(
            snapshot_blob_source(&inst, hash, 11)
                .unwrap()
                .expect("the object is in a store"),
        )
        .unwrap();
        assert_eq!(content, b"mod content");
    }

    #[test]
    fn delete_snapshot_removes_zip() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);

        let snap = create_snapshot(&inst, None).unwrap();
        let manifest_path = snapshot_manifest_path(&inst, &snap.id);
        assert!(manifest_path.exists());

        // Grace zero: this test is about what deleting the last snapshot frees, and the fixture
        // wrote its objects a moment ago.
        delete_snapshot_collecting(&inst, &snap.id, Some(std::time::Duration::ZERO)).unwrap();
        assert!(!manifest_path.exists());
        assert_eq!(count_snapshot_objects(&inst), 0);
    }

    #[test]
    fn list_snapshots_empty_when_none() {
        let tmp = TempDir::new().unwrap();
        let snaps = list_snapshots(tmp.path()).unwrap();
        assert!(snaps.is_empty());
    }

    #[test]
    fn legacy_snapshot_without_hashes_remains_listable_and_restorable() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let id = "legacy-snapshot";
        fs::create_dir_all(snapshots_dir(&inst)).unwrap();

        let contents = b"legacy mod content";
        let snapshot = Snapshot {
            id: id.into(),
            label: Some("from-v1".into()),
            created_at: "2026-01-01T00:00:00Z".into(),
            file_count: 1,
            size_estimate: contents.len() as u64,
            origin: None,
            unreadable: None,
        };
        let legacy_manifest = serde_json::json!({
            "snapshot": snapshot,
            "files": [{
                "relative_path": "mods/legacy.jar",
                "size": contents.len()
            }]
        });
        write_test_archive(
            &snapshot_zip_path(&inst, id),
            &[
                ("mods/legacy.jar", contents.as_slice()),
                (
                    "manifest.json",
                    serde_json::to_vec_pretty(&legacy_manifest)
                        .unwrap()
                        .as_slice(),
                ),
            ],
        );

        let listed = list_snapshots(&inst).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);

        fs::write(inst.join("mods").join("test.jar"), b"current state").unwrap();
        restore_snapshot(&inst, id).unwrap();
        assert_eq!(
            fs::read(inst.join("mods").join("legacy.jar")).unwrap(),
            contents
        );
        assert!(!inst.join("mods").join("test.jar").exists());
    }

    #[test]
    fn restore_rejects_hash_tampering_before_live_mutation() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let snapshot = create_snapshot(&inst, None).unwrap();
        fs::write(inst.join("mods").join("test.jar"), b"current safe state").unwrap();

        let manifest =
            read_manifest_file(&snapshot_manifest_path(&inst, &snapshot.id), &snapshot.id).unwrap();
        let hash = manifest
            .files
            .iter()
            .find(|file| file.relative_path == "mods/test.jar")
            .unwrap()
            .blob_sha256
            .as_deref()
            .unwrap();
        // Fixture: a stored object of the recorded size whose bytes are no longer the recorded
        // ones. Restore must notice that and leave the live instance alone.
        let stored = snapshot_store_paths(&inst).content_object_path(hash);
        crate::content_store::protect::unprotect(&stored).unwrap();
        let same_length_other_bytes = vec![0u8; fs::metadata(&stored).unwrap().len() as usize];
        fs::write(&stored, &same_length_other_bytes).unwrap();

        let error = restore_snapshot(&inst, &snapshot.id).unwrap_err();
        assert!(error.contains("hash mismatch"));
        assert_eq!(
            fs::read(inst.join("mods").join("test.jar")).unwrap(),
            b"current safe state"
        );
        assert!(!inst.join(RESTORE_MARKER).exists());
    }

    #[test]
    fn partial_promotion_failure_restores_the_entire_current_state() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let snapshot = create_snapshot(&inst, None).unwrap();

        fs::write(inst.join("mods").join("test.jar"), b"new mod state").unwrap();
        fs::write(
            inst.join("config").join("settings.toml"),
            b"new config state",
        )
        .unwrap();
        fs::write(inst.join("options.txt"), b"new options state").unwrap();

        let error = restore_snapshot_impl(&inst, &snapshot.id, Some(1)).unwrap_err();
        assert!(error.contains("original instance state was restored"));
        assert_eq!(
            fs::read(inst.join("mods").join("test.jar")).unwrap(),
            b"new mod state"
        );
        assert_eq!(
            fs::read(inst.join("config").join("settings.toml")).unwrap(),
            b"new config state"
        );
        assert_eq!(
            fs::read(inst.join("options.txt")).unwrap(),
            b"new options state"
        );
        assert!(!inst.join(RESTORE_MARKER).exists());
    }

    /// A rollback that could not finish leaves the journal in place.
    ///
    /// Recovery is the only thing that knows what the instance looked like before the interrupted
    /// restore; removing its record when the rollback fails would leave a mixed instance with
    /// nothing naming the state it should go back to (MASTER_SPEC §32.11).
    #[test]
    fn a_failed_rollback_keeps_the_journal() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let pre = pre_restore_dir(&inst);
        fs::create_dir_all(pre.join("characters")).unwrap();
        fs::write(pre.join(PRE_RESTORE_OWNER_FILE), b"interrupted").unwrap();
        fs::write(pre.join("characters").join("hero.sav"), b"level 1").unwrap();
        fs::create_dir_all(inst.join("characters")).unwrap();
        fs::write(inst.join("characters").join("hero.sav"), b"partial").unwrap();
        fs::write(inst.join(RESTORE_MARKER), b"interrupted").unwrap();
        // A leftover file where the rollback needs its displacement folder, so the rollback cannot
        // even start: the recovery has to report that and leave its record alone.
        fs::write(
            inst.join(".agora_failed_restore_interrupted-interrupted"),
            b"in the way",
        )
        .unwrap();
        RestoreJournal {
            schema_version: RESTORE_JOURNAL_SCHEMA_VERSION,
            restore_id: "interrupted".into(),
            snapshot_id: "whatever".into(),
            original: vec![SnapshotRoot {
                name: "characters".into(),
                state: RootState::Directory,
            }],
            target: vec![SnapshotRoot {
                name: "characters".into(),
                state: RootState::Directory,
            }],
            committed: false,
            promoted: Vec::new(),
            backups: vec![BackupRoot {
                name: "characters".into(),
                identity: entry_identity(&pre.join("characters")).unwrap().unwrap(),
            }],
        }
        .write(&inst)
        .unwrap();

        let error = restore_snapshot(&inst, "missing-snapshot").unwrap_err();

        assert!(
            error.contains("rollback"),
            "the recovery says what it could not do: {error}"
        );
        assert!(
            restore_journal_path(&inst).exists(),
            "the journal is still there to recover from"
        );
    }

    /// A backup that is a link is seen as a link.
    ///
    /// A folder replaced by a link to a path that no longer exists is still a folder standing in the
    /// instance, and it is what a rollback has to put back. `exists()` follows the link, answers
    /// "no such thing", and leaves the link in the backup folder behind a failed rollback
    /// (MASTER_SPEC §32.13).
    #[cfg(windows)]
    #[test]
    fn a_rollback_puts_back_a_dangling_link_as_a_link() {
        use std::process::Command;

        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        fs::create_dir_all(inst.join("characters")).unwrap();
        fs::write(inst.join("characters").join("hero.sav"), b"level 1").unwrap();
        let snapshot = create_snapshot_scoped(
            &inst,
            Some("captured characters"),
            &["characters", "mods", "config"],
        )
        .unwrap();

        // The folder is now a junction to a place that does not exist.
        fs::remove_dir_all(inst.join("characters")).unwrap();
        let gone = tmp.path().join("gone");
        let link = inst.join("characters");
        let status = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&link)
            .arg(&gone)
            .status()
            .unwrap();
        assert!(status.success(), "the junction was not created");
        assert!(
            matches!(
                agora_game_api::probe(&link),
                agora_game_api::Probe::Present(agora_game_api::PresentKind::Symlink)
            ),
            "the fixture is a link that is there"
        );

        let error = restore_snapshot_impl(&inst, &snapshot.id, Some(0)).unwrap_err();

        assert!(
            error.contains("original instance state was restored"),
            "the rollback put the folder back: {error}"
        );
        assert!(
            matches!(
                agora_game_api::probe(&link),
                agora_game_api::Probe::Present(agora_game_api::PresentKind::Symlink)
            ),
            "the link is back where it was"
        );
        assert!(
            !restore_journal_path(&inst).exists(),
            "and the journal is only kept when a rollback could not finish"
        );
    }

    /// A folder the game no longer declares is restored by the same wholesale mechanism as any
    /// tracked one, so a failure at any promotion step is rolled back through the journal instead
    /// of leaving the folder half restored (MASTER_SPEC §32.7).
    #[test]
    fn an_interrupted_restore_of_a_retired_folder_rolls_back_at_every_step() {
        // `characters` is first so the injected failure reaches it before any tracked root: the
        // retired root's restore has no step of its own to interrupt. Every entry holds a file, so
        // each one is a promotion step that can be made to fail.
        const CAPTURED: &[&str] = &["characters", "mods", "config", "options.txt"];
        for step in 0..CAPTURED.len() {
            let tmp = TempDir::new().unwrap();
            let inst = make_instance(&tmp);
            fs::create_dir_all(inst.join("characters")).unwrap();
            fs::write(inst.join("characters").join("hero.sav"), b"level 1").unwrap();
            // Captured while `characters` was part of the scope; `TRACKED` no longer names it.
            let snapshot =
                create_snapshot_scoped(&inst, Some("captured characters"), CAPTURED).unwrap();

            fs::write(inst.join("characters").join("hero.sav"), b"level 9").unwrap();
            fs::write(inst.join("characters").join("new.sav"), b"created since").unwrap();
            fs::write(inst.join("config").join("settings.toml"), b"key=changed").unwrap();

            let error = restore_snapshot_impl(&inst, &snapshot.id, Some(step)).unwrap_err();
            assert!(
                error.contains("original instance state was restored"),
                "step {step}: {error}"
            );
            assert_eq!(
                fs::read(inst.join("characters").join("hero.sav")).unwrap(),
                b"level 9",
                "step {step}: the file the restore replaced is back"
            );
            assert_eq!(
                fs::read(inst.join("characters").join("new.sav")).unwrap(),
                b"created since",
                "step {step}: the file created since the capture is back"
            );
            assert_eq!(
                fs::read(inst.join("config").join("settings.toml")).unwrap(),
                b"key=changed",
                "step {step}"
            );
            assert!(
                !inst.join(RESTORE_MARKER).exists(),
                "step {step}: the marker is cleared"
            );
            assert!(
                !restore_journal_path(&inst).exists(),
                "step {step}: no journal is left to recover"
            );
        }
    }

    /// A root whose metadata cannot be read is cannot-tell, not absent.
    ///
    /// What a restore records about a root decides whether it is moved aside and whether an
    /// interruption removes it, so "I could not look" must never become "it is not there". The
    /// metadata lookup is injected so the failure can be exercised without the OS failing on cue.
    #[test]
    fn a_root_that_cannot_be_examined_is_cannot_tell_not_absent() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let refused = capture_root_states_with(&inst, &["mods"], |path| {
            if path.ends_with("mods") {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "denied",
                ))
            } else {
                fs::symlink_metadata(path)
            }
        })
        .expect_err("a root that cannot be examined is cannot-tell");
        assert!(
            refused.contains("mods") && refused.contains("cannot tell"),
            "{refused}"
        );

        // The control: what is there and what is not are still told apart.
        let states = capture_root_states_with(&inst, &["mods", "datapacks"], |path| {
            fs::symlink_metadata(path)
        })
        .unwrap();
        assert_eq!(states[0].state, RootState::Directory);
        assert_eq!(states[1].state, RootState::Absent);
    }

    // -- D1c: an interrupted restore does not wait for the next restore ---------------------

    /// A data root with an instance `inst` whose restore was cut off before it committed: the
    /// instance holds part of the snapshot, its real files wait in `.agora_pre_restore`.
    fn interrupted_restore_in_ctx() -> (TempDir, crate::ctx::Ctx, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let ctx = crate::ctx::Ctx::for_testing(tmp.path().join("app"));
        crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        let inst = ctx.paths.instance_dir("inst").unwrap();
        fs::create_dir_all(inst.join("mods")).unwrap();
        fs::write(
            inst.join("mods").join("test.jar"),
            b"protected current state",
        )
        .unwrap();
        let pre = pre_restore_dir(&inst);
        fs::create_dir_all(&pre).unwrap();
        fs::write(pre.join(PRE_RESTORE_OWNER_FILE), b"interrupted").unwrap();
        fs::rename(inst.join("mods"), pre.join("mods")).unwrap();
        fs::create_dir_all(inst.join("mods")).unwrap();
        fs::write(
            inst.join("mods").join("test.jar"),
            b"partial snapshot state",
        )
        .unwrap();
        fs::write(inst.join(RESTORE_MARKER), b"interrupted").unwrap();
        RestoreJournal {
            schema_version: RESTORE_JOURNAL_SCHEMA_VERSION,
            restore_id: "interrupted".into(),
            snapshot_id: "whatever".into(),
            original: vec![SnapshotRoot {
                name: "mods".into(),
                state: RootState::Directory,
            }],
            target: vec![SnapshotRoot {
                name: "mods".into(),
                state: RootState::Directory,
            }],
            committed: false,
            promoted: Vec::new(),
            backups: vec![BackupRoot {
                name: "mods".into(),
                identity: entry_identity(&pre.join("mods")).unwrap().unwrap(),
            }],
        }
        .write(&inst)
        .unwrap();
        (tmp, ctx, inst)
    }

    fn rolled_back(inst: &Path) {
        assert_eq!(
            fs::read(inst.join("mods").join("test.jar")).unwrap(),
            b"protected current state"
        );
        assert!(!inst.join(RESTORE_MARKER).exists());
        assert!(!pre_restore_dir(inst).exists());
        assert!(!restore_journal_path(inst).exists());
    }

    #[test]
    fn the_next_writer_rolls_back_an_interrupted_restore() {
        let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
        drop(
            crate::instance_runtime::InstanceGuard::for_mutation(&ctx, "inst", "a change").unwrap(),
        );
        rolled_back(&inst);
    }

    #[test]
    fn startup_rolls_back_an_interrupted_restore() {
        let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
        let (actions, warnings) = crate::staged_apply::recover_instances(&ctx);
        rolled_back(&inst);
        assert!(
            actions.iter().any(|line| line.contains("restore")),
            "{actions:?} {warnings:?}"
        );
    }

    /// Startup never rolls a restore back under a game another Agora is running: the instance
    /// guard's liveness check, not only its lock.
    #[test]
    fn startup_leaves_an_interrupted_restore_alone_while_its_game_runs() {
        let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
        let generation = crate::instance_runtime::publish_starting(&ctx.paths, "inst").unwrap();
        let me = crate::process_identity::capture_self().unwrap();
        crate::instance_runtime::publish_running(&ctx.paths, "inst", &generation, me).unwrap();

        let (_actions, warnings) = crate::staged_apply::recover_instances(&ctx);

        assert_eq!(
            fs::read(inst.join("mods").join("test.jar")).unwrap(),
            b"partial snapshot state",
            "nothing moved under the running game"
        );
        assert!(restore_journal_path(&inst).exists());
        assert!(!warnings.is_empty());
    }

    /// Publish a live runtime lease for `id`, the way another Agora running the game does.
    fn run_the_game(ctx: &crate::ctx::Ctx, id: &str) {
        let generation = crate::instance_runtime::publish_starting(&ctx.paths, id).unwrap();
        let me = crate::process_identity::capture_self().unwrap();
        crate::instance_runtime::publish_running(&ctx.paths, id, &generation, me).unwrap();
    }

    /// Every file under `root`, by path, with its bytes (the snapshot bookkeeping aside).
    fn files_of(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut files = std::collections::BTreeMap::new();
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                if path == root.join(".agora_snapshots") {
                    continue;
                }
                if fs::symlink_metadata(&path).unwrap().is_dir() {
                    folders.push(path);
                } else {
                    let name = path.strip_prefix(root).unwrap().display().to_string();
                    files.insert(name, fs::read(&path).unwrap());
                }
            }
        }
        files
    }

    /// `agora instance recover` (and the banner's Try again / Keep files aside) never settles or
    /// moves an interrupted restore under a game another Agora is running (review A1).
    #[test]
    fn resolving_an_interrupted_restore_while_its_game_runs_is_busy_and_moves_nothing() {
        for keep_aside in [false, true] {
            let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
            run_the_game(&ctx, "inst");
            let before = files_of(&inst);

            let resolution = crate::instance_recovery::resolve(&ctx, "inst", keep_aside).unwrap();

            assert!(
                resolution.busy.is_some(),
                "keep_aside {keep_aside}: {resolution:?}"
            );
            assert!(resolution.settled.is_empty() && resolution.kept_at.is_empty());
            assert_eq!(files_of(&inst), before, "keep_aside {keep_aside}");
            assert!(pre_restore_dir(&inst).is_dir());
        }
    }

    /// A guard the user allowed while the game runs (a save backup while playing) must not roll an
    /// interrupted restore back under the game: it is refused, and the restore stays (review A3).
    #[test]
    fn a_guard_allowed_while_the_game_runs_does_not_settle_a_restore_under_the_game() {
        let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
        run_the_game(&ctx, "inst");
        let before = files_of(&inst);

        let refused = crate::instance_runtime::InstanceGuard::for_mutation_while_running(
            &ctx,
            "inst",
            "a save backup",
        )
        .unwrap_err();

        assert_eq!(refused.code(), "ERR_INSTANCE_NEEDS_ATTENTION", "{refused}");
        assert_eq!(
            files_of(&inst),
            before,
            "nothing moved under the running game"
        );

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let refused = runtime
            .block_on(
                crate::instance_runtime::InstanceGuard::for_mutation_while_running_async(
                    &ctx,
                    "inst",
                    "a save backup",
                ),
            )
            .unwrap_err();
        assert_eq!(refused.code(), "ERR_INSTANCE_NEEDS_ATTENTION", "{refused}");
        assert_eq!(files_of(&inst), before);
    }

    /// The same guard on an idle instance settles the restore as every writer does.
    #[test]
    fn a_guard_allowed_while_the_game_runs_settles_a_restore_when_no_game_runs() {
        let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
        drop(
            crate::instance_runtime::InstanceGuard::for_mutation_while_running(
                &ctx,
                "inst",
                "a save backup",
            )
            .unwrap(),
        );
        rolled_back(&inst);
    }

    /// Keeping a restore aside checks its backup folder before it moves anything: a link there
    /// refuses the whole keep-aside, so the journal and marker are never half moved (review N).
    #[test]
    fn keeping_a_restore_aside_with_a_linked_backup_folder_moves_nothing() {
        let (tmp, ctx, inst) = interrupted_restore_in_ctx();
        // A journal recovery cannot read, so the way out is keeping it aside.
        fs::write(restore_journal_path(&inst), b"{ half written").unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir_all(elsewhere.join("mods")).unwrap();
        fs::write(elsewhere.join("mods").join("theirs.jar"), b"not agora's").unwrap();
        let pre = pre_restore_dir(&inst);
        fs::rename(&pre, tmp.path().join("real-backup")).unwrap();
        assert!(
            make_folder_link(&elsewhere, &pre),
            "this process cannot create a folder link, so the check must not be skipped silently"
        );

        let result = crate::instance_recovery::resolve(&ctx, "inst", true);

        assert!(
            result.as_ref().map_or(true, |done| done.kept_at.is_empty()),
            "{result:?}"
        );
        assert_eq!(
            fs::read(restore_journal_path(&inst)).unwrap(),
            b"{ half written",
            "the journal was not moved"
        );
        assert!(
            inst.join(RESTORE_MARKER).exists(),
            "the marker was not moved"
        );
        assert_eq!(
            fs::read(elsewhere.join("mods").join("theirs.jar")).unwrap(),
            b"not agora's"
        );
    }

    // -- Review batch 2: what recovery may move, and through what --------------------------

    /// Recovery never writes through a backup folder that is a link: rolling back would move the
    /// folder's target into the instance and delete it afterwards (review batch 2, C).
    #[test]
    fn recovery_never_writes_through_a_linked_backup_folder() {
        let (tmp, ctx, inst) = interrupted_restore_in_ctx();
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir_all(elsewhere.join("mods")).unwrap();
        fs::write(elsewhere.join("mods").join("theirs.jar"), b"not agora's").unwrap();
        let pre = pre_restore_dir(&inst);
        fs::rename(&pre, tmp.path().join("real-backup")).unwrap();
        assert!(
            make_folder_link(&elsewhere, &pre),
            "this process cannot create a folder link, so the check must not be skipped silently"
        );
        let outside = files_of(&elsewhere);

        let refused =
            crate::instance_runtime::InstanceGuard::for_mutation(&ctx, "inst", "a change")
                .unwrap_err();

        assert_eq!(refused.code(), "ERR_INSTANCE_NEEDS_ATTENTION", "{refused}");
        assert_eq!(files_of(&elsewhere), outside, "nothing outside changed");
        assert_eq!(
            fs::read(inst.join("mods").join("test.jar")).unwrap(),
            b"partial snapshot state",
            "nothing inside moved either"
        );
        assert!(restore_journal_path(&inst).exists());
        assert!(fs::symlink_metadata(&pre).unwrap().file_type().is_symlink());
    }

    /// A journal is evidence read from disk: a root name that leaves the instance, or that names
    /// Agora's own records, refuses recovery before anything moves (review batch 2, D).
    #[test]
    fn a_restore_journal_naming_a_root_no_snapshot_may_have_needs_a_hand_and_moves_nothing() {
        for (bad, state) in [
            ("../mods", RootState::Directory),
            (".agora", RootState::Absent),
        ] {
            let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
            fs::create_dir_all(inst.join(".agora")).unwrap();
            fs::write(inst.join(".agora").join("instance-icon.png"), b"icon").unwrap();
            let mut journal = RestoreJournal::read(&inst).unwrap().unwrap();
            journal.original.push(SnapshotRoot {
                name: bad.into(),
                state,
            });
            journal.target.push(SnapshotRoot {
                name: bad.into(),
                state: RootState::Directory,
            });
            journal.write(&inst).unwrap();
            let around = inst.parent().unwrap().to_path_buf();
            let before = files_of(&around);

            let refused =
                crate::instance_runtime::InstanceGuard::for_mutation(&ctx, "inst", "a change")
                    .unwrap_err();

            assert_eq!(
                refused.code(),
                "ERR_INSTANCE_NEEDS_ATTENTION",
                "{bad}: {refused}"
            );
            assert_eq!(files_of(&around), before, "{bad}: nothing moved");
            assert!(restore_journal_path(&inst).exists(), "{bad}");
        }
    }

    /// A drive-relative name joins to a path outside the instance on Windows (`C:` replaces the
    /// whole path), so the scope rule refuses every name the strict path rule refuses.
    #[test]
    fn a_scope_root_must_be_a_name_the_strict_path_rule_allows() {
        for bad in ["C:", "saves:stream", "saves.", "CON"] {
            assert!(validate_scope_root(bad).is_err(), "{bad}");
        }
        for good in ["saves", "options.txt", LOADOUTS_SCOPE_ROOT] {
            assert!(validate_scope_root(good).is_ok(), "{good}");
        }
    }

    /// The marker names the restore it belongs to: a journal whose marker names another restore is
    /// not this instance's record of one (review batch 2, D).
    #[test]
    fn a_restore_marker_naming_another_restore_needs_a_hand_and_moves_nothing() {
        let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
        fs::write(inst.join(RESTORE_MARKER), b"another-restore").unwrap();
        let before = files_of(&inst);

        let refused =
            crate::instance_runtime::InstanceGuard::for_mutation(&ctx, "inst", "a change")
                .unwrap_err();

        assert_eq!(refused.code(), "ERR_INSTANCE_NEEDS_ATTENTION", "{refused}");
        assert_eq!(files_of(&inst), before, "nothing moved");
    }

    /// A restore cut off after writing its journal and before promoting `saves` (absent before it
    /// began): a `saves` the player made since is not the restore's, so rollback leaves it in place,
    /// untouched, and says so: the pre-restore state plus the player's own work (review batch 2, D).
    #[test]
    fn rollback_keeps_a_root_the_player_made_after_the_crash() {
        let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
        let mut journal = RestoreJournal::read(&inst).unwrap().unwrap();
        journal.original.push(SnapshotRoot {
            name: "saves".into(),
            state: RootState::Absent,
        });
        journal.target.push(SnapshotRoot {
            name: "saves".into(),
            state: RootState::Directory,
        });
        journal.write(&inst).unwrap();
        fs::create_dir_all(inst.join("saves").join("world")).unwrap();
        fs::write(
            inst.join("saves").join("world").join("level.dat"),
            b"the player's world",
        )
        .unwrap();

        let (actions, warnings) = crate::staged_apply::recover_instances(&ctx);

        rolled_back(&inst);
        assert_eq!(
            fs::read(inst.join("saves").join("world").join("level.dat")).unwrap(),
            b"the player's world",
            "the player's world is where it was, byte for byte: {actions:?} {warnings:?}"
        );
        let saves: Vec<String> = files_of(&inst)
            .into_keys()
            .filter(|name| name.contains("saves") || name.ends_with("level.dat"))
            .collect();
        assert_eq!(
            saves.len(),
            1,
            "nothing was moved or copied aside: {saves:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|line| line.contains("saves") && line.contains("left in place")),
            "the report names it: {warnings:?}"
        );
    }

    /// The same rule through `restore_snapshot`: the outcome of the next restore names the root an
    /// earlier rollback left in place (review batch 2, D).
    #[test]
    fn a_restore_outcome_names_a_root_rollback_left_in_place() {
        let (_tmp, _ctx, inst) = interrupted_restore_in_ctx();
        let mut journal = RestoreJournal::read(&inst).unwrap().unwrap();
        journal.original.push(SnapshotRoot {
            name: "saves".into(),
            state: RootState::Absent,
        });
        journal.target.push(SnapshotRoot {
            name: "saves".into(),
            state: RootState::Directory,
        });
        journal.write(&inst).unwrap();
        fs::create_dir_all(inst.join("saves").join("world")).unwrap();
        fs::write(
            inst.join("saves").join("world").join("level.dat"),
            b"the player's world",
        )
        .unwrap();

        let recovery = recover_interrupted_restore(&inst).unwrap();

        assert_eq!(recovery.left_in_place, vec!["saves".to_string()]);
        assert_eq!(
            fs::read(inst.join("saves").join("world").join("level.dat")).unwrap(),
            b"the player's world"
        );
        let notes = recovery_notes(&recovery);
        assert!(
            notes
                .iter()
                .any(|note| note.contains("saves") && note.contains("left in place")),
            "{notes:?}"
        );
        // An in-process restore reports the same in its outcome.
        let error = combine_restore_error("x".into(), Ok(recovery));
        assert!(
            error.contains("saves") && error.contains("left in place"),
            "{error}"
        );
    }

    /// The other side of the rule above: a root the journal recorded, as the file on disk it still
    /// is, before promoting it is the restore's, so rollback removes it and keeps nothing aside.
    #[test]
    fn rollback_removes_a_root_its_journal_proves_it_promoted() {
        let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
        fs::create_dir_all(inst.join("shaderpacks")).unwrap();
        fs::write(inst.join("shaderpacks").join("from-snapshot.zip"), b"x").unwrap();
        let mut journal = RestoreJournal::read(&inst).unwrap().unwrap();
        journal.original.push(SnapshotRoot {
            name: "shaderpacks".into(),
            state: RootState::Absent,
        });
        journal.target.push(SnapshotRoot {
            name: "shaderpacks".into(),
            state: RootState::Directory,
        });
        // The fixture's `mods` is the partial restore's too: recorded as it was promoted.
        for (name, rel, bytes) in [
            (
                "mods",
                "mods/test.jar",
                b"partial snapshot state".as_slice(),
            ),
            (
                "shaderpacks",
                "shaderpacks/from-snapshot.zip",
                b"x".as_slice(),
            ),
        ] {
            journal.promoted.push(PromotedRoot {
                name: name.into(),
                identity: identity_of(&inst.join(name)).unwrap().unwrap(),
                files: vec![PromotedFile {
                    relative_path: rel.into(),
                    size: bytes.len() as u64,
                    sha256: sha256_hex(bytes),
                }],
            });
        }
        journal.write(&inst).unwrap();

        let recovery = recover_interrupted_restore(&inst).unwrap();

        assert!(!inst.join("shaderpacks").exists());
        assert_eq!(
            recovery,
            RestoreRecovery::default(),
            "nothing unproven was there"
        );
        rolled_back(&inst);
        drop(ctx);
    }

    /// Finishing a committed restore removes the backups its journal records and nothing else: a
    /// file it does not name in the backup folder is kept aside, not deleted (review batch 2, D).
    #[test]
    fn finishing_a_committed_restore_keeps_what_its_journal_does_not_name() {
        let (_tmp, _ctx, inst) = interrupted_restore_in_ctx();
        let mut journal = RestoreJournal::read(&inst).unwrap().unwrap();
        journal.committed = true;
        journal.write(&inst).unwrap();
        fs::write(
            pre_restore_dir(&inst).join("notes.txt"),
            b"not the restore's",
        )
        .unwrap();

        let kept = recover_interrupted_restore(&inst).unwrap();

        assert!(!pre_restore_dir(&inst).exists());
        assert!(!restore_journal_path(&inst).exists());
        assert_eq!(
            fs::read(inst.join("mods").join("test.jar")).unwrap(),
            b"partial snapshot state",
            "the committed restore stays"
        );
        let kept = kept.kept.expect("what was kept is reported");
        assert!(
            files_of(&kept)
                .into_iter()
                .any(|(name, bytes)| name.ends_with("notes.txt") && bytes == b"not the restore's"),
            "{}",
            kept.display()
        );
        assert!(
            !files_of(&inst)
                .values()
                .any(|bytes| bytes == b"protected current state"),
            "the recorded backup is removed"
        );
    }

    /// A journal that cannot be read is kept, with the evidence, and the instance waits for a hand
    /// (it used to read as "no journal" and be ignored for good).
    #[test]
    fn a_damaged_restore_journal_is_kept_and_has_a_way_out() {
        let (_tmp, ctx, inst) = interrupted_restore_in_ctx();
        fs::write(restore_journal_path(&inst), b"{ half written").unwrap();

        let refused =
            crate::instance_runtime::InstanceGuard::for_mutation(&ctx, "inst", "a change")
                .unwrap_err();
        assert_eq!(refused.code(), "ERR_INSTANCE_NEEDS_ATTENTION", "{refused}");
        assert!(restore_journal_path(&inst).exists());
        assert!(pre_restore_dir(&inst).exists(), "the evidence is kept");
        let pending = crate::instance_recovery::pending(&ctx, "inst").unwrap();
        assert!(pending
            .iter()
            .any(|item| item.kind == crate::instance_recovery::PendingKind::SnapshotRestore));

        let resolution = crate::instance_recovery::resolve(&ctx, "inst", true).unwrap();
        assert_eq!(resolution.kept_at.len(), 1, "{resolution:?}");
        let kept = PathBuf::from(&resolution.kept_at[0]);
        assert!(kept.join(RESTORE_JOURNAL_FILE).exists());
        assert!(kept
            .join(PRE_RESTORE_DIR)
            .join("mods")
            .join("test.jar")
            .exists());
        assert!(
            crate::instance_runtime::InstanceGuard::for_mutation(&ctx, "inst", "a change").is_ok()
        );
    }

    #[test]
    fn an_interrupted_restore_is_recovered_before_a_new_attempt() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        fs::write(
            inst.join("mods").join("test.jar"),
            b"protected current state",
        )
        .unwrap();

        let pre = pre_restore_dir(&inst);
        fs::create_dir_all(&pre).unwrap();
        fs::write(pre.join(PRE_RESTORE_OWNER_FILE), b"interrupted").unwrap();
        fs::rename(inst.join("mods"), pre.join("mods")).unwrap();
        fs::create_dir_all(inst.join("mods")).unwrap();
        fs::write(
            inst.join("mods").join("test.jar"),
            b"partial snapshot state",
        )
        .unwrap();
        fs::write(inst.join(RESTORE_MARKER), b"interrupted").unwrap();
        RestoreJournal {
            schema_version: RESTORE_JOURNAL_SCHEMA_VERSION,
            restore_id: "interrupted".into(),
            snapshot_id: "whatever".into(),
            original: vec![SnapshotRoot {
                name: "mods".into(),
                state: RootState::Directory,
            }],
            target: vec![SnapshotRoot {
                name: "mods".into(),
                state: RootState::Directory,
            }],
            committed: false,
            promoted: Vec::new(),
            backups: vec![BackupRoot {
                name: "mods".into(),
                identity: entry_identity(&pre.join("mods")).unwrap().unwrap(),
            }],
        }
        .write(&inst)
        .unwrap();

        let error = restore_snapshot(&inst, "missing-snapshot").unwrap_err();
        assert!(error.contains("not found"));
        assert_eq!(
            fs::read(inst.join("mods").join("test.jar")).unwrap(),
            b"protected current state"
        );
        assert!(!inst.join(RESTORE_MARKER).exists());
        assert!(!pre.exists());
        assert!(!restore_journal_path(&inst).exists());
    }

    /// A root that did not exist before the restore has no backup entry, so
    /// the old marker-plus-backup-directory scheme could not know it had been
    /// promoted and left it in place — a state that is neither the original
    /// instance nor the snapshot.
    #[test]
    fn recovery_removes_a_root_that_did_not_exist_before_the_restore() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        fs::remove_dir_all(inst.join("shaderpacks")).unwrap();

        // Simulate a crash right after `shaderpacks/` was promoted: it exists
        // live, and nothing was backed up for it.
        fs::create_dir_all(inst.join("shaderpacks")).unwrap();
        fs::write(inst.join("shaderpacks").join("from-snapshot.zip"), b"x").unwrap();
        let pre = pre_restore_dir(&inst);
        fs::create_dir_all(&pre).unwrap();
        fs::write(pre.join(PRE_RESTORE_OWNER_FILE), b"crashed").unwrap();
        fs::write(inst.join(RESTORE_MARKER), b"crashed").unwrap();
        RestoreJournal {
            schema_version: RESTORE_JOURNAL_SCHEMA_VERSION,
            restore_id: "crashed".into(),
            snapshot_id: "whatever".into(),
            original: vec![SnapshotRoot {
                name: "shaderpacks".into(),
                state: RootState::Absent,
            }],
            target: vec![SnapshotRoot {
                name: "shaderpacks".into(),
                state: RootState::Directory,
            }],
            committed: false,
            // The restore journals each root, as the file it is, before promoting it.
            promoted: vec![PromotedRoot {
                name: "shaderpacks".into(),
                identity: identity_of(&inst.join("shaderpacks")).unwrap().unwrap(),
                files: vec![PromotedFile {
                    relative_path: "shaderpacks/from-snapshot.zip".into(),
                    size: 1,
                    sha256: sha256_hex(b"x"),
                }],
            }],
            backups: Vec::new(),
        }
        .write(&inst)
        .unwrap();

        let error = restore_snapshot(&inst, "missing-snapshot").unwrap_err();
        assert!(error.contains("not found"));
        assert!(
            !inst.join("shaderpacks").exists(),
            "the promoted root should have been undone"
        );
    }

    /// An orphaned backup is where the only surviving copy of the worlds ends
    /// up under the pre-v4 restore bug. It must never be deleted on sight.
    #[test]
    fn an_orphaned_recovery_backup_is_preserved_not_deleted() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let pre = pre_restore_dir(&inst);
        fs::create_dir_all(pre.join("saves").join("world1")).unwrap();
        fs::write(
            pre.join("saves").join("world1").join("level.dat"),
            b"the only copy",
        )
        .unwrap();

        let snap = create_snapshot(&inst, None).unwrap();
        let outcome = restore_snapshot(&inst, &snap.id).unwrap();

        let preserved = outcome
            .preserved_recovery_dir
            .expect("orphaned backup should be reported");
        let preserved = Path::new(&preserved);
        assert!(preserved.exists(), "orphaned backup was deleted");
        assert_eq!(
            fs::read(preserved.join("saves").join("world1").join("level.dat")).unwrap(),
            b"the only copy"
        );
    }

    /// A marker written by a pre-journal build cannot tell us what was in
    /// flight, so recovery must refuse rather than guess.
    #[test]
    fn a_legacy_interrupted_marker_is_reported_not_improvised() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let pre = pre_restore_dir(&inst);
        fs::create_dir_all(&pre).unwrap();
        fs::write(pre.join("options.txt"), b"pre-restore options").unwrap();
        fs::write(inst.join(RESTORE_MARKER), b"restore in progress").unwrap();

        let snap_error = restore_snapshot(&inst, "missing-snapshot").unwrap_err();
        assert!(
            snap_error.contains("cannot be determined"),
            "unexpected error: {snap_error}"
        );
        // The evidence survives, under a name that says what it is.
        let preserved: Vec<_> = fs::read_dir(&inst)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".agora_orphaned_backup_")
            })
            .collect();
        assert_eq!(preserved.len(), 1);
        assert_eq!(
            fs::read(preserved[0].path().join("options.txt")).unwrap(),
            b"pre-restore options"
        );
    }

    /// Restoring must report what it covered, so a caller can tell an exact
    /// restore from one that merely did not destroy anything.
    #[test]
    fn restore_reports_its_coverage() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        fs::create_dir_all(inst.join("saves").join("world1")).unwrap();
        fs::write(inst.join("saves").join("world1").join("level.dat"), b"w").unwrap();

        let scoped =
            create_snapshot_scoped(&inst, Some("pre-launch"), prelaunch_tracked_entries()).unwrap();
        let outcome = restore_snapshot(&inst, &scoped.id).unwrap();
        assert_eq!(outcome.coverage, RestoreCoverageKind::Exact);
        assert!(outcome.restored_roots.iter().any(|r| r == "mods"));
        assert!(
            outcome.preserved_roots.iter().any(|r| r == "saves"),
            "a pre-launch restore must report that worlds were left alone"
        );

        let full = create_snapshot(&inst, Some("backup")).unwrap();
        let outcome = restore_snapshot(&inst, &full.id).unwrap();
        assert!(outcome.restored_roots.iter().any(|r| r == "saves"));
        assert!(outcome.preserved_roots.is_empty());
    }

    /// A legacy manifest carries no scope, so restore must not infer deletion
    /// authority from a root's absence — and must say the restore was partial.
    #[test]
    fn a_legacy_snapshot_preserves_roots_it_cannot_account_for() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        let id = "legacy-scopeless";
        fs::create_dir_all(snapshots_dir(&inst)).unwrap();
        let blob = crate::content_store::place_object_from_file(
            &snapshot_store_paths(&inst),
            &inst.join("options.txt"),
        )
        .unwrap();
        let manifest = serde_json::json!({
            "schema_version": 3,
            "snapshot": {
                "id": id,
                "label": "legacy",
                "created_at": "2024-01-01T00:00:00Z",
                "file_count": 1,
                "size_estimate": blob.1,
            },
            "files": [{
                "relative_path": "options.txt",
                "size": blob.1,
                "sha256": blob.0,
                "blob_sha256": blob.0,
            }],
        });
        fs::write(
            snapshot_manifest_path(&inst, id),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        fs::create_dir_all(inst.join("saves").join("world1")).unwrap();
        fs::write(inst.join("saves").join("world1").join("level.dat"), b"w").unwrap();

        let outcome = restore_snapshot(&inst, id).unwrap();
        assert_eq!(outcome.coverage, RestoreCoverageKind::LegacyPartial);
        assert_eq!(outcome.restored_roots, vec!["options.txt".to_string()]);
        // mods/ and saves/ were never proven to be outside the snapshot, so
        // they stay exactly as they are.
        assert!(inst.join("mods").join("test.jar").exists());
        assert_eq!(
            fs::read(inst.join("saves").join("world1").join("level.dat")).unwrap(),
            b"w"
        );
    }

    /// The scope comparison a restore and the "no longer tracked" notice both ask: a declared
    /// folder covers itself and everything under it, compared component by component.
    #[test]
    fn scope_comparison_follows_path_components() {
        let declared = ["state/config", "characters"];
        assert!(scope_contains(&declared, "characters"));
        assert!(scope_contains(&declared, "characters/hero.sav"));
        assert!(scope_contains(&declared, "characters/nested/deep.sav"));
        assert!(scope_contains(&declared, "state/config/a.toml"));
        // A sibling that shares a prefix with a declared folder is a different folder.
        assert!(!scope_contains(&declared, "characters-old/hero.sav"));
        assert!(!scope_contains(&declared, "state"));
        assert!(!scope_contains(&declared, "state/configs/a.toml"));

        // The case rule is the platform's: case-insensitive where the file system is (Windows,
        // macOS), exact on Linux.
        let insensitive = !cfg!(target_os = "linux");
        assert_eq!(
            scope_contains(&declared, "CHARACTERS/hero.sav"),
            insensitive
        );
        assert_eq!(
            scope_contains(&declared, "State/Config/a.toml"),
            insensitive
        );

        // A path mapped inside a folder does not own that folder: `user` is not tracked just
        // because `user/Plugins.txt` is (MASTER_SPEC §32.7).
        assert!(!scope_contains(&["user/Plugins.txt"], "user"));
    }

    // -- Review batch 6 (S1): promoted tree content proof, backup proof, marker & retirement order

    /// S1: if the player adds or edits files inside a promoted directory after a crash, its root
    /// identity still matches, so rollback must preserve the modified tree aside and report it
    /// rather than deleting it recursively.
    #[test]
    fn rollback_preserves_promoted_root_when_player_adds_or_edits_files_inside() {
        let tmp = TempDir::new().unwrap();
        let inst = make_instance(&tmp);
        fs::create_dir_all(inst.join("saves").join("original")).unwrap();
        fs::write(
            inst.join("saves").join("original").join("level.dat"),
            b"original player world",
        )
        .unwrap();
        let snap = create_snapshot_scoped(
            &inst,
            Some("before crash"),
            &["saves", "mods", "config", "options.txt"],
        )
        .unwrap();

        // Player played before attempting restore: different original world.
        fs::write(
            inst.join("saves").join("original").join("level.dat"),
            b"newer original world",
        )
        .unwrap();

        // Interrupt a restore right after `saves` is promoted (`fail_after_promotions` after
        // `saves` is promoted — simulate manually by doing a restore that fails on the 2nd root,
        // or by inspecting/simulating crash after promotion).
        // Let's simulate the exact crash state that `restore_snapshot_impl` leaves after promoting
        // `saves`: backup in `.agora_pre_restore`, `saves` promoted from snapshot, journal + marker.
        let restore_id = "s1-crash-after-promote";
        let pre = pre_restore_dir(&inst);
        fs::create_dir_all(&pre).unwrap();
        fs::write(pre.join(PRE_RESTORE_OWNER_FILE), restore_id.as_bytes()).unwrap();
        fs::rename(inst.join("saves"), pre.join("saves")).unwrap();
        fs::create_dir_all(inst.join("saves").join("original")).unwrap();
        fs::write(
            inst.join("saves").join("original").join("level.dat"),
            b"original player world",
        )
        .unwrap();
        fs::write(inst.join(RESTORE_MARKER), restore_id.as_bytes()).unwrap();
        RestoreJournal {
            schema_version: RESTORE_JOURNAL_SCHEMA_VERSION,
            restore_id: restore_id.into(),
            snapshot_id: snap.id,
            original: vec![SnapshotRoot {
                name: "saves".into(),
                state: RootState::Directory,
            }],
            target: vec![SnapshotRoot {
                name: "saves".into(),
                state: RootState::Directory,
            }],
            committed: false,
            promoted: vec![PromotedRoot {
                name: "saves".into(),
                identity: identity_of(&inst.join("saves")).unwrap().unwrap(),
                files: vec![PromotedFile {
                    relative_path: "saves/original/level.dat".into(),
                    size: b"original player world".len() as u64,
                    sha256: sha256_hex(b"original player world"),
                }],
            }],
            backups: vec![BackupRoot {
                name: "saves".into(),
                identity: entry_identity(&pre.join("saves")).unwrap().unwrap(),
            }],
        }
        .write(&inst)
        .unwrap();

        // After the crash, the player creates a new world inside the promoted `saves` folder.
        fs::create_dir_all(inst.join("saves").join("player_new_world")).unwrap();
        fs::write(
            inst.join("saves")
                .join("player_new_world")
                .join("level.dat"),
            b"player new world after crash",
        )
        .unwrap();

        let recovery = recover_interrupted_restore(&inst).unwrap();

        assert_eq!(
            fs::read(inst.join("saves").join("original").join("level.dat")).unwrap(),
            b"newer original world",
            "the pre-restore backup was put back"
        );
        let kept = recovery
            .kept
            .expect("the promoted root with player additions must be preserved aside, not deleted");
        assert!(
            files_of(&kept)
                .into_iter()
                .any(|(name, bytes)| name.contains("player_new_world")
                    && bytes == b"player new world after crash"),
            "player's new world after crash must survive in kept: {}",
            kept.display()
        );
    }

    /// S1: a missing restore marker is needs-a-hand, not accepted, on both rollback and committed
    /// cleanup.
    #[test]
    fn missing_restore_marker_needs_a_hand_and_moves_nothing() {
        for committed in [false, true] {
            let (_tmp, _ctx, inst) = interrupted_restore_in_ctx();
            let mut journal = RestoreJournal::read(&inst).unwrap().unwrap();
            journal.committed = committed;
            journal.write(&inst).unwrap();
            fs::remove_file(inst.join(RESTORE_MARKER)).unwrap();
            let before = files_of(&inst);

            let err = recover_interrupted_restore(&inst)
                .expect_err("a missing restore marker must refuse recovery");
            assert!(
                err.contains("marker") || err.contains("restore"),
                "committed={committed}: {err}"
            );
            assert_eq!(
                files_of(&inst),
                before,
                "committed={committed}: nothing moved when marker is missing"
            );
            assert!(
                restore_journal_path(&inst).exists(),
                "committed={committed}: journal kept"
            );
        }
    }

    /// S1: rollback and committed cleanup require operation-bound proof for backup roots before
    /// restoring or deleting them.
    #[test]
    fn backup_roots_require_operation_bound_proof() {
        // Uncommitted rollback must refuse to restore a backup whose identity does not match or
        // whose `.agora_pre_restore` lacks the restore owner marker.
        {
            let (_tmp, _ctx, inst) = interrupted_restore_in_ctx();
            fs::remove_file(pre_restore_dir(&inst).join(PRE_RESTORE_OWNER_FILE)).unwrap();
            let before = files_of(&inst);
            let err = recover_interrupted_restore(&inst)
                .expect_err("rollback must refuse backup dir without owner marker");
            assert!(err.contains("owner marker"), "{err}");
            assert_eq!(files_of(&inst), before, "nothing moved on refusal");
        }
        {
            let (_tmp, _ctx, inst) = interrupted_restore_in_ctx();
            // Move the original aside first so it keeps its inode: deleting it and recreating
            // the name at once can reuse the inode on Linux, which no identity check can see.
            fs::rename(
                pre_restore_dir(&inst).join("mods"),
                _tmp.path().join("mods-original"),
            )
            .unwrap();
            fs::create_dir_all(pre_restore_dir(&inst).join("mods")).unwrap();
            fs::write(
                pre_restore_dir(&inst).join("mods").join("unproven.jar"),
                b"unrelated folder",
            )
            .unwrap();
            let before = files_of(&inst);
            let err = recover_interrupted_restore(&inst)
                .expect_err("rollback must refuse backup root without matching identity proof");
            assert!(err.contains("operation-bound proof"), "{err}");
            assert_eq!(files_of(&inst), before, "nothing moved on refusal");
        }

        // Committed cleanup must not delete an unproven backup folder at `.agora_pre_restore/mods`.
        let (_tmp, _ctx, inst) = interrupted_restore_in_ctx();
        let mut journal = RestoreJournal::read(&inst).unwrap().unwrap();
        journal.committed = true;
        journal.write(&inst).unwrap();
        // Replace the backup `mods` with another folder of the same name.
        // Moved aside, not deleted, so the impostor cannot reuse its inode (see above).
        fs::rename(
            pre_restore_dir(&inst).join("mods"),
            _tmp.path().join("mods-original"),
        )
        .unwrap();
        fs::create_dir_all(pre_restore_dir(&inst).join("mods")).unwrap();
        fs::write(
            pre_restore_dir(&inst).join("mods").join("unproven.jar"),
            b"unrelated folder",
        )
        .unwrap();

        let recovery = recover_interrupted_restore(&inst);
        // Either it refuses before deleting, or it keeps the unproven folder aside; it must NEVER
        // delete `unproven.jar`.
        match recovery {
            Ok(done) => {
                let kept = done
                    .kept
                    .expect("unproven backup folder must be kept aside, not deleted");
                assert!(
                    files_of(&kept)
                        .into_iter()
                        .any(|(name, bytes)| name.ends_with("unproven.jar")
                            && bytes == b"unrelated folder"),
                    "unproven backup was deleted instead of kept"
                );
            }
            Err(_) => {
                assert_eq!(
                    fs::read(pre_restore_dir(&inst).join("mods").join("unproven.jar")).unwrap(),
                    b"unrelated folder",
                    "unproven backup stays intact on refusal"
                );
            }
        }
    }

    /// S1: retiring the journal happens before removing the last ownership proof (`RESTORE_MARKER`).
    #[test]
    fn retires_restore_journal_before_removing_restore_marker() {
        let (_tmp, _ctx, inst) = interrupted_restore_in_ctx();
        let mut journal = RestoreJournal::read(&inst).unwrap().unwrap();
        journal.committed = true;
        journal.write(&inst).unwrap();
        // Hold the marker open without FILE_SHARE_DELETE on Windows (or make inst read-only on Unix?
        // Actually on Windows opening without share_delete fails remove_file on the marker).
        #[cfg(windows)]
        let _held_marker = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 1;
            fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(inst.join(RESTORE_MARKER))
                .unwrap()
        };

        #[cfg(windows)]
        {
            let err = finish_committed_restore(&inst, &journal)
                .expect_err("marker cannot be removed while held");
            assert!(err.contains("marker"), "{err}");
            assert!(
                !restore_journal_path(&inst).exists(),
                "journal must be retired BEFORE removing the last ownership proof (marker)"
            );
            assert!(
                inst.join(RESTORE_MARKER).exists(),
                "marker stays until it can be removed"
            );
        }
    }

    /// S1: if a root was originally absent before the restore, and the player edits a file inside
    /// the promoted directory after the crash (keeping the directory identity and even the file's
    /// name), rollback leaves the edited directory untouched in place and reports it.
    #[test]
    fn rollback_leaves_edited_absent_promoted_root_in_place() {
        let (_tmp, _ctx, inst) = interrupted_restore_in_ctx();
        fs::create_dir_all(inst.join("saves").join("world")).unwrap();
        fs::write(
            inst.join("saves").join("world").join("level.dat"),
            b"snapshot world",
        )
        .unwrap();
        let mut journal = RestoreJournal::read(&inst).unwrap().unwrap();
        journal.original.push(SnapshotRoot {
            name: "saves".into(),
            state: RootState::Absent,
        });
        journal.target.push(SnapshotRoot {
            name: "saves".into(),
            state: RootState::Directory,
        });
        journal.promoted.push(PromotedRoot {
            name: "saves".into(),
            identity: identity_of(&inst.join("saves")).unwrap().unwrap(),
            files: vec![PromotedFile {
                relative_path: "saves/world/level.dat".into(),
                size: b"snapshot world".len() as u64,
                sha256: sha256_hex(b"snapshot world"),
            }],
        });
        journal.write(&inst).unwrap();

        // Player edits the promoted file in place after the crash.
        fs::write(
            inst.join("saves").join("world").join("level.dat"),
            b"player edited world",
        )
        .unwrap();

        let recovery = recover_interrupted_restore(&inst).unwrap();

        assert_eq!(
            fs::read(inst.join("saves").join("world").join("level.dat")).unwrap(),
            b"player edited world",
            "edited promoted root that was absent before restore must stay untouched in place"
        );
        assert_eq!(recovery.left_in_place, vec!["saves".to_string()]);
        rolled_back(&inst);
    }

    fn write_test_archive(path: &Path, entries: &[(&str, &[u8])]) {
        let file = fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, contents) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(contents).unwrap();
        }
        zip.finish().unwrap();
    }
}

#[cfg(test)]
mod id_tests {
    use super::*;

    /// A manifest and the receipt beside an object are both `<name>.json` in the same folder, so an
    /// id that ends like a receipt would be read as a receipt: `list_snapshots` and the collector
    /// would skip the manifest and free the blobs it names (MASTER_SPEC §32.8).
    #[test]
    fn every_reserved_snapshot_id_is_refused() {
        for id in ["live-file-index", "mutation-journal", "snap.agora-verified"] {
            assert!(!looks_like_snapshot_manifest(&format!("{id}.json")));
            assert!(
                validate_snapshot_id(id).is_err(),
                "accepted reserved id {id}"
            );
            assert!(validate_snapshot_id(&id.to_ascii_uppercase()).is_err());
        }
        assert!(validate_snapshot_id("plain-id").is_ok());
    }
}
