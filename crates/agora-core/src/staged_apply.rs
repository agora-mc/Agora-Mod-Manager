//! Staged apply: the one durable way to put files into an instance (MASTER_SPEC §32.4).
//!
//! An apply collects its changes in a stage on the instance's own disk
//! (`<root>/.agora_stage/<operation id>/`), so every change is a rename, and journals them on the
//! §32.11 envelope before the first one happens. The promise is **the old instance or the new
//! one, after successful recovery — never a mix**:
//!
//! 1. [`Stage::begin`] settles any apply a crash left unresolved, then writes the journal (no
//!    changes yet) and the stage's ownership marker.
//! 2. [`Stage::write`], [`Stage::write_from`], [`Stage::remove`] and [`Stage::rename`] stage
//!    changes by [`StrictRelPath`], never by an absolute path; nothing in the instance changes yet.
//! 3. [`Stage::commit`] decides what happens to each file being replaced or removed, rewrites the
//!    journal with every planned move (flushed, with its folder), makes the moves, and then writes
//!    the journal's `committed` record. **That record is the commit point.** Before it, recovery
//!    rolls back; after it, recovery only finishes the cleanup.
//! 4. Cleanup removes the stage's backups and the journal.
//!
//! Rollback is decided from what is on disk, one step at a time, so a recovery that is itself cut
//! off by another crash simply runs again. Recovery runs through [`recovery::decide`]'s capability:
//! it may only move files below the instance folder and the stage the journal proves it owns (a
//! marker in the stage, and both folders' identities), never through a link.
//!
//! **Files the user changed are never deleted.** A file being replaced or removed is backed up in
//! the stage only when its bytes are what Agora last wrote ([`Expect::Agora`]); otherwise it is
//! moved to `<root>/.agora/moved-aside/` and reported, and nothing ever deletes it from there.
//!
//! This engine is game-agnostic and lives in core beside the recovery capability it extends; a
//! game package calls it with the instance guard it already holds.

use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-support"))]
use std::time::Duration;

use agora_game_api::StrictRelPath;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{LauncherError, LauncherResult};
use crate::instance_runtime::InstanceGuard;
use crate::lock_manager::{LockGuard, LockResource};
#[cfg(any(test, feature = "test-support"))]
use crate::lock_manager::{LockManager, LockRefusal};
use crate::process_identity;
use crate::recovery::{
    self, Decision, Envelope, FileStamp, JournalRead, JournalState, NoContentProof, OperationKind,
    OwnedPath, PathProof, RecoveryCapability,
};

#[path = "staged_apply_parent.rs"]
mod parent;
pub use parent::SnapshotParent;

/// The folder below an instance root that holds every stage and journal.
const STAGE_DIR: &str = ".agora_stage";
/// Where a file the user changed is kept, relative to the instance root.
const ASIDE_DIR: &str = ".agora/moved-aside";
/// The ownership marker inside each stage.
const MARKER: &str = ".owner.json";

/// The folder holding the stages and journals of the instance at `root`.
pub fn stage_root(root: &Path) -> PathBuf {
    root.join(STAGE_DIR)
}

/// What the caller knows about the file at a path it is about to replace or remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// Nothing should be there: an add. A file at the path refuses the commit.
    Absent,
    /// Agora last wrote a file with this SHA-256 (lowercase hex) there. If the file there still
    /// has it, it is Agora's and is replaced or removed; if not, the user changed it, and it is
    /// kept aside.
    Agora(String),
    /// There is no record of what Agora wrote: whatever is there is the user's and is kept aside.
    Unknown,
}

/// What an apply did besides the changes it was asked for.
#[derive(Debug, Default)]
pub struct ApplyReport {
    /// Files the user had changed, kept rather than replaced or removed.
    pub kept_aside: Vec<KeptAside>,
    /// The change is made, but removing Agora's backups of the old files did not finish. The next
    /// settle (an apply to this instance, or the next start) finishes it; nothing is wrong with the
    /// instance.
    pub cleanup_pending: bool,
    /// Non-fatal warnings raised while planning or cleaning up (e.g. a kept-aside copy edited
    /// before rollback).
    pub(crate) warnings: Vec<String>,
    /// Finalized parent record published in this commit, including every kept-aside file created.
    pub snapshot_parent: Option<SnapshotParent>,
}

/// What a commit that did not make its change left in the instance. Callers decide what to tell the
/// user from this, never from an error's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotApplied {
    /// Refused before any file moved: the instance never changed.
    Unchanged,
    /// Files moved, and every move was undone: the instance is as it was.
    RolledBack,
    /// Files moved, and putting them back did not finish. The journal is kept, and the next settle
    /// (an apply to this instance, or the next start) tries again; until then the instance may be
    /// part old, part new.
    RecoveryPending,
}

/// A commit that did not make its change: why, and what it left.
#[derive(Debug)]
pub struct ApplyError {
    /// What the instance is now.
    pub state: NotApplied,
    /// What went wrong.
    pub error: LauncherError,
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let left = match self.state {
            NotApplied::Unchanged => "nothing in the instance was changed",
            NotApplied::RolledBack => "every change to the instance was undone",
            NotApplied::RecoveryPending => {
                "putting the instance back did not finish; it will be tried again the next time \
                 Agora starts or changes this instance"
            }
        };
        write!(f, "{}; {left}.", self.error)
    }
}

impl std::error::Error for ApplyError {}

impl From<ApplyError> for LauncherError {
    fn from(failure: ApplyError) -> Self {
        LauncherError::Generic {
            code: failure.error.code().to_string(),
            message: failure.to_string(),
        }
    }
}

impl ApplyError {
    fn new(state: NotApplied, error: LauncherError) -> Self {
        ApplyError { state, error }
    }
}

/// A file the user changed, and where it was kept.
#[derive(Debug, Clone)]
pub struct KeptAside {
    /// Where the file was in the instance.
    pub path: StrictRelPath,
    /// Where it is now.
    pub kept_at: PathBuf,
}

/// What recovery did about one unresolved apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StagedRecovery {
    /// The apply had not reached its commit point: the instance is as it was before it, except
    /// where something else put a file in a place this apply had emptied. That file stays, and the
    /// one Agora would have put back is left at `left_at` (never deleted).
    RolledBack {
        operation: String,
        left_at: Vec<PathBuf>,
    },
    /// The apply had committed: its cleanup was finished.
    Finished { operation: String },
    /// Another Agora holds the instance lock: its apply may still be running. Nothing was touched.
    Busy(String),
    /// The journal cannot be acted on safely. Nothing was touched, and the journal was kept.
    NeedsHand(String),
}

/// Where a test stops a commit, as a crash would (test seam).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// Before the planned moves are journaled.
    BeforePlan,
    /// After the plan is journaled, before the first move.
    AfterPlan,
    /// After this many moves.
    AfterMove(usize),
    /// After the caller's database change and its receipt committed, before the journal's
    /// `committed` record ([`Stage::commit_with_receipt`]).
    AfterReceipt,
    /// After the `committed` record, before any cleanup.
    AfterCommit,
    /// After this many backups were removed by the cleanup.
    AfterCleanup(usize),
    /// Not a crash: writing the journal's `committed` record fails, as a full or failing disk
    /// would make it.
    CommittedRecordFails,
}

// ---------------------------------------------------------------------------
// The journal
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum State {
    /// Changes may have been made; recovery rolls them back.
    Applying,
    /// The commit point was reached; recovery finishes the cleanup.
    Committed,
}

impl JournalState for State {
    const KIND: OperationKind = OperationKind::StagedApply;
}

/// Where a file that was replaced or removed went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "to", rename_all = "kebab-case")]
enum Previous {
    /// Into the stage: Agora's own file, deleted by the cleanup. `stamp` is the file as the plan
    /// judged it Agora's: it moves only while it is still that file.
    Backup {
        name: String,
        #[serde(default)]
        stamp: Option<FileStamp>,
    },
    /// Aside, below the instance root: the user's file, never deleted.
    Aside { path: String },
}

/// One planned change, in the order it is made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
enum Op {
    /// The staged file `staged` takes `path`; what was there went to `previous`. `made` is the
    /// staged file's stamp: a rollback takes back only the file it still describes.
    Write {
        path: String,
        staged: String,
        previous: Option<Previous>,
        #[serde(default)]
        made: Option<FileStamp>,
    },
    /// What was at `path` went to `previous`.
    Remove { path: String, previous: Previous },
    /// `from` became `to`. `made` is the file's stamp, as for a write.
    Rename {
        from: String,
        to: String,
        #[serde(default)]
        made: Option<FileStamp>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StagedJournal {
    #[serde(flatten)]
    envelope: Envelope<State>,
    instance_id: String,
    #[serde(default)]
    ops: Vec<Op>,
    /// The commit point is a row in `staged_apply_receipts` written with the caller's database
    /// change, not the `committed` record alone ([`Stage::commit_with_receipt`]).
    #[serde(default)]
    receipt: bool,
}

fn journal_path(root: &Path, operation: &str) -> PathBuf {
    stage_root(root).join(format!("{operation}.json"))
}

fn stage_dir(root: &Path, operation: &str) -> PathBuf {
    stage_root(root).join(operation)
}

// ---------------------------------------------------------------------------
// The stage
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Pending {
    Write {
        path: StrictRelPath,
        staged: String,
        expect: Expect,
    },
    Remove {
        path: StrictRelPath,
        expect: Expect,
    },
    RemoveAside {
        path: StrictRelPath,
        expected_sha256: String,
    },
    Rename {
        from: StrictRelPath,
        to: StrictRelPath,
    },
}

/// An apply being prepared under the instance guard. Dropping it without [`Self::commit`] changes
/// nothing in the instance and removes the stage.
pub struct Stage<'g> {
    guard: &'g InstanceGuard,
    root: PathBuf,
    dir: PathBuf,
    journal_path: PathBuf,
    journal: StagedJournal,
    pending: Vec<Pending>,
    reviewed: Vec<(StrictRelPath, Option<String>)>,
    parent: Option<SnapshotParent>,
    next_name: usize,
    /// Set by a commit that finished, or stopped by the test seam: nothing for `Drop` to do.
    settled: bool,
    crash: Option<Boundary>,
    /// Run after the plan is journaled, before the first move (test seam).
    #[cfg(test)]
    before_moves: Option<Box<dyn FnOnce()>>,
}

impl std::fmt::Debug for Stage<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stage")
            .field("root", &self.root)
            .field("operation", &self.journal.envelope.operation_id)
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl<'g> Stage<'g> {
    /// Start an apply to the instance at `root`, under its guard.
    ///
    /// An apply a crash left unresolved in this instance is settled first (rolled back, or its
    /// cleanup finished). One that cannot be settled safely refuses the new apply, so it is never
    /// overwritten.
    pub fn begin(guard: &'g InstanceGuard, root: &Path) -> LauncherResult<Self> {
        Self::begin_settling(guard, root, None)
    }

    /// [`Self::begin`] for a writer that also changes the database: an earlier apply whose commit
    /// point is a receipt ([`Self::commit_with_receipt`]) is judged by `conn`.
    pub fn begin_with_receipts(
        guard: &'g InstanceGuard,
        root: &Path,
        conn: &rusqlite::Connection,
    ) -> LauncherResult<Self> {
        Self::begin_settling(guard, root, Some(conn))
    }

    fn begin_settling(
        guard: &'g InstanceGuard,
        root: &Path,
        receipts: Option<&rusqlite::Connection>,
    ) -> LauncherResult<Self> {
        plain_directory(root)?;
        plain_or_absent(&stage_root(root))?;
        for outcome in settle(
            guard.lock(),
            guard.locks_root(),
            guard.instance_id(),
            root,
            None,
            receipts,
        ) {
            if let StagedRecovery::NeedsHand(reason) | StagedRecovery::Busy(reason) = outcome {
                return Err(refused(format!(
                    "An earlier change to this instance was interrupted and cannot be finished \
                     safely: {reason}"
                )));
            }
        }

        let resource = LockResource::Instance(guard.instance_id().to_string());
        let mut envelope = Envelope::new(&resource, State::Applying, Vec::new())?;
        let operation = envelope.operation_id.clone();
        let dir = stage_dir(root, &operation);
        std::fs::create_dir_all(&dir).map_err(|error| io(&dir, error))?;
        // Both folders' entries, so a power cut cannot lose the stage its journal names.
        recovery::sync_parent(&dir).map_err(|error| io(&dir, error))?;
        recovery::sync_parent(&stage_root(root)).map_err(|error| io(root, error))?;
        let marker = dir.join(MARKER);
        recovery::write_marker(&marker, &operation)?;
        let marked = |path: &Path| -> LauncherResult<OwnedPath> {
            let identity = recovery::path_identity(path)
                .map_err(|error| io(path, error))?
                .ok_or_else(|| refused(format!("{} vanished", path.display())))?;
            Ok(OwnedPath {
                path: path.to_path_buf(),
                proof: PathProof::MarkedIdentity {
                    at: marker.clone(),
                    identities: vec![identity],
                },
            })
        };
        envelope.owned = vec![marked(root)?, marked(&dir)?];
        let journal = StagedJournal {
            envelope,
            instance_id: guard.instance_id().to_string(),
            ops: Vec::new(),
            receipt: false,
        };
        let journal_path = journal_path(root, &operation);
        recovery::write(&journal_path, &journal)?;
        Ok(Stage {
            guard,
            root: root.to_path_buf(),
            dir,
            journal_path,
            journal,
            pending: Vec::new(),
            reviewed: Vec::new(),
            parent: None,
            next_name: 0,
            settled: false,
            crash: None,
            #[cfg(test)]
            before_moves: None,
        })
    }

    /// Stage `bytes` to become the file at `path`.
    pub fn write(
        &mut self,
        path: &StrictRelPath,
        bytes: &[u8],
        expect: Expect,
    ) -> LauncherResult<()> {
        self.claim(path)?;
        let staged = self.new_name("new");
        let file = self.dir.join(&staged);
        write_synced(&file, bytes)?;
        self.pending.push(Pending::Write {
            path: path.clone(),
            staged,
            expect,
        });
        Ok(())
    }

    /// Stage a copy of the file at `source` to become the file at `path`.
    pub fn write_from(
        &mut self,
        path: &StrictRelPath,
        source: &Path,
        expect: Expect,
    ) -> LauncherResult<()> {
        self.claim(path)?;
        let staged = self.new_name("new");
        let file = self.dir.join(&staged);
        copy_synced(source, &file)?;
        self.pending.push(Pending::Write {
            path: path.clone(),
            staged,
            expect,
        });
        Ok(())
    }

    /// Stage the file at `source` to become the file at `path`, moving it into the stage (it must be
    /// a file the caller owns, on the instance's disk or not: a move that cannot be a rename is a
    /// copy, synced, and the source removed).
    pub fn write_moving(
        &mut self,
        path: &StrictRelPath,
        source: &Path,
        expect: Expect,
    ) -> LauncherResult<()> {
        self.claim(path)?;
        let staged = self.new_name("new");
        let file = self.dir.join(&staged);
        if std::fs::rename(source, &file).is_ok() {
            // The caller may not have synced it: it is part of the change now, so make it durable,
            // and make it an ordinary file Agora can replace or remove later.
            writable(&file)?;
            sync_file(&file)?;
        } else {
            copy_synced(source, &file)?;
            std::fs::remove_file(source).map_err(|error| io(source, error))?;
        }
        self.pending.push(Pending::Write {
            path: path.clone(),
            staged,
            expect,
        });
        Ok(())
    }

    /// Stage a file the caller makes itself at the stage path it is given (a content-store link,
    /// for example), to become the file at `path`. The caller is responsible for the file's bytes
    /// being durable: a content-store object already is.
    pub fn write_with(
        &mut self,
        path: &StrictRelPath,
        expect: Expect,
        make: impl FnOnce(&Path) -> LauncherResult<()>,
    ) -> LauncherResult<()> {
        self.claim(path)?;
        let staged = self.new_name("new");
        make(&self.dir.join(&staged))?;
        self.pending.push(Pending::Write {
            path: path.clone(),
            staged,
            expect,
        });
        Ok(())
    }

    /// Stage the instance manifest (`instance_manifest.json`) becoming `manifest`, by the same rule
    /// [`crate::helpers::atomic_write_manifest`] follows: the same bytes; nothing when the file
    /// already says exactly this; and, for an older manifest version, its original bytes kept in
    /// `instance_manifest.json.v<N>.bak` (a backup with different bytes refuses).
    pub fn write_manifest(
        &mut self,
        manifest: &crate::models::InstanceManifest,
    ) -> LauncherResult<()> {
        let live = self.root.join("instance_manifest.json");
        let parts = crate::helpers::manifest_write_parts(&live, manifest)?;
        let Some(text) = parts.text else {
            return Ok(());
        };
        if let Some((backup, bytes)) = parts.backup {
            let name = backup
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| refused(format!("{} has no usable name", backup.display())))?
                .to_string();
            let backup = agora_game_api::RelPath::strict(name.as_str())
                .map_err(|error| refused(error.to_string()))?;
            self.write(&backup, &bytes, Expect::Absent)?;
        }
        let expect = match std::fs::read(&live) {
            Ok(bytes) => Expect::Agora(format!("{:x}", Sha256::digest(&bytes))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Expect::Absent,
            Err(error) => return Err(io(&live, error)),
        };
        let path = agora_game_api::RelPath::strict("instance_manifest.json")
            .map_err(|error| refused(error.to_string()))?;
        self.write(&path, &text, expect)
    }

    /// The stage folder, for a caller that must prepare it (grant a right the platform needs to
    /// move a protected file out of it, for example). Nothing in it is the caller's to change.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Bind the transaction to bytes (or absence) observed by a prior review,
    /// including files that influenced the review without being changed.
    pub fn require_reviewed(&mut self, path: &StrictRelPath, hash: Option<String>) {
        self.reviewed.push((path.clone(), hash));
    }

    /// Stage the removal of the file at `path`. A path with nothing there is not an error.
    pub fn remove(&mut self, path: &StrictRelPath, expect: Expect) -> LauncherResult<()> {
        self.claim(path)?;
        self.pending.push(Pending::Remove {
            path: path.clone(),
            expect,
        });
        Ok(())
    }

    /// Stage the removal of a file inside `.agora/moved-aside/` only while its bytes still match
    /// `expected_sha256`. Missing files are a no-op; modified files are left in place and named
    /// in `ApplyReport::warnings`.
    pub(super) fn remove_kept_aside(
        &mut self,
        path: &StrictRelPath,
        expected_sha256: &str,
    ) -> LauncherResult<()> {
        let spelling = path.as_str();
        let aside_prefix = agora_game_api::fold_path_case(&format!("{ASIDE_DIR}/"));
        if !agora_game_api::fold_path_case(spelling).starts_with(&aside_prefix) {
            return Err(refused(format!("{spelling} is not inside {ASIDE_DIR}")));
        }
        let taken = self.pending.iter().any(|change| match change {
            Pending::Write { path, .. }
            | Pending::Remove { path, .. }
            | Pending::RemoveAside { path, .. } => {
                agora_game_api::fold_path_case(path.as_str())
                    == agora_game_api::fold_path_case(spelling)
            }
            Pending::Rename { from, to } => {
                agora_game_api::fold_path_case(from.as_str())
                    == agora_game_api::fold_path_case(spelling)
                    || agora_game_api::fold_path_case(to.as_str())
                        == agora_game_api::fold_path_case(spelling)
            }
        });
        if taken {
            return Err(refused(format!(
                "{spelling} is already part of this change"
            )));
        }
        inspect(&self.root, spelling)?;
        self.pending.push(Pending::RemoveAside {
            path: path.clone(),
            expected_sha256: expected_sha256.to_string(),
        });
        Ok(())
    }

    pub(super) fn attach_parent(&mut self, parent: SnapshotParent) -> LauncherResult<()> {
        if self.parent.is_some() {
            return Err(refused("a pack migration record is already staged".into()));
        }
        self.claim(&parent::record_path())?;
        self.parent = Some(parent);
        Ok(())
    }

    /// Stage the rename of the file at `from` to `to`, which must be free.
    pub fn rename(&mut self, from: &StrictRelPath, to: &StrictRelPath) -> LauncherResult<()> {
        self.claim(from)?;
        self.claim(to)?;
        self.pending.push(Pending::Rename {
            from: from.clone(),
            to: to.clone(),
        });
        Ok(())
    }

    /// Run `hook` after the plan is journaled, before the first move (test seam).
    #[cfg(test)]
    pub(crate) fn before_moves(&mut self, hook: impl FnOnce() + 'static) {
        self.before_moves = Some(Box::new(hook));
    }

    /// Stop the next commit at `boundary`, as a crash would: nothing is rolled back and the stage
    /// is left for recovery (test seam).
    #[cfg(any(test, feature = "test-support"))]
    pub fn crash_at(&mut self, boundary: Boundary) {
        self.crash = Some(boundary);
    }

    /// Make the staged changes: all of them, or (after recovery) none.
    pub fn commit(self) -> Result<ApplyReport, ApplyError> {
        self.commit_inner(None)
    }

    /// Make the staged changes together with a database change. The files are moved first; then
    /// `change` and a receipt row for this apply are committed in **one** SQLite transaction on
    /// `conn`, which is the commit point: a crash before it leaves the old files (and no change), a
    /// crash after it is finished by recovery. If `change` or the transaction fails, the files are
    /// put back.
    pub fn commit_with_receipt<'c>(
        self,
        conn: &'c mut rusqlite::Connection,
        change: impl FnOnce(&rusqlite::Transaction<'_>) -> LauncherResult<()> + 'c,
    ) -> Result<ApplyReport, ApplyError> {
        self.commit_inner(Some(Box::new(ReceiptCommit {
            conn,
            change: Some(Box::new(change)),
        })))
    }

    fn commit_inner(
        mut self,
        mut receipt: Option<Box<ReceiptCommit<'_>>>,
    ) -> Result<ApplyReport, ApplyError> {
        let unchanged = |error| ApplyError::new(NotApplied::Unchanged, error);
        self.journal.receipt = receipt.is_some();
        if self.crash == Some(Boundary::BeforePlan) {
            return self.crashed();
        }
        // Nothing in the instance has changed if either fails: dropping the stage clears it.
        let (ops, mut report) = self.plan().map_err(unchanged)?;
        self.journal.ops = ops;
        recovery::write(&self.journal_path, &self.journal).map_err(unchanged)?;
        if self.crash == Some(Boundary::AfterPlan) {
            return self.crashed();
        }

        let mut moves = 0usize;
        let mut crashed = false;
        #[cfg(test)]
        if let Some(hook) = self.before_moves.take() {
            hook();
        }
        let applied = (|| -> LauncherResult<()> {
            for op in self.journal.ops.clone() {
                changed_since_planned(&self.root, &op)?;
                for (from, to) in forward_moves(&self.root, &self.dir, &op) {
                    move_file(&self.root, &from, &to)?;
                    moves += 1;
                    if self.crash == Some(Boundary::AfterMove(moves)) {
                        crashed = true;
                        return Err(crash_error());
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = applied {
            if crashed {
                return self.crashed();
            }
            // A real failure before the commit point: roll back now, through the same recovery
            // that would run after a crash.
            self.settled = true;
            let outcomes = self.settle_here(None, receipt.as_deref());
            return Err(ApplyError::new(rolled_back_or_pending(&outcomes), error));
        }

        if let Some(receipt) = receipt.as_deref_mut() {
            // The commit point: the caller's change and this apply's receipt, in one transaction.
            if let Err(error) = receipt.commit(&self.journal.envelope.operation_id) {
                self.settled = true;
                let outcomes = self.settle_here(None, Some(&*receipt));
                return Err(ApplyError::new(rolled_back_or_pending(&outcomes), error));
            }
            // Committed: from here on the change is made, whatever else fails.
            self.settled = true;
            if self.crash == Some(Boundary::AfterReceipt) {
                return Err(ApplyError::new(NotApplied::RecoveryPending, crash_error()));
            }
        }

        // The commit point (for an apply without a receipt), and the record that it was reached.
        self.journal.envelope.state = State::Committed;
        let recorded = if self.crash == Some(Boundary::CommittedRecordFails) {
            Err(LauncherError::Generic {
                code: "ERR_STAGED_APPLY".into(),
                message: "the journal's committed record could not be written (test seam)".into(),
            })
        } else {
            recovery::write(&self.journal_path, &self.journal)
        };
        self.settled = true;
        if let Err(error) = recorded {
            // The journal on disk still says `applying` (it is replaced whole, or not at all), so
            // settling judges the apply by its real commit point: the receipt, if it has one, or
            // else that record, which was not reached.
            let outcomes = self.settle_here(None, receipt.as_deref());
            if receipt.is_some()
                || outcomes
                    .iter()
                    .any(|outcome| matches!(outcome, StagedRecovery::Finished { .. }))
            {
                report.cleanup_pending = !outcomes
                    .iter()
                    .all(|outcome| matches!(outcome, StagedRecovery::Finished { .. }));
                return Ok(report);
            }
            return Err(ApplyError::new(rolled_back_or_pending(&outcomes), error));
        }
        if self.crash == Some(Boundary::AfterCommit) {
            return Err(ApplyError::new(NotApplied::RecoveryPending, crash_error()));
        }
        let cleanup_crash = match self.crash {
            Some(Boundary::AfterCleanup(n)) => Some(n),
            _ => None,
        };
        let outcomes = self.settle_here(cleanup_crash, receipt.as_deref());
        if cleanup_crash.is_some() {
            return Err(ApplyError::new(NotApplied::RecoveryPending, crash_error()));
        }
        if let Some(problem) = outcomes.iter().find(|outcome| {
            matches!(
                outcome,
                StagedRecovery::NeedsHand(_) | StagedRecovery::Busy(_)
            )
        }) {
            // The change is made; only its cleanup is left, and the next settle finishes it.
            eprintln!(
                "[staged-apply] the change was made, but its cleanup did not finish: {problem:?}"
            );
            report.cleanup_pending = true;
        }
        Ok(report)
    }

    /// Settle this instance's applies under the guard this stage holds, judging a receipt apply by
    /// the connection `receipt` commits on.
    fn settle_here(
        &self,
        cleanup_crash: Option<usize>,
        receipt: Option<&ReceiptCommit<'_>>,
    ) -> Vec<StagedRecovery> {
        match receipt {
            Some(receipt) => {
                let conn: &rusqlite::Connection = &*receipt.conn;
                settle(
                    self.guard.lock(),
                    self.guard.locks_root(),
                    self.guard.instance_id(),
                    &self.root,
                    cleanup_crash,
                    Some(conn),
                )
            }
            None => settle(
                self.guard.lock(),
                self.guard.locks_root(),
                self.guard.instance_id(),
                &self.root,
                cleanup_crash,
                None,
            ),
        }
    }

    fn crashed(mut self) -> Result<ApplyReport, ApplyError> {
        self.settled = true;
        Err(ApplyError::new(NotApplied::RecoveryPending, crash_error()))
    }

    /// Turn the staged changes into journaled moves, deciding where each replaced or removed file
    /// goes. Nothing in the instance changes here.
    fn plan(&mut self) -> LauncherResult<(Vec<Op>, ApplyReport)> {
        for (path, expected) in &self.reviewed {
            let actual = inspect(&self.root, path.as_str())?
                .map(|()| hash_file(&self.root.join(path.as_str())))
                .transpose()?;
            if &actual != expected {
                return Err(LauncherError::Generic {
                    code: "ERR_PACK_REVIEW_STALE".into(),
                    message: format!(
                        "{} changed after review. Review the operation again.",
                        path.as_str()
                    ),
                });
            }
        }
        let mut ops = Vec::new();
        let mut report = ApplyReport::default();
        let mut aside_taken = Vec::<String>::new();
        let mut kept_aside_records = Vec::<parent::KeptAsideRecord>::new();
        let pending = std::mem::take(&mut self.pending);
        for change in &pending {
            match change {
                Pending::Write {
                    path,
                    staged,
                    expect,
                } => {
                    let present = inspect(&self.root, path.as_str())?;
                    let previous = match (present, expect) {
                        (None, _) => None,
                        (Some(_), Expect::Absent) => {
                            return Err(refused(format!(
                                "{} is already in the instance, so it was not added. Nothing was \
                                 changed.",
                                path.as_str()
                            )))
                        }
                        (Some(()), expect) => Some(self.previous_for(
                            path,
                            expect,
                            &mut aside_taken,
                            &mut kept_aside_records,
                            &mut report,
                        )?),
                    };
                    let made = stamp(&self.dir.join(staged))?;
                    ops.push(Op::Write {
                        path: path.as_str().to_string(),
                        staged: staged.clone(),
                        previous,
                        made: Some(made),
                    });
                }
                Pending::Remove { path, expect } => {
                    if inspect(&self.root, path.as_str())?.is_none() {
                        continue;
                    }
                    let previous = self.previous_for(
                        path,
                        expect,
                        &mut aside_taken,
                        &mut kept_aside_records,
                        &mut report,
                    )?;
                    ops.push(Op::Remove {
                        path: path.as_str().to_string(),
                        previous,
                    });
                }
                Pending::RemoveAside {
                    path,
                    expected_sha256,
                } => {
                    if inspect(&self.root, path.as_str())?.is_none() {
                        continue;
                    }
                    let live = self.root.join(path.as_str());
                    let before = stamp(&live)?;
                    let actual = hash_file(&live)?;
                    let after = stamp(&live)?;
                    if before == after && actual.eq_ignore_ascii_case(expected_sha256.trim()) {
                        ops.push(Op::Remove {
                            path: path.as_str().to_string(),
                            previous: Previous::Backup {
                                name: self.new_name("old"),
                                stamp: Some(after),
                            },
                        });
                    } else {
                        let warning = format!(
                            "Kept-aside file {} changed after migration and was left in place.",
                            path.as_str()
                        );
                        eprintln!("[pack-migration] {warning}");
                        report.warnings.push(warning);
                    }
                }
                Pending::Rename { from, to } => {
                    if inspect(&self.root, from.as_str())?.is_none() {
                        return Err(refused(format!(
                            "{} is not in the instance, so it was not renamed. Nothing was changed.",
                            from.as_str()
                        )));
                    }
                    if inspect(&self.root, to.as_str())?.is_some() {
                        return Err(refused(format!(
                            "{} is already in the instance, so {} was not renamed to it. Nothing \
                             was changed.",
                            to.as_str(),
                            from.as_str()
                        )));
                    }
                    let made = stamp(&self.root.join(from.as_str()))?;
                    ops.push(Op::Rename {
                        from: from.as_str().to_string(),
                        to: to.as_str().to_string(),
                        made: Some(made),
                    });
                }
            }
        }
        self.pending = pending;
        if let Some(mut parent) = self.parent.take() {
            let record = parent::record_path();
            if inspect(&self.root, record.as_str())?.is_some() {
                return Err(refused(format!(
                    "{} is already in the instance, so it was not added. Nothing was changed.",
                    record.as_str()
                )));
            }
            parent.set_kept_aside(kept_aside_records);
            let bytes = serde_json::to_vec(&parent).map_err(|error| refused(error.to_string()))?;
            let staged = self.new_name("new");
            write_synced(&self.dir.join(&staged), &bytes)?;
            let made = stamp(&self.dir.join(&staged))?;
            ops.push(Op::Write {
                path: record.as_str().to_string(),
                staged,
                previous: None,
                made: Some(made),
            });
            report.snapshot_parent = Some(parent);
        }
        Ok((ops, report))
    }

    /// Where the file at `path` goes when it is replaced or removed: the stage if it is Agora's,
    /// aside if it is the user's.
    fn previous_for(
        &mut self,
        path: &StrictRelPath,
        expect: &Expect,
        aside_taken: &mut Vec<String>,
        kept_aside_records: &mut Vec<parent::KeptAsideRecord>,
        report: &mut ApplyReport,
    ) -> LauncherResult<Previous> {
        let live = self.root.join(path.as_str());
        // The stamp before and after the hash: only a file that held still while it was read is
        // the file the hash describes. One that changed in between is the user's, and kept aside.
        let mut aside_sha256: Option<String> = None;
        let judged = match expect {
            Expect::Agora(recorded) => {
                let before = stamp(&live)?;
                let actual = hash_file(&live)?;
                let after = stamp(&live)?;
                if before == after && actual.eq_ignore_ascii_case(recorded.trim()) {
                    Some(after)
                } else {
                    if self.parent.is_some() && before == after {
                        aside_sha256 = Some(actual);
                    }
                    None
                }
            }
            Expect::Absent | Expect::Unknown => {
                if self.parent.is_some() {
                    let before = stamp(&live)?;
                    let actual = hash_file(&live)?;
                    let after = stamp(&live)?;
                    if before == after {
                        aside_sha256 = Some(actual);
                    }
                }
                None
            }
        };
        if let Some(stamp) = judged {
            // A file changed after this is not the file judged Agora's: it is never moved into
            // the stage to be deleted (checked again before the move, and before the deletion).
            return Ok(Previous::Backup {
                name: self.new_name("old"),
                stamp: Some(stamp),
            });
        }
        let aside = free_aside(&self.root, path.as_str(), aside_taken)?;
        report.kept_aside.push(KeptAside {
            path: path.clone(),
            kept_at: self.root.join(&aside),
        });
        if self.parent.is_some() {
            let sha256 = match aside_sha256 {
                Some(sha256) => sha256,
                None => hash_file(&live)?,
            };
            kept_aside_records.push(parent::KeptAsideRecord {
                path: aside.clone(),
                sha256,
            });
        }
        aside_taken.push(aside.clone());
        Ok(Previous::Aside { path: aside })
    }

    fn claim(&self, path: &StrictRelPath) -> LauncherResult<()> {
        let spelling = path.as_str();
        let reserved = |prefix: &str| {
            spelling.eq_ignore_ascii_case(prefix)
                || spelling
                    .to_ascii_lowercase()
                    .starts_with(&format!("{}/", prefix.to_ascii_lowercase()))
        };
        if reserved(STAGE_DIR) || reserved(ASIDE_DIR) {
            return Err(refused(format!(
                "{spelling} is inside a folder Agora keeps for itself"
            )));
        }
        if self.parent.is_some()
            && agora_game_api::fold_path_case(spelling)
                == agora_game_api::fold_path_case(parent::record_path().as_str())
        {
            return Err(refused(format!(
                "{spelling} is already part of this change"
            )));
        }
        let taken = self.pending.iter().any(|change| {
            let paths: Vec<&StrictRelPath> = match change {
                Pending::Write { path, .. }
                | Pending::Remove { path, .. }
                | Pending::RemoveAside { path, .. } => vec![path],
                Pending::Rename { from, to } => vec![from, to],
            };
            paths
                .into_iter()
                .any(|other| other.as_str().eq_ignore_ascii_case(spelling))
        });
        if taken {
            return Err(refused(format!(
                "{spelling} is already part of this change"
            )));
        }
        // A link along the way would write outside the instance: refuse it now, not at commit.
        inspect(&self.root, spelling).map(|_| ())
    }

    fn new_name(&mut self, kind: &str) -> String {
        self.next_name += 1;
        format!("{kind}-{}", self.next_name)
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        // Not committed: the instance never changed. Settling removes the stage and its journal.
        let _ = settle(
            self.guard.lock(),
            self.guard.locks_root(),
            self.guard.instance_id(),
            &self.root,
            None,
            None,
        );
    }
}

/// What a rollback the commit ran itself left: undone, or not yet.
fn rolled_back_or_pending(outcomes: &[StagedRecovery]) -> NotApplied {
    if outcomes
        .iter()
        .any(|outcome| matches!(outcome, StagedRecovery::RolledBack { .. }))
    {
        NotApplied::RolledBack
    } else {
        NotApplied::RecoveryPending
    }
}

/// Refuse `op` when the file it would move into the stage (to be deleted at cleanup) is no longer
/// the one the plan judged Agora's: changed, or replaced, since. Checked right before the move, so
/// a file another program rewrote in between is kept, and the whole apply is put back.
fn changed_since_planned(root: &Path, op: &Op) -> LauncherResult<()> {
    let (path, stamp) = match op {
        Op::Write {
            path,
            previous: Some(Previous::Backup { stamp, .. }),
            ..
        }
        | Op::Remove {
            path,
            previous: Previous::Backup { stamp, .. },
        } => (path, stamp),
        _ => return Ok(()),
    };
    let live = root.join(path);
    if still_made(&live, stamp)? {
        return Ok(());
    }
    Err(refused(format!(
        "{path} changed while the change was being made, so it was kept and nothing was replaced"
    )))
}

/// The moves that make `op`, in order.
fn forward_moves(root: &Path, dir: &Path, op: &Op) -> Vec<(PathBuf, PathBuf)> {
    match op {
        Op::Write {
            path,
            staged,
            previous,
            ..
        } => {
            let live = root.join(path);
            let mut moves = Vec::new();
            if let Some(previous) = previous {
                moves.push((live.clone(), previous_location(root, dir, previous)));
            }
            moves.push((dir.join(staged), live));
            moves
        }
        Op::Remove { path, previous } => {
            vec![(root.join(path), previous_location(root, dir, previous))]
        }
        Op::Rename { from, to, .. } => vec![(root.join(from), root.join(to))],
    }
}

fn previous_location(root: &Path, dir: &Path, previous: &Previous) -> PathBuf {
    match previous {
        Previous::Backup { name, .. } => dir.join(name),
        Previous::Aside { path } => root.join(path),
    }
}

// ---------------------------------------------------------------------------
// Recovery
// ---------------------------------------------------------------------------

/// Settle every apply a crash left unresolved in the instance at `root`, without waiting: an
/// instance another Agora is changing right now is reported busy and left alone.
///
/// Test seam only: it takes the lock but does not ask whether the instance's game is running.
/// Production settles through the one admission instead: the startup pass
/// ([`recover_instances`]) and every writer's guard ([`settle_under_new_guard`]).
#[cfg(any(test, feature = "test-support"))]
pub fn recover(locks: &LockManager, instance_id: &str, root: &Path) -> Vec<StagedRecovery> {
    recover_inner(locks, instance_id, root, None, None)
}

/// [`recover`], judging an apply whose commit point is a receipt by the receipts in `conn` (the
/// local state database). Without the database such an apply needs a hand: rolling it back could
/// pair old files with a database change that committed. A test seam, as [`recover`] is.
#[cfg(any(test, feature = "test-support"))]
pub fn recover_with_receipts(
    locks: &LockManager,
    instance_id: &str,
    root: &Path,
    conn: &rusqlite::Connection,
) -> Vec<StagedRecovery> {
    recover_inner(locks, instance_id, root, None, Some(conn))
}

/// Settle the interrupted applies of every instance in the context's instances folder, for the
/// startup pass: what was done comes back as `actions`, what could not be as `warnings`.
pub fn recover_instances(ctx: &crate::ctx::Ctx) -> (Vec<String>, Vec<String>) {
    let mut actions = Vec::new();
    let mut warnings = Vec::new();
    let root = ctx.paths.instances_root();
    // Opened only when an instance has a stage: an apply whose commit point is a receipt is judged
    // by it, and without it such an apply is left for a hand rather than guessed.
    let mut conn: Option<rusqlite::Connection> = None;
    let mut conn_tried = false;
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (actions, warnings),
        Err(error) => {
            warnings.push(format!(
                "Agora could not look for interrupted changes in {}: {error}",
                root.display()
            ));
            return (actions, warnings);
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(format!(
                    "Agora could not look for interrupted changes in {}: {error}",
                    root.display()
                ));
                continue;
            }
        };
        let instance = entry.path();
        match std::fs::symlink_metadata(&instance) {
            Ok(kind) if kind.is_dir() && !agora_game_api::is_a_reparse_point(&kind) => {}
            _ => continue,
        }
        let staged = has_stage(&instance);
        let publication = new_instance::has_journal(&instance);
        let converting = crate::content_store::convert::has_journal(&instance);
        let restoring = crate::snapshot::has_interrupted_restore(&instance);
        let parent = SnapshotParent::pending(&instance);
        if !staged && !publication && !converting && !restoring && !parent {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        if publication {
            if !conn_tried {
                conn_tried = true;
                match ctx.db() {
                    Ok(opened) => conn = Some(opened),
                    Err(error) => warnings.push(format!(
                        "Agora could not open the local database to finish interrupted changes: \
                         {error}"
                    )),
                }
            }
            // A new instance whose creation was cut off: registered, or removed.
            match new_instance::settle(&ctx.lock_manager, &instance, conn.as_ref()) {
                StagedRecovery::RolledBack { .. } => actions.push(format!(
                    "Removed '{id}', an instance whose creation was interrupted before it was registered."
                )),
                StagedRecovery::Finished { .. } => actions.push(format!(
                    "Finished creating instance '{id}', which was interrupted after it was registered."
                )),
                StagedRecovery::Busy(reason) => warnings.push(format!(
                    "An instance being created at '{id}' was left alone: {reason}"
                )),
                StagedRecovery::NeedsHand(reason) => warnings.push(format!(
                    "An instance being created at '{id}' needs a hand: {reason}"
                )),
            }
            // Removed, or its record still waits for a hand (said above): the instance's other
            // records wait with it, and its guard would refuse them anyway.
            if !instance.exists() || new_instance::has_journal(&instance) {
                continue;
            }
        }
        if staged || converting || restoring || parent {
            settle_through_guard_at_startup(ctx, &id, &mut actions, &mut warnings);
        }
    }
    (actions, warnings)
}

/// A staged apply, content conversion or snapshot restore a crash cut off in instance `id`, settled
/// at startup by taking the instance guard without waiting: the same admission every writer passes
/// (the lock, and no game using the instance, checked with the lock held), and the same settle
/// (`settle_under_new_guard`), whose notes become what the user is told.
fn settle_through_guard_at_startup(
    ctx: &crate::ctx::Ctx,
    id: &str,
    actions: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    match crate::instance_runtime::may_mutate_now(ctx, id, "settling an interrupted change") {
        crate::instance_runtime::MayMutate::Yes(guard) => {
            let settled = guard.settled();
            if settled.publication_finished {
                actions.push(format!(
                    "Finished creating instance '{id}', which was interrupted after it was registered."
                ));
            }
            if settled.restore {
                actions.push(format!(
                    "Finished an interrupted snapshot restore in instance '{id}'."
                ));
            }
            if let Some(snapshot) = &settled.snapshot_parent {
                actions.push(format!(
                    "Restored instance '{id}' to snapshot '{snapshot}' after a pack migration was interrupted."
                ));
            }
            warnings.extend(settled.snapshot_parent_warnings.iter().cloned());
            for note in &settled.restore_notes {
                warnings.push(format!(
                    "Settling an interrupted snapshot restore in instance '{id}': {note}."
                ));
            }
            if let Some(skipped) = &settled.conversion {
                actions.push(format!(
                    "Finished an interrupted content conversion in instance '{id}'."
                ));
                let aside: Vec<String> = skipped
                    .iter()
                    .filter_map(|skip| skip.moved_to.clone())
                    .collect();
                if !aside.is_empty() {
                    warnings.push(format!(
                        "Some files of instance '{id}' did not match their records and were kept \
                         aside, not deleted: {}",
                        aside.join(", ")
                    ));
                }
            }
            for outcome in &settled.staged {
                match outcome {
                    StagedRecovery::RolledBack { left_at, .. } if left_at.is_empty() => actions
                        .push(format!(
                            "Put instance '{id}' back as it was before a change that was interrupted."
                        )),
                    StagedRecovery::RolledBack { left_at, .. } => warnings.push(format!(
                        "Put instance '{id}' back as it was before a change that was interrupted, \
                         except where something else had put a file since. Those files were kept, \
                         and Agora's own were left at: {}",
                        left_at
                            .iter()
                            .map(|path| path.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
                    StagedRecovery::Finished { .. } => actions.push(format!(
                        "Finished a change to instance '{id}' that was interrupted after it was made."
                    )),
                    // The guard is refused for these; they never reach a granted one.
                    StagedRecovery::Busy(_) | StagedRecovery::NeedsHand(_) => {}
                }
            }
        }
        crate::instance_runtime::MayMutate::Busy { error, .. } => warnings.push(format!(
            "An interrupted change in instance '{id}' was left alone while the instance is in use \
             ({error}); it is settled the next time the instance is changed or Agora starts."
        )),
        crate::instance_runtime::MayMutate::CantTell { error } => warnings.push(format!(
            "An interrupted change in instance '{id}' needs a hand: {error}"
        )),
    }
}

/// What settling an instance's interrupted-change records did when a guard was taken, for the
/// caller that reports it (startup) or passes it on (a conversion reports what was kept aside).
#[derive(Debug, Default)]
pub(crate) struct SettledRecords {
    /// A registered instance's publication record was cleared.
    pub(crate) publication_finished: bool,
    /// An interrupted snapshot restore was rolled back or finished.
    pub(crate) restore: bool,
    /// The snapshot that reversed a committed migration whose merge did not commit.
    pub(crate) snapshot_parent: Option<String>,
    /// Warnings emitted while rolling back a pack migration (e.g. a modified kept-aside file).
    pub(crate) snapshot_parent_warnings: Vec<String>,
    /// What settling the restore left the user to know: roots it left in place as not the
    /// restore's, and where it kept what its journal does not prove is the restore's.
    pub(crate) restore_notes: Vec<String>,
    /// An interrupted content conversion was finished, with what it kept aside.
    pub(crate) conversion: Option<Vec<crate::content_store::convert::ConvertSkip>>,
    /// The staged applies that were settled: [`StagedRecovery::RolledBack`] or
    /// [`StagedRecovery::Finished`], each with its own detail.
    pub(crate) staged: Vec<StagedRecovery>,
}

/// Settle what a crash left in an instance as soon as a writer takes its guard, before the writer
/// reads anything: a writer that read first would build its change on a half-made one this settle
/// is about to undo. Applies with a receipt are judged by the local database, so they settle
/// mid-session too, not only at the next start.
///
/// An apply that cannot be settled refuses the guard: every writer, staged or not, would otherwise
/// change an instance that may hold half of an earlier change. The refusal names the way out
/// ([`crate::instance_recovery::resolve`]), which takes the lock itself, never this guard.
///
/// Settling moves files the instance's game may be using, so it runs only under the one admission
/// every path that settles an instance's records passes: the lock is held (the guard's) and the
/// game is provably not running ([`crate::instance_runtime::liveness_holding`]). A guard the user
/// allowed while the game runs skips the game check for its own change, never for this settle: when
/// a record is there and the game may be running, the guard is refused and the record stays.
pub(crate) fn settle_under_new_guard(
    ctx: &crate::ctx::Ctx,
    guard: &InstanceGuard,
) -> LauncherResult<SettledRecords> {
    let mut done = SettledRecords::default();
    let Ok(root) = ctx.paths.instance_dir(guard.instance_id()) else {
        return Ok(done);
    };
    let publication = new_instance::has_journal(&root);
    if !publication
        && !crate::snapshot::has_interrupted_restore(&root)
        && !crate::content_store::convert::has_journal(&root)
        && !has_stage(&root)
        && !SnapshotParent::pending(&root)
    {
        return Ok(done);
    }
    match crate::instance_runtime::liveness_holding(ctx, guard.instance_id(), guard.lock()) {
        crate::instance_runtime::Liveness::Free => {}
        crate::instance_runtime::Liveness::Busy(error)
        | crate::instance_runtime::Liveness::CantTell(error) => {
            return Err(crate::instance_recovery::needs_attention(
                guard.instance_id(),
                &[format!(
                    "it is not settled while the game may be using the instance: {error}"
                )],
            ))
        }
    }
    // Without the database an apply or a publication with a receipt is left alone, never guessed
    // (and refuses below).
    let conn = match ctx.db() {
        Ok(conn) => Some(conn),
        Err(error) => {
            eprintln!("[staged-apply] the local database could not be opened to settle: {error}");
            None
        }
    };
    let mut left = Vec::new();
    // A new instance's creation cut off: a registered instance loses only the record, under the
    // lock this guard holds; one never registered is removed, so there is nothing to change.
    if publication {
        match new_instance::settle_holding(
            guard.lock(),
            &ctx.paths.locks_root(),
            guard.instance_id(),
            &root,
            conn.as_ref(),
        ) {
            StagedRecovery::Finished { .. } => done.publication_finished = true,
            StagedRecovery::RolledBack { .. } => {
                return Err(LauncherError::generic(
                    crate::error_code::ErrorCode::InstanceNotFound,
                    format!(
                        "Instance '{}' was never registered: its creation was interrupted, so its \
                         half-made folder was removed.",
                        guard.instance_id()
                    ),
                ))
            }
            StagedRecovery::Busy(reason) | StagedRecovery::NeedsHand(reason) => {
                return Err(crate::instance_recovery::needs_attention(
                    guard.instance_id(),
                    &[reason],
                ))
            }
        }
    }
    // A restore cut off before it committed left the instance part snapshot, part its own files
    // (waiting in `.agora_pre_restore`): it is rolled back, or finished, before any writer reads.
    if crate::snapshot::has_interrupted_restore(&root) {
        match crate::snapshot::recover_interrupted_restore(&root) {
            Ok(recovery) => {
                done.restore = true;
                done.restore_notes = crate::snapshot::recovery_notes(&recovery);
                for note in &done.restore_notes {
                    eprintln!("[snapshot] settling an interrupted restore: {note}");
                }
            }
            Err(error) => left.push(format!(
                "an interrupted snapshot restore could not be settled: {error}"
            )),
        }
    }
    // A conversion cut off between moving a file out and putting its replacement in left a mod
    // missing: it is put back before any writer reads the instance.
    if crate::content_store::convert::has_journal(&root) {
        let settled = ctx
            .paths
            .instance_manifest(guard.instance_id())
            .map_err(|error| error.to_string())
            .and_then(|manifest| {
                crate::content_store::convert::settle_journal(&root, &manifest)
                    .map_err(|error| error.to_string())
            });
        match settled {
            Ok(skipped) => done.conversion = Some(skipped),
            Err(error) => left.push(format!(
                "an interrupted content conversion could not be finished: {error}"
            )),
        }
    }
    if has_stage(&root) {
        for outcome in settle(
            guard.lock(),
            &ctx.paths.locks_root(),
            guard.instance_id(),
            &root,
            None,
            conn.as_ref(),
        ) {
            match outcome {
                StagedRecovery::NeedsHand(reason) | StagedRecovery::Busy(reason) => {
                    eprintln!(
                        "[staged-apply] an interrupted change to instance '{}' was left: {reason}",
                        guard.instance_id()
                    );
                    left.push(reason);
                }
                settled => done.staged.push(settled),
            }
        }
        if left.is_empty() && has_stage(&root) {
            left.push(format!(
                "{} could not be cleared",
                stage_root(&root).display()
            ));
        }
    }
    // Settle the child receipt first. A committed last child removed the parent record.
    if left.is_empty() && SnapshotParent::pending(&root) {
        match SnapshotParent::recover(guard, &root, conn) {
            Ok(recovered) => {
                done.snapshot_parent = Some(recovered.snapshot_id);
                done.snapshot_parent_warnings = recovered.warnings;
            }
            Err(error) => left.push(error.to_string()),
        }
    }
    if left.is_empty() {
        Ok(done)
    } else {
        Err(crate::instance_recovery::needs_attention(
            guard.instance_id(),
            &left,
        ))
    }
}

/// Settle the instance at `root` under the instance lock the caller holds (the way out's entry).
pub(crate) fn settle_holding(
    lock: &LockGuard,
    locks_root: &Path,
    instance_id: &str,
    root: &Path,
    receipts: Option<&rusqlite::Connection>,
) -> Vec<StagedRecovery> {
    settle(lock, locks_root, instance_id, root, None, receipts)
}

/// [`recover`] cut off after `moves` of its rollback moves, as a second crash would (test seam).
#[cfg(any(test, feature = "test-support"))]
pub fn recover_crashing_after(
    locks: &LockManager,
    instance_id: &str,
    root: &Path,
    moves: usize,
) -> Vec<StagedRecovery> {
    recover_inner(locks, instance_id, root, Some(moves), None)
}

#[cfg(any(test, feature = "test-support"))]
fn recover_inner(
    locks: &LockManager,
    instance_id: &str,
    root: &Path,
    crash_after: Option<usize>,
    receipts: Option<&rusqlite::Connection>,
) -> Vec<StagedRecovery> {
    if !has_stage(root) {
        return Vec::new();
    }
    let resource = LockResource::Instance(instance_id.to_string());
    let lock = match locks.acquire_with_timeout_typed(
        resource,
        "settling an interrupted change",
        Duration::ZERO,
        None,
    ) {
        Ok(lock) => lock,
        Err(LockRefusal::Held(error)) => {
            return vec![StagedRecovery::Busy(format!(
                "another Agora is changing this instance ({error}); it will be checked again the \
                 next time Agora starts"
            ))]
        }
        Err(LockRefusal::Unavailable(error)) => {
            return vec![StagedRecovery::NeedsHand(format!(
                "the instance lock could not be checked: {error}"
            ))]
        }
    };
    settle_inner(
        &lock,
        locks.locks_root(),
        instance_id,
        root,
        crash_after,
        None,
        receipts,
    )
}

/// Settle under a lock the caller holds. `cleanup_crash` stops a committed cleanup after that many
/// backup removals (test seam for [`Boundary::AfterCleanup`]).
fn settle(
    lock: &LockGuard,
    locks_root: &Path,
    instance_id: &str,
    root: &Path,
    cleanup_crash: Option<usize>,
    receipts: Option<&rusqlite::Connection>,
) -> Vec<StagedRecovery> {
    settle_inner(
        lock,
        locks_root,
        instance_id,
        root,
        None,
        cleanup_crash,
        receipts,
    )
}

pub(crate) fn has_stage(root: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(stage_root(root)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

fn settle_inner(
    lock: &LockGuard,
    locks_root: &Path,
    instance_id: &str,
    root: &Path,
    undo_crash: Option<usize>,
    cleanup_crash: Option<usize>,
    receipts: Option<&rusqlite::Connection>,
) -> Vec<StagedRecovery> {
    // The instance folder itself first, whoever asked for this settle (startup, a stage, a guard
    // being taken): a folder that is a link leads somewhere else, and nothing is settled through it.
    if let Err(error) = plain_directory(root) {
        return vec![StagedRecovery::NeedsHand(format!(
            "the instance folder is not a plain folder, so nothing in it was settled: {error}"
        ))];
    }
    let base = stage_root(root);
    match std::fs::symlink_metadata(&base) {
        Ok(kind) if kind.is_dir() && !agora_game_api::is_a_reparse_point(&kind) => {}
        Ok(_) => {
            return vec![StagedRecovery::NeedsHand(format!(
                "{} is not a plain folder (a link, or a file), so Agora did not look inside it. \
                 Nothing was changed.",
                base.display()
            ))]
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            return vec![StagedRecovery::NeedsHand(format!(
                "{} could not be examined: {error}",
                base.display()
            ))]
        }
    }
    let entries = match std::fs::read_dir(&base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            return vec![StagedRecovery::NeedsHand(format!(
                "{} could not be read: {error}",
                base.display()
            ))]
        }
    };
    let mut journals = Vec::new();
    let mut folders = Vec::new();
    let mut temporaries = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                return vec![StagedRecovery::NeedsHand(format!(
                    "{} could not be read: {error}",
                    base.display()
                ))]
            }
        };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        match std::fs::symlink_metadata(&path) {
            Ok(kind) if agora_game_api::is_a_reparse_point(&kind) => {
                return vec![StagedRecovery::NeedsHand(format!(
                    "{} is a link inside Agora's stage folder",
                    path.display()
                ))]
            }
            Ok(kind) if kind.is_dir() => folders.push(name),
            Ok(_) if name.ends_with(".json") && !name.contains(".tmp") => journals.push(path),
            // A journal a crash cut off while it was being written: the journal it would have
            // replaced (or none) is what counts.
            Ok(_) if name.starts_with(".journal-") && name.ends_with(".tmp") => {
                temporaries.push(path)
            }
            Ok(_) => {}
            Err(error) => {
                return vec![StagedRecovery::NeedsHand(format!(
                    "{} could not be examined: {error}",
                    path.display()
                ))]
            }
        }
    }
    journals.sort();
    let mut outcomes = Vec::new();
    for journal in &journals {
        outcomes.push(settle_one(
            lock,
            locks_root,
            instance_id,
            root,
            journal,
            undo_crash,
            cleanup_crash,
            receipts,
        ));
    }
    // A stage whose journal was never written (a crash inside `begin`) holds at most its marker:
    // nothing in the instance was changed for it.
    for folder in folders {
        if journals.iter().any(|journal| {
            journal
                .file_stem()
                .is_some_and(|stem| stem == folder.as_str())
        }) {
            continue;
        }
        let dir = base.join(&folder);
        let listing = std::fs::read_dir(&dir).and_then(|entries| {
            let (mut only, mut empty) = (true, true);
            for entry in entries {
                empty = false;
                only &= entry?.file_name() == MARKER;
            }
            Ok((only, empty))
        });
        let only_marker = match listing {
            // Nothing in it: a crash before `begin` wrote the marker, or after the cleanup removed
            // it. Nothing there is anyone's, so it goes.
            Ok((_, true)) => {
                let _ = std::fs::remove_dir(&dir);
                continue;
            }
            Ok((only, false)) => only,
            Err(error) => {
                outcomes.push(StagedRecovery::NeedsHand(format!(
                    "{} could not be read: {error}. Nothing was changed.",
                    dir.display()
                )));
                continue;
            }
        };
        let marker = dir.join(MARKER);
        if only_marker && !recovery::marker_names(&marker, &folder) {
            outcomes.push(StagedRecovery::NeedsHand(format!(
                "{} holds a marker that is not this folder's, so Agora cannot tell it is its own. \
                 Nothing was changed.",
                dir.display()
            )));
            continue;
        }
        if only_marker {
            let _ = std::fs::remove_file(dir.join(MARKER));
            let _ = std::fs::remove_dir(&dir);
        } else {
            outcomes.push(StagedRecovery::NeedsHand(format!(
                "{} holds files but no journal, so Agora cannot tell what they were for. Nothing \
                 was changed.",
                dir.display()
            )));
        }
    }
    let all_settled = outcomes.iter().all(|outcome| {
        matches!(
            outcome,
            StagedRecovery::RolledBack { .. } | StagedRecovery::Finished { .. }
        )
    });
    if all_settled {
        for temporary in temporaries {
            let _ = std::fs::remove_file(temporary);
        }
    }
    let _ = std::fs::remove_dir(&base);
    outcomes
}

#[allow(clippy::too_many_arguments)]
fn settle_one(
    lock: &LockGuard,
    locks_root: &Path,
    instance_id: &str,
    root: &Path,
    journal_path: &Path,
    undo_crash: Option<usize>,
    cleanup_crash: Option<usize>,
    receipts: Option<&rusqlite::Connection>,
) -> StagedRecovery {
    let resource = LockResource::Instance(instance_id.to_string());
    let read = recovery::read::<State>(journal_path);
    // A journal this very process wrote under the lock it now holds again: that invocation has
    // stopped (the lock was released), so its writer being alive proves nothing.
    let self_writer = match &read {
        JournalRead::Valid(journal) => journal.envelope().writer.as_ref().and_then(|writer| {
            (writer.pid == std::process::id()
                && process_identity::capture_self().as_ref() == Some(writer))
            .then(|| journal.envelope().operation_id.clone())
        }),
        _ => None,
    };
    let decision = recovery::decide_holding_reading(
        lock,
        &resource,
        Some(locks_root),
        Some(journal_path),
        || read,
        &NoContentProof,
        &process_identity::OsProcesses,
        self_writer.as_deref(),
    );
    let mut capability = match decision {
        Decision::Nothing => {
            return StagedRecovery::NeedsHand(format!(
                "{} disappeared while it was being read",
                journal_path.display()
            ))
        }
        Decision::Busy(reason) => return StagedRecovery::Busy(reason),
        Decision::NeedsHand(reason) => return StagedRecovery::NeedsHand(reason),
        Decision::Act(capability) => capability,
    };
    if !capability.left_alone().is_empty() {
        return StagedRecovery::NeedsHand(format!(
            "the folders this change recorded are not the ones on disk now ({:?}). Nothing was \
             changed; the journal was kept.",
            capability.left_alone()
        ));
    }
    let journal: StagedJournal = match capability.payload() {
        Ok(journal) => journal,
        Err(error) => return StagedRecovery::NeedsHand(error.to_string()),
    };
    if journal.instance_id != instance_id {
        return StagedRecovery::NeedsHand(format!(
            "the journal belongs to instance {}, not {instance_id}",
            journal.instance_id
        ));
    }
    let operation = journal.envelope.operation_id.clone();
    let dir = stage_dir(root, &operation);
    // An apply whose commit point is a receipt committed if, and only if, its receipt is there; the
    // `committed` record only follows it. Without the receipts, or with ones that cannot be read,
    // it cannot be judged, and is left alone.
    let committed = match (journal.envelope.state, journal.receipt) {
        (State::Committed, _) => true,
        (State::Applying, false) => false,
        (State::Applying, true) => match receipts.map(|conn| receipt_present(conn, &operation)) {
            Some(Ok(present)) => present,
            Some(Err(error)) => {
                return StagedRecovery::NeedsHand(format!(
                    "whether change {operation} reached its commit point is recorded in the local \
                     database, which could not be read: {error}. Nothing was changed; the journal \
                     was kept."
                ))
            }
            None => {
                return StagedRecovery::NeedsHand(format!(
                    "whether change {operation} reached its commit point is recorded in the local \
                     database, which this recovery was not given. Nothing was changed; the journal \
                     was kept."
                ))
            }
        },
    };
    let mut left_at = Vec::new();
    let result = if committed {
        finish_cleanup(&mut capability, root, &dir, &journal, cleanup_crash)
    } else {
        roll_back(&mut capability, root, &dir, &journal, undo_crash).and_then(|left| {
            left_at = left;
            clear_stage(&capability, &dir)
        })
    };
    match result {
        Ok(()) => {}
        Err(error) => return StagedRecovery::NeedsHand(error.to_string()),
    }
    if let Err(error) = capability.finish() {
        return StagedRecovery::NeedsHand(error.to_string());
    }
    let _ = std::fs::remove_dir(&dir);
    // Settling changed the instance (finished the change, or undid part of it): a recovery snapshot
    // taken before it no longer describes it, so the next launch must not reuse one.
    let _ = crate::snapshot::mark_instance_mutated(root);
    if committed && journal.receipt {
        // The apply is finished: its receipt has done its job. A row left behind is harmless.
        if let Some(conn) = receipts {
            let _ = forget_receipt(conn, &operation);
        }
    }
    if committed {
        StagedRecovery::Finished { operation }
    } else {
        StagedRecovery::RolledBack { operation, left_at }
    }
}

/// Undo the journal's moves, newest first, judging each one by what is on disk.
///
/// Something other than Agora may have changed the instance between the crash and this recovery:
/// a file put where this apply had emptied a place, or a file Agora made live replaced. Neither is
/// ever taken or deleted. A file Agora made live is taken back only while its stamp says it is
/// still that file; an old file that cannot go back to its place because another file is there is
/// left aside below the instance, and its new place is returned.
fn roll_back(
    capability: &mut RecoveryCapability<'_, State>,
    root: &Path,
    dir: &Path,
    journal: &StagedJournal,
    crash_after: Option<usize>,
) -> LauncherResult<Vec<PathBuf>> {
    let mut moves = 0usize;
    let mut left_at = Vec::new();
    let mut aside_taken = Vec::<String>::new();
    let mut undo = |capability: &mut RecoveryCapability<'_, State>,
                    from: &Path,
                    to: &Path|
     -> LauncherResult<()> {
        capability.rename_file_below(root, from, to)?;
        moves += 1;
        if crash_after == Some(moves) {
            return Err(crash_error());
        }
        Ok(())
    };
    for op in journal.ops.iter().rev() {
        match op {
            Op::Rename { from, to, made } => {
                let (from, to) = (root.join(from), root.join(to));
                if still_made(&to, made)? {
                    if present(&from)? {
                        // Another file took the old name: both stay, and the renamed file is left
                        // under its new one.
                        left_at.push(to);
                    } else {
                        undo(capability, &to, &from)?;
                    }
                }
            }
            Op::Remove { path, previous } => {
                let live = root.join(path);
                let kept = previous_location(root, dir, previous);
                if present(&kept)? {
                    if present(&live)? {
                        let at =
                            leave_aside(capability, root, &kept, path, previous, &mut aside_taken)?;
                        left_at.push(at);
                    } else {
                        undo(capability, &kept, &live)?;
                    }
                }
            }
            Op::Write {
                path,
                staged,
                previous,
                made,
            } => {
                let live = root.join(path);
                let staged = dir.join(staged);
                if !present(&staged)? && still_made(&live, made)? {
                    // The new file was made live and is still that file: take it back into the stage.
                    undo(capability, &live, &staged)?;
                }
                if let Some(previous) = previous {
                    let kept = previous_location(root, dir, previous);
                    if present(&kept)? {
                        if present(&live)? {
                            let at = leave_aside(
                                capability,
                                root,
                                &kept,
                                path,
                                previous,
                                &mut aside_taken,
                            )?;
                            left_at.push(at);
                        } else {
                            undo(capability, &kept, &live)?;
                        }
                    }
                }
            }
        }
    }
    Ok(left_at)
}

/// Whether the plain file at `path` is still the one `made` describes. A journal without a stamp
/// cannot say, and a file it cannot vouch for is never taken.
fn still_made(path: &Path, made: &Option<FileStamp>) -> LauncherResult<bool> {
    match recovery::file_stamp(path) {
        Ok(None) => Ok(false),
        Ok(Some(now)) => Ok(made.as_ref() == Some(&now)),
        // A link or a folder where Agora put a file is not Agora's.
        Err(_) if !present(path)? => Ok(false),
        Err(error) => Err(io(path, error)),
    }
}

/// Keep `kept` (an old file whose place another file now holds) where nothing deletes it: a file
/// already aside stays there; a backup in the stage, which the stage's cleanup would delete, moves
/// aside below the instance.
fn leave_aside(
    capability: &mut RecoveryCapability<'_, State>,
    root: &Path,
    kept: &Path,
    path: &str,
    previous: &Previous,
    taken: &mut Vec<String>,
) -> LauncherResult<PathBuf> {
    match previous {
        Previous::Aside { .. } => Ok(kept.to_path_buf()),
        Previous::Backup { .. } => {
            let aside = free_aside(root, path, taken)?;
            let target = root.join(&aside);
            capability.rename_file_below(root, kept, &target)?;
            taken.push(aside);
            Ok(target)
        }
    }
}

/// After the commit point: delete the stage's backups of Agora's old files. Files kept aside are
/// below the instance root, not in the stage, and are never touched.
fn finish_cleanup(
    capability: &mut RecoveryCapability<'_, State>,
    root: &Path,
    dir: &Path,
    journal: &StagedJournal,
    crash_after: Option<usize>,
) -> LauncherResult<()> {
    let mut removed = 0usize;
    let mut aside_taken = Vec::<String>::new();
    for op in &journal.ops {
        let (path, backup, stamp) = match op {
            Op::Write {
                path,
                previous: Some(Previous::Backup { name, stamp }),
                ..
            }
            | Op::Remove {
                path,
                previous: Previous::Backup { name, stamp },
            } => (path, dir.join(name), stamp),
            _ => continue,
        };
        if present(&backup)? {
            // Deleted only while it is still the file the plan judged Agora's: one changed in the
            // moment between the last check and its move is kept aside, never deleted.
            if stamp.is_some() && !still_made(&backup, stamp)? {
                let aside_prefix = agora_game_api::fold_path_case(&format!("{ASIDE_DIR}/"));
                if agora_game_api::fold_path_case(path).starts_with(&aside_prefix)
                    && inspect(root, path)?.is_none()
                {
                    capability.rename_file_below(root, &backup, &root.join(path))?;
                    eprintln!("[staged-apply] {path} changed during cleanup and was left in place");
                    continue;
                }
                let aside = free_aside(root, path, &aside_taken)?;
                capability.rename_file_below(root, &backup, &root.join(&aside))?;
                eprintln!(
                    "[staged-apply] {path} changed as it was replaced; the changed file was kept at {aside}"
                );
                aside_taken.push(aside);
                continue;
            }
            capability.remove_file(dir, &backup)?;
            removed += 1;
            if crash_after == Some(removed) {
                return Err(crash_error());
            }
        }
    }
    clear_stage(capability, dir)
}

/// Remove what is left in the stage (staged files never made live, or taken back), except the
/// ownership marker, which [`RecoveryCapability::finish`] removes.
fn clear_stage(capability: &RecoveryCapability<'_, State>, dir: &Path) -> LauncherResult<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io(dir, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| io(dir, error))?;
        if entry.file_name() == MARKER {
            continue;
        }
        capability.remove_file(dir, &entry.path())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Receipts
// ---------------------------------------------------------------------------

/// The caller's own database change, run inside the receipt's transaction.
type DatabaseChange<'c> = Box<dyn FnOnce(&rusqlite::Transaction<'_>) -> LauncherResult<()> + 'c>;

/// A caller's database change, committed with this apply's receipt as its commit point.
struct ReceiptCommit<'c> {
    conn: &'c mut rusqlite::Connection,
    change: Option<DatabaseChange<'c>>,
}

impl ReceiptCommit<'_> {
    fn commit(&mut self, operation: &str) -> LauncherResult<()> {
        let change = self
            .change
            .take()
            .ok_or_else(|| refused("the database change of this apply already ran".into()))?;
        let tx = self.conn.transaction().map_err(database)?;
        change(&tx)?;
        tx.execute(
            "INSERT INTO staged_apply_receipts (operation_id, created_at) VALUES (?1, ?2)",
            rusqlite::params![operation, chrono::Utc::now().to_rfc3339()],
        )
        .map_err(database)?;
        tx.commit().map_err(database)
    }
}

/// Whether the receipt of `operation` is in the database. A database that cannot answer is an
/// error, never "no receipt".
fn receipt_present(conn: &rusqlite::Connection, operation: &str) -> LauncherResult<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM staged_apply_receipts WHERE operation_id = ?1)",
        [operation],
        |row| row.get::<_, bool>(0),
    )
    .map_err(database)
}

fn forget_receipt(conn: &rusqlite::Connection, operation: &str) -> LauncherResult<()> {
    conn.execute(
        "DELETE FROM staged_apply_receipts WHERE operation_id = ?1",
        [operation],
    )
    .map(|_| ())
    .map_err(database)
}

fn database(error: rusqlite::Error) -> LauncherError {
    LauncherError::Generic {
        code: "ERR_STAGED_APPLY".into(),
        message: format!("the local database: {error}"),
    }
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

/// Whether a plain file is at `path`. A folder, a link or a path the OS will not answer about is
/// an error, never "absent".
fn present(path: &Path) -> LauncherResult<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(kind) if kind.is_file() && !agora_game_api::is_a_reparse_point(&kind) => Ok(true),
        Ok(_) => Err(refused(format!("{} is not a plain file", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io(path, error)),
    }
}

/// What is at `relative` below `root`: `Some(())` for a plain file, `None` for nothing. A link or a
/// non-folder along the way, a folder or link at the end, or an unanswered question is an error.
fn inspect(root: &Path, relative: &str) -> LauncherResult<Option<()>> {
    let mut current = root.to_path_buf();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        current.push(part);
        let kind = match std::fs::symlink_metadata(&current) {
            Ok(kind) => kind,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io(&current, error)),
        };
        if agora_game_api::is_a_reparse_point(&kind) {
            return Err(refused(format!(
                "{} is a link, and Agora does not write through links in an instance",
                current.display()
            )));
        }
        let last = parts.peek().is_none();
        if last {
            if kind.is_file() {
                return Ok(Some(()));
            }
            return Err(refused(format!("{} is not a file", current.display())));
        }
        if !kind.is_dir() {
            return Err(refused(format!("{} is not a folder", current.display())));
        }
    }
    Ok(None)
}

/// Move a plain file, both ends below `root`, without following a link (the forward path; recovery
/// uses the capability's own copy of this rule).
/// The stamp of a file this apply is about to move (it is there: the plan just looked).
fn stamp(path: &Path) -> LauncherResult<FileStamp> {
    recovery::file_stamp(path)
        .map_err(|error| io(path, error))?
        .ok_or_else(|| {
            refused(format!(
                "{} vanished before the change was made",
                path.display()
            ))
        })
}

fn move_file(root: &Path, from: &Path, to: &Path) -> LauncherResult<()> {
    recovery::move_file_below(root, from, to)
}

fn free_aside(root: &Path, relative: &str, taken: &[String]) -> LauncherResult<String> {
    let base = format!("{ASIDE_DIR}/{relative}");
    let mut candidate = base.clone();
    let mut counter = 1;
    loop {
        let used = taken
            .iter()
            .any(|other| other.eq_ignore_ascii_case(&candidate));
        if !used && inspect(root, &candidate)?.is_none() {
            return Ok(candidate);
        }
        candidate = format!("{base}.{counter}");
        counter += 1;
    }
}

/// A plain folder, or nothing yet: anything else (a link, a file) is refused.
pub(crate) fn plain_or_absent(path: &Path) -> LauncherResult<()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => plain_directory(path),
    }
}

pub(crate) fn plain_directory(path: &Path) -> LauncherResult<()> {
    match std::fs::symlink_metadata(path) {
        Ok(kind) if kind.is_dir() && !agora_game_api::is_a_reparse_point(&kind) => Ok(()),
        Ok(_) => Err(refused(format!("{} is not a plain folder", path.display()))),
        Err(error) => Err(io(path, error)),
    }
}

fn write_synced(path: &Path, bytes: &[u8]) -> LauncherResult<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path).map_err(|error| io(path, error))?;
    file.write_all(bytes).map_err(|error| io(path, error))?;
    file.sync_all().map_err(|error| io(path, error))
}

/// Copy `source` to a new file at `path` and make it durable. The copy is a new ordinary file: it
/// does not take the source's read-only bit (std::fs::copy does, and then cannot sync it).
fn copy_synced(source: &Path, path: &Path) -> LauncherResult<()> {
    let mut from = std::fs::File::open(source).map_err(|error| io(source, error))?;
    let mut to = std::fs::File::create(path).map_err(|error| io(path, error))?;
    std::io::copy(&mut from, &mut to).map_err(|error| io(path, error))?;
    to.sync_all().map_err(|error| io(path, error))
}

/// Clear a staged file's read-only bit.
fn writable(path: &Path) -> LauncherResult<()> {
    let mut permissions = std::fs::metadata(path)
        .map_err(|error| io(path, error))?
        .permissions();
    if permissions.readonly() {
        // Only the owner's write bit: `set_readonly(false)` on Unix would let everyone write it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(permissions.mode() | 0o200);
        }
        #[cfg(not(unix))]
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions).map_err(|error| io(path, error))?;
    }
    Ok(())
}

fn sync_file(path: &Path) -> LauncherResult<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| io(path, error))
}

fn hash_file(path: &Path) -> LauncherResult<String> {
    let mut file = std::fs::File::open(path).map_err(|error| io(path, error))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| io(path, error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn refused(message: String) -> LauncherError {
    LauncherError::Generic {
        code: "ERR_STAGED_APPLY".into(),
        message,
    }
}

fn io(path: &Path, error: std::io::Error) -> LauncherError {
    LauncherError::Generic {
        code: "ERR_STAGED_APPLY".into(),
        message: format!("{}: {error}", path.display()),
    }
}

fn crash_error() -> LauncherError {
    LauncherError::Generic {
        code: "ERR_STAGED_APPLY".into(),
        message: "stopped by the test seam, as a crash would".into(),
    }
}

#[path = "staged_apply_new_instance.rs"]
pub mod new_instance;

#[cfg(test)]
#[path = "staged_apply_tests.rs"]
mod tests;
