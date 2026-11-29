//! An instance's own interrupted changes, and the way out when recovery cannot settle one
//! (MASTER_SPEC §32.11: every "needs a hand" has a way out, shipped with the state).
//!
//! Two records can be left in an instance folder by a crash: a staged apply's stage
//! (`.agora_stage`) and a new instance's publication record. Startup recovery, and every writer
//! taking the instance's guard, settle them whenever the evidence decides. When it does not, the
//! instance refuses changes ([`ErrorCode::InstanceNeedsAttention`]) until a person decides, and
//! [`resolve`] is that decision:
//!
//! 1. It settles again first, with the local database — the earlier attempt may have lacked it,
//!    or the writer may have ended since.
//! 2. Only when asked to (`keep_aside`), it moves what is still unresolved into the instance's own
//!    `.agora/moved-aside/` folder: the stage as a whole, or the publication record's two files.
//!    A rename inside the same folder, so nothing is copied and **nothing is ever deleted**.
//!
//! The risk of keeping aside, which every adapter names before it asks: the change was cut off
//! partway, so the instance may hold some of the new files and some of the old. Agora's copies of
//! both stay in the kept folder, and a snapshot taken before the change can put it back.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::ctx::Ctx;
use crate::error::{LauncherError, LauncherResult};
use crate::error_code::ErrorCode;
use crate::lock_manager::{LockGuard, LockRefusal, LockResource};
use crate::staged_apply::{self, new_instance, StagedRecovery};

/// The folder kept-aside records go to, inside the instance (shared with staged apply's own
/// kept-aside files).
const ASIDE_DIR: [&str; 2] = [".agora", "moved-aside"];

/// Which record an instance folder still holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PendingKind {
    /// A staged apply cut off before it was settled.
    StagedApply,
    /// A new instance whose creation was cut off before it was settled.
    NewInstance,
    /// A content conversion (shared links or separate copies) cut off before it was settled.
    ContentConvert,
    /// A snapshot restore cut off before it was settled.
    SnapshotRestore,
}

/// One record left in an instance folder.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pending {
    pub kind: PendingKind,
    /// Where the record is.
    pub path: String,
}

/// One record still unresolved after [`resolve`], with recovery's reason.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unresolved {
    pub kind: PendingKind,
    pub reason: String,
}

/// What [`resolve`] did.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resolution {
    /// What recovery settled, one sentence each.
    pub settled: Vec<String>,
    /// What still needs a person (only when not kept aside).
    pub unresolved: Vec<Unresolved>,
    /// Where each record that was kept aside now is.
    pub kept_at: Vec<String>,
    /// Set when another Agora is changing the instance: nothing was done, try again later.
    pub busy: Option<String>,
}

/// The records left in instance folder `folder`, without taking a lock or changing anything.
pub fn pending(ctx: &Ctx, folder: &str) -> LauncherResult<Vec<Pending>> {
    let root = ctx.paths.instance_dir(folder)?;
    let mut found = Vec::new();
    if new_instance::has_journal(&root) {
        found.push(Pending {
            kind: PendingKind::NewInstance,
            path: root.join(new_instance::JOURNAL).display().to_string(),
        });
    }
    if crate::snapshot::has_interrupted_restore(&root) {
        found.push(Pending {
            kind: PendingKind::SnapshotRestore,
            path: crate::snapshot::restore_journal_path(&root)
                .display()
                .to_string(),
        });
    }
    if crate::content_store::convert::has_journal(&root) {
        found.push(Pending {
            kind: PendingKind::ContentConvert,
            path: crate::content_store::convert::journal_path(&root)
                .display()
                .to_string(),
        });
    }
    if staged_apply::has_stage(&root) {
        found.push(Pending {
            kind: PendingKind::StagedApply,
            path: staged_apply::stage_root(&root).display().to_string(),
        });
    }
    Ok(found)
}

/// Settle what is left in instance folder `folder`, and with `keep_aside`, move what recovery
/// still cannot settle into the instance's `.agora/moved-aside/` folder. Deletes nothing it was
/// not proven to own (recovery's own rules), and nothing at all when keeping aside.
pub fn resolve(ctx: &Ctx, folder: &str, keep_aside: bool) -> LauncherResult<Resolution> {
    let root = ctx.paths.instance_dir(folder)?;
    let mut done = Resolution::default();
    // Without the database an apply with a receipt cannot be judged; recovery then says so, and
    // keeping aside does not need it.
    let conn = crate::db::local_state_connection(&ctx.paths.local_state_db()).ok();

    if new_instance::has_journal(&root) {
        match new_instance::settle(&ctx.lock_manager, &root, conn.as_ref()) {
            StagedRecovery::RolledBack { .. } => {
                done.settled.push(format!(
                    "'{folder}' was never registered, so its half-made folder was removed."
                ));
                return Ok(done);
            }
            StagedRecovery::Finished { .. } => done
                .settled
                .push(format!("Finished creating instance '{folder}'.")),
            StagedRecovery::Busy(reason) => {
                done.busy = Some(reason);
                return Ok(done);
            }
            StagedRecovery::NeedsHand(_) if keep_aside => {
                let locks = publication_locks(ctx, &root, folder)?;
                let Some(_locks) = locks else {
                    done.busy = Some(busy_reason(folder));
                    return Ok(done);
                };
                done.kept_at
                    .push(keep_record_aside(&root)?.display().to_string());
            }
            StagedRecovery::NeedsHand(reason) => done.unresolved.push(Unresolved {
                kind: PendingKind::NewInstance,
                reason,
            }),
        }
    }

    let converting = crate::content_store::convert::has_journal(&root);
    let restoring = crate::snapshot::has_interrupted_restore(&root);
    if !staged_apply::has_stage(&root) && !converting && !restoring {
        return Ok(done);
    }
    let lock = match ctx.lock_manager.acquire_with_timeout_typed(
        LockResource::Instance(folder.to_string()),
        "resolving an interrupted change",
        std::time::Duration::ZERO,
        None,
    ) {
        Ok(lock) => lock,
        Err(LockRefusal::Held(_)) => {
            done.busy = Some(busy_reason(folder));
            return Ok(done);
        }
        Err(LockRefusal::Unavailable(error)) => return Err(error),
    };
    if restoring {
        match crate::snapshot::recover_interrupted_restore(&root) {
            Ok(_) => done.settled.push(format!(
                "Settled an interrupted snapshot restore in instance '{folder}'."
            )),
            Err(_) if keep_aside => done
                .kept_at
                .push(keep_restore_aside(&lock, &root)?.display().to_string()),
            Err(reason) => done.unresolved.push(Unresolved {
                kind: PendingKind::SnapshotRestore,
                reason,
            }),
        }
        if !staged_apply::has_stage(&root) && !converting {
            return Ok(done);
        }
    }
    if converting {
        let settled = ctx
            .paths
            .instance_manifest(folder)
            .map_err(|error| error.to_string())
            .and_then(|manifest| {
                crate::content_store::convert::settle_journal(&root, &manifest)
                    .map_err(|error| error.to_string())
            });
        match settled {
            Ok(_) => done.settled.push(format!(
                "Finished an interrupted content conversion in instance '{folder}'."
            )),
            Err(_) if keep_aside => done.kept_at.push(
                keep_aside_folder(
                    &lock,
                    &root,
                    &crate::content_store::convert::journal_path(&root),
                    "content-convert",
                )?
                .display()
                .to_string(),
            ),
            Err(reason) => done.unresolved.push(Unresolved {
                kind: PendingKind::ContentConvert,
                reason,
            }),
        }
        if !staged_apply::has_stage(&root) {
            return Ok(done);
        }
    }
    let mut reasons = Vec::new();
    for outcome in staged_apply::settle_holding(&lock, folder, &root, conn.as_ref()) {
        match outcome {
            StagedRecovery::RolledBack { .. } => done.settled.push(format!(
                "Put instance '{folder}' back as it was before an interrupted change."
            )),
            StagedRecovery::Finished { .. } => done.settled.push(format!(
                "Finished an interrupted change to instance '{folder}'."
            )),
            StagedRecovery::Busy(reason) => done.busy = Some(reason),
            StagedRecovery::NeedsHand(reason) => reasons.push(reason),
        }
    }
    if done.busy.is_some() || !staged_apply::has_stage(&root) {
        return Ok(done);
    }
    if keep_aside {
        done.kept_at
            .push(keep_stage_aside(&lock, &root)?.display().to_string());
    } else {
        if reasons.is_empty() {
            reasons.push(format!(
                "{} is still there after recovery settled it",
                staged_apply::stage_root(&root).display()
            ));
        }
        done.unresolved
            .extend(reasons.into_iter().map(|reason| Unresolved {
                kind: PendingKind::StagedApply,
                reason,
            }));
    }
    Ok(done)
}

/// The command that resolves instance folder `folder`, as every refusal names it.
pub fn command(folder: &str) -> String {
    format!("agora instance recover {folder}")
}

/// The refusal a writer gets while `folder` holds a change recovery could not settle.
pub(crate) fn needs_attention(folder: &str, reasons: &[String]) -> LauncherError {
    LauncherError::generic(
        ErrorCode::InstanceNeedsAttention,
        format!(
            "Instance '{folder}' has an interrupted change Agora could not finish or undo on its \
             own ({}), so it is not changed further until you decide. Open the instance in Agora, \
             or run `{}` to try again and `--keep-aside --yes` to keep Agora's files aside and \
             use the instance as it stands.",
            reasons.join("; "),
            command(folder)
        ),
    )
}

fn busy_reason(folder: &str) -> String {
    format!("another Agora is changing instance '{folder}' right now; try again when it is done")
}

/// The locks a publication record's writer would hold: this folder's, and the instance the
/// record names when it is another (a staging folder, or a record copied from one). `None` when
/// one is held.
fn publication_locks(
    ctx: &Ctx,
    root: &Path,
    folder: &str,
) -> LauncherResult<Option<Vec<LockGuard>>> {
    let mut names = vec![folder.to_string()];
    if let Ok(bytes) = std::fs::read(root.join(new_instance::JOURNAL)) {
        if let Some(named) = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| value.get("instance_id")?.as_str().map(str::to_string))
        {
            if named != folder && crate::app_paths::validate_path_component(&named).is_ok() {
                names.push(named);
            }
        }
    }
    names.sort();
    let mut held = Vec::new();
    for name in names {
        match ctx.lock_manager.acquire_with_timeout_typed(
            LockResource::Instance(name),
            "keeping an interrupted new instance's record aside",
            std::time::Duration::ZERO,
            None,
        ) {
            Ok(lock) => held.push(lock),
            Err(LockRefusal::Held(_)) => return Ok(None),
            Err(LockRefusal::Unavailable(error)) => return Err(error),
        }
    }
    Ok(Some(held))
}

/// A fresh, unused folder below the instance's `.agora/moved-aside/`, named for what it keeps and
/// when. Every folder on the way must be a plain folder (or not there yet): a link is refused.
fn aside_folder(root: &Path, what: &str) -> LauncherResult<PathBuf> {
    let mut base = root.to_path_buf();
    for part in ASIDE_DIR {
        base.push(part);
        match std::fs::symlink_metadata(&base) {
            Ok(kind) if kind.is_dir() && !agora_game_api::is_a_reparse_point(&kind) => {}
            Ok(_) => {
                return Err(refused(format!(
                    "{} is not a plain folder, so nothing was kept aside there",
                    base.display()
                )))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&base).map_err(|error| io(&base, error))?
            }
            Err(error) => return Err(io(&base, error)),
        }
    }
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let mut candidate = base.join(format!("{what}-{stamp}"));
    let mut counter = 1;
    while std::fs::symlink_metadata(&candidate).is_ok() {
        candidate = base.join(format!("{what}-{stamp}.{counter}"));
        counter += 1;
    }
    Ok(candidate)
}

/// Move the whole stage folder aside, under the instance lock the caller holds.
fn keep_stage_aside(lock: &LockGuard, root: &Path) -> LauncherResult<PathBuf> {
    keep_aside_folder(lock, root, &staged_apply::stage_root(root), "stage")
}

/// Move the record folder `stage` (inside `root`) aside as `what-<time>`, under the instance lock
/// the caller holds. A rename inside the instance: nothing is copied or deleted.
fn keep_aside_folder(
    _lock: &LockGuard,
    root: &Path,
    stage: &Path,
    what: &str,
) -> LauncherResult<PathBuf> {
    staged_apply::plain_directory(root)?;
    let stage = stage.to_path_buf();
    match std::fs::symlink_metadata(&stage) {
        Ok(kind) if kind.is_dir() && !agora_game_api::is_a_reparse_point(&kind) => {}
        Ok(_) => {
            return Err(refused(format!(
                "{} is not a plain folder (a link, or a file), so it was not moved",
                stage.display()
            )))
        }
        Err(error) => return Err(io(&stage, error)),
    }
    let to = aside_folder(root, what)?;
    crate::recovery::rename_directory(&stage, &to).map_err(|error| io(&stage, error))?;
    crate::recovery::sync_parent(&to).map_err(|error| io(&to, error))?;
    // The instance may hold part of the change now and for good: a recovery snapshot taken before
    // it no longer describes it.
    let _ = crate::snapshot::mark_instance_mutated(root);
    Ok(to)
}

/// Move what an interrupted restore left (its journal, its marker and its backup folder) aside
/// together, under the instance lock the caller holds. Renames inside the instance: nothing is
/// copied or deleted, and the backup folder keeps the instance's own files.
fn keep_restore_aside(_lock: &LockGuard, root: &Path) -> LauncherResult<PathBuf> {
    staged_apply::plain_directory(root)?;
    let to = aside_folder(root, "snapshot-restore")?;
    std::fs::create_dir_all(&to).map_err(|error| io(&to, error))?;
    for name in [
        crate::snapshot::RESTORE_JOURNAL_FILE,
        crate::snapshot::RESTORE_MARKER,
    ] {
        let from = root.join(name);
        if std::fs::symlink_metadata(&from).is_err() {
            continue;
        }
        crate::recovery::move_file_below(root, &from, &to.join(name))?;
    }
    let pre = crate::snapshot::pre_restore_dir(root);
    match std::fs::symlink_metadata(&pre) {
        Ok(kind) if kind.is_dir() && !agora_game_api::is_a_reparse_point(&kind) => {
            let into = to.join(crate::snapshot::PRE_RESTORE_DIR);
            crate::recovery::rename_directory(&pre, &into).map_err(|error| io(&pre, error))?;
            crate::recovery::sync_parent(&into).map_err(|error| io(&into, error))?;
        }
        Ok(_) => {
            return Err(refused(format!(
                "{} is not a plain folder, so it was not moved",
                pre.display()
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io(&pre, error)),
    }
    let _ = crate::snapshot::mark_instance_mutated(root);
    Ok(to)
}

/// Move a publication record's journal and marker aside, under the locks the caller holds.
fn keep_record_aside(root: &Path) -> LauncherResult<PathBuf> {
    staged_apply::plain_directory(root)?;
    let to = aside_folder(root, "new-instance")?;
    for name in [new_instance::JOURNAL, new_instance::MARKER] {
        let from = root.join(name);
        if std::fs::symlink_metadata(&from).is_err() {
            continue;
        }
        crate::recovery::move_file_below(root, &from, &to.join(name))?;
    }
    Ok(to)
}

fn refused(message: String) -> LauncherError {
    LauncherError::generic(ErrorCode::RecoveryRefused, message)
}

fn io(path: &Path, error: std::io::Error) -> LauncherError {
    LauncherError::generic(
        ErrorCode::RecoveryRefused,
        format!("{}: {error}", path.display()),
    )
}

#[cfg(test)]
#[path = "instance_recovery_tests.rs"]
mod tests;
