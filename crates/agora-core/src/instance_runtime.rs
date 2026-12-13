//! Durable record of whether a game is currently using an instance.
//!
//! # Why this is not just the instance lock
//!
//! [`LockResource::Instance`](crate::lock_manager::LockResource::Instance) is a
//! short-lived mutex held by whichever process is *mutating* an instance. It
//! cannot express "a game is running", because the game outlives the critical
//! section — and, on the delegated launch path, can outlive the launcher
//! itself. A lock owned by the launcher gets released (or correctly detected as
//! stale, its owner being genuinely dead) while Minecraft is still writing to
//! `saves/`, at which point another process is free to restore a snapshot out
//! from under a live game.
//!
//! So ownership has to track the *game*, not the launcher. The lease records
//! the game's OS-level [`ProcessIdentity`] — pid plus start time plus
//! executable — which
//! [`process_identity::check`](crate::process_identity::check) answers
//! fail-closed against pid reuse.
//!
//! # The starting window
//!
//! Between spawning the game and learning its identity there is a window where
//! a crash leaves a `Starting` lease with no identity to verify. That state is
//! deliberately **not** self-clearing: a launcher that died proves nothing
//! about whether a game exists, and neither does a timeout. It blocks mutation
//! until [`clear`] is called explicitly, which is a decision for the user to
//! make once they can see no game is running.
//!
//! Lease files live under the locks root, never inside the instance directory —
//! coordination state must not be something a restore can roll back.

use crate::app_paths::AppPaths;
use crate::ctx::Ctx;
use crate::error::{LauncherError, LauncherResult};
use crate::lock_manager::{LockGuard, LockManager, LockRefusal, LockResource};
use crate::process_identity::{self, ProcessCheck, ProcessIdentity};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

const RUNTIME_LEASE_SCHEMA_VERSION: u32 = 1;

/// How far along a launch is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeState {
    /// Spawned, or about to be, but the game's identity is not yet recorded.
    Starting,
    /// Running, with a verifiable process identity.
    Running,
}

/// The durable "this instance is in use" record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeLease {
    pub schema_version: u32,
    pub instance_id: String,
    /// Identifies this particular launch. Only the holder of a matching
    /// generation may clear the lease, so a late exit handler from a previous
    /// launch cannot release the current one.
    pub generation: String,
    pub state: RuntimeState,
    /// Present once the game has been identified.
    pub identity: Option<ProcessIdentity>,
    pub launcher_pid: u32,
    pub recorded_at: String,
}

fn lease_path(paths: &AppPaths, instance_id: &str) -> LauncherResult<PathBuf> {
    // Reuses the lock path validation, then swaps the extension, so an
    // instance id that is unsafe as a lock name is unsafe here too.
    let lock = paths.instance_lock(instance_id)?;
    Ok(lock.with_extension("runtime.json"))
}

fn write_lease(paths: &AppPaths, lease: &RuntimeLease) -> LauncherResult<()> {
    let path = lease_path(paths, &lease.instance_id)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| LauncherError::Generic {
            code: "ERR_RUNTIME_LEASE".into(),
            message: format!("Could not create the lock directory: {e}"),
        })?;
    }
    let bytes = serde_json::to_vec_pretty(lease).map_err(|e| LauncherError::Generic {
        code: "ERR_RUNTIME_LEASE".into(),
        message: format!("Could not serialize the runtime lease: {e}"),
    })?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &bytes).map_err(|e| LauncherError::Generic {
        code: "ERR_RUNTIME_LEASE".into(),
        message: format!("Could not write the runtime lease: {e}"),
    })?;
    fs::rename(&tmp, &path).map_err(|e| LauncherError::Generic {
        code: "ERR_RUNTIME_LEASE".into(),
        message: format!("Could not publish the runtime lease: {e}"),
    })
}

/// Read the current lease, if any. Only a missing file means "no lease": a permission denial, a
/// Windows sharing violation, a directory at the path or any other read failure is "can't tell"
/// and returned as an error, so no caller can proceed as if the instance were idle. A corrupt or
/// future-version lease is likewise reported as occupied — see [`check_idle`].
pub fn read(paths: &AppPaths, instance_id: &str) -> LauncherResult<Option<RuntimeLease>> {
    let path = lease_path(paths, instance_id)?;
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(LauncherError::Generic {
                code: "ERR_RUNTIME_LEASE_UNREADABLE".into(),
                message: format!(
                    "The launch record at {} could not be read ({error}), so it is not possible \
                     to tell whether a game is using it. Close any running game and try again.",
                    path.display()
                ),
            })
        }
    };
    match serde_json::from_slice::<RuntimeLease>(&bytes) {
        Ok(lease) if lease.schema_version == RUNTIME_LEASE_SCHEMA_VERSION => Ok(Some(lease)),
        // Unreadable or from a future version: report it as occupied. Deleting
        // it would be assuming the instance is idle on the strength of a file
        // we could not parse.
        _ => Err(LauncherError::Generic {
            code: "ERR_RUNTIME_LEASE_UNREADABLE".into(),
            message: format!(
                "The launch record at {} cannot be read, so it is not possible to tell whether a \
                 game is using it. Close any running game and remove that file to continue.",
                path.display()
            ),
        }),
    }
}

/// Publish a `Starting` lease and return its generation.
///
/// Call this *before* spawning, while holding the instance lock.
pub fn publish_starting(paths: &AppPaths, instance_id: &str) -> LauncherResult<String> {
    let generation = uuid::Uuid::new_v4().to_string();
    write_lease(
        paths,
        &RuntimeLease {
            schema_version: RUNTIME_LEASE_SCHEMA_VERSION,
            instance_id: instance_id.to_string(),
            generation: generation.clone(),
            state: RuntimeState::Starting,
            identity: None,
            launcher_pid: std::process::id(),
            recorded_at: chrono::Utc::now().to_rfc3339(),
        },
    )?;
    Ok(generation)
}

/// Upgrade the lease to `Running` once the game's identity is known.
pub fn publish_running(
    paths: &AppPaths,
    instance_id: &str,
    generation: &str,
    identity: ProcessIdentity,
) -> LauncherResult<()> {
    write_running(paths, instance_id, generation, Some(identity))
}

/// Record that the game is running although its OS identity could not be read.
///
/// The launcher is watching the child handle, so it can still clear the lease
/// when the game exits. After an Agora restart there is no identity to verify:
/// the lease is then treated as an unfinished launch (indeterminate), never as
/// a free instance, until the user clears it.
pub fn publish_running_unverified(
    paths: &AppPaths,
    instance_id: &str,
    generation: &str,
) -> LauncherResult<()> {
    write_running(paths, instance_id, generation, None)
}

fn write_running(
    paths: &AppPaths,
    instance_id: &str,
    generation: &str,
    identity: Option<ProcessIdentity>,
) -> LauncherResult<()> {
    write_lease(
        paths,
        &RuntimeLease {
            schema_version: RUNTIME_LEASE_SCHEMA_VERSION,
            instance_id: instance_id.to_string(),
            generation: generation.to_string(),
            state: RuntimeState::Running,
            identity,
            launcher_pid: std::process::id(),
            recorded_at: chrono::Utc::now().to_rfc3339(),
        },
    )
}

/// Release the lease.
///
/// A supplied generation must match. A running lease is released only after
/// the process and its job have been shown to be gone.
pub fn clear(paths: &AppPaths, instance_id: &str, generation: Option<&str>) -> LauncherResult<()> {
    let _lock = LockManager::new(paths.locks_root()).acquire(
        LockResource::Instance(instance_id.to_string()),
        "clear-runtime-lease",
    )?;
    clear_holding(paths, instance_id, generation, None)
}

fn clear_holding(
    paths: &AppPaths,
    instance_id: &str,
    generation: Option<&str>,
    exited_child: Option<u32>,
) -> LauncherResult<()> {
    let Some(lease) = read(paths, instance_id)? else {
        return Ok(());
    };
    if generation.is_some_and(|generation| lease.generation != generation) {
        return Ok(());
    }
    if lease.state == RuntimeState::Running
        && !lease.identity.as_ref().is_some_and(|identity| {
            (exited_child == Some(identity.pid) && identity.job.is_none())
                || process_identity::check(identity) == ProcessCheck::Gone
        })
    {
        return Ok(());
    }
    remove_lease(paths, instance_id)
}

/// Release a matching direct-launch lease after waiting successfully on its child handle.
/// A job still needs its own liveness check, since its other members can outlive that child.
pub fn clear_after_child_exit(
    paths: &AppPaths,
    instance_id: &str,
    generation: &str,
    pid: u32,
) -> LauncherResult<()> {
    let _lock = LockManager::new(paths.locks_root()).acquire(
        LockResource::Instance(instance_id.to_string()),
        "clear-runtime-lease",
    )?;
    clear_holding(paths, instance_id, Some(generation), Some(pid))
}

/// Release a `Running` lease whose recorded identity matches `identity` once that process and any
/// job it belongs to are provably gone. Never clears a `Starting` or another launch's lease.
pub fn clear_finished_launch(
    paths: &AppPaths,
    instance_id: &str,
    identity: &ProcessIdentity,
) -> LauncherResult<()> {
    let _lock = LockManager::new(paths.locks_root()).acquire(
        LockResource::Instance(instance_id.to_string()),
        "clear-runtime-lease",
    )?;
    let Some(lease) = read(paths, instance_id)? else {
        return Ok(());
    };
    if lease.state == RuntimeState::Running
        && lease.identity.as_ref() == Some(identity)
        && process_identity::check(identity) == ProcessCheck::Gone
    {
        remove_lease(paths, instance_id)?;
    }
    Ok(())
}

/// Summary of what [`clear_launch`] cleared for an instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearedLaunch {
    pub instance_id: String,
    pub cleared_lease: bool,
    pub cleared_spawning: bool,
    pub swapped_user_files: Option<(String, String)>,
}

fn live_identity_reason(
    identity: &ProcessIdentity,
    view: &dyn process_identity::ProcessView,
) -> Option<String> {
    if let Some(job) = identity.job.as_deref() {
        if let Ok(count) = view.job_members(job) {
            if count > 0 {
                return Some(format!(
                    "The game's launch still has {count} running process(es). Close the game \
                     before clearing the launch state."
                ));
            }
        }
    }
    if process_identity::check_with(identity, view) == ProcessCheck::Alive {
        return Some(format!(
            "The game is still running (process {}). Close it before clearing the launch state.",
            identity.pid
        ));
    }
    None
}

/// User override (`agora instance clear-launch <id>`): clear a stuck `Starting` or unverified
/// launch state once the player has checked that the game is closed.
///
/// Under the instance lock, still refuses whenever positive evidence shows a process is alive
/// (a recorded identity that checks `Alive`, a job with running members, a process running from
/// the instance folder, or positive live evidence in the user-files or sibling tool-swap journal),
/// naming which. Otherwise removes the runtime lease and clears any stuck user-files `spawning`
/// mark (`spawning` / `starting_launcher`).
pub fn clear_launch(ctx: &Ctx, instance_id: &str) -> LauncherResult<ClearedLaunch> {
    let _lock = LockManager::new(ctx.paths.locks_root()).acquire(
        LockResource::Instance(instance_id.to_string()),
        "clear-launch",
    )?;
    let view = ctx.process_view();

    if let Ok(Some(lease)) = read(&ctx.paths, instance_id) {
        if let Some(identity) = &lease.identity {
            if let Some(message) = live_identity_reason(identity, &*view) {
                return Err(LauncherError::Generic {
                    code: "ERR_INSTANCE_RUNNING".into(),
                    message,
                });
            }
        }
    }

    let instance_dir = ctx.paths.instance_dir(instance_id)?;
    if fs::symlink_metadata(&instance_dir).is_ok() {
        let from_dir = view.running_from(&instance_dir);
        if !from_dir.processes.is_empty() {
            let listed = from_dir
                .processes
                .iter()
                .map(|p| format!("{} (pid {})", p.exe.display(), p.pid))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(LauncherError::Generic {
                code: "ERR_INSTANCE_RUNNING".into(),
                message: format!(
                    "Process(es) {listed} are still running from {}. Close the game before \
                     clearing the launch state.",
                    instance_dir.display()
                ),
            });
        }
    }

    if let Ok(conn) = ctx.db() {
        if let Ok(open) = crate::session_ledger::open_sessions_for_instance(&conn, instance_id) {
            for session in &open {
                if let Some(process) = &session.game_process {
                    if let Some(message) = live_identity_reason(process, &*view) {
                        return Err(LauncherError::Generic {
                            code: "ERR_INSTANCE_RUNNING".into(),
                            message,
                        });
                    }
                }
            }
        }
    }

    let mut cleared_spawning = false;
    let mut swapped_user_files = None;
    match instance_game_and_store(ctx, instance_id) {
        Ok(Some((game, store))) => {
            match crate::game_user_files::clear_spawning_for_instance(
                ctx,
                &game,
                &store,
                instance_id,
            )
            .map_err(|error| LauncherError::Generic {
                code: "ERR_RUNTIME_LEASE".into(),
                message: error.to_string(),
            })? {
                crate::game_user_files::ClearSpawningOutcome::Live(message) => {
                    return Err(LauncherError::Generic {
                        code: "ERR_INSTANCE_RUNNING".into(),
                        message,
                    });
                }
                crate::game_user_files::ClearSpawningOutcome::Cleared(cleared) => {
                    cleared_spawning = cleared.cleared_spawning;
                    if cleared.swapped_files {
                        swapped_user_files = Some((game.to_string(), store.to_string()));
                    }
                }
            }
        }
        Ok(None) => {}
        Err(message) => {
            return Err(LauncherError::Generic {
                code: "ERR_RUNTIME_LEASE".into(),
                message,
            });
        }
    }

    let lease_file = lease_path(&ctx.paths, instance_id)?;
    let cleared_lease = if fs::symlink_metadata(&lease_file).is_ok() {
        remove_lease(&ctx.paths, instance_id)?;
        true
    } else {
        false
    };

    Ok(ClearedLaunch {
        instance_id: instance_id.to_string(),
        cleared_lease,
        cleared_spawning,
        swapped_user_files,
    })
}

/// Release a matching Starting lease when spawning fails. The launcher still holds the instance lock.
pub fn clear_failed_start(
    paths: &AppPaths,
    instance_id: &str,
    generation: &str,
    _lock: &LockGuard,
) -> LauncherResult<()> {
    if read(paths, instance_id)?.is_some_and(|lease| {
        lease.generation == generation && lease.state == RuntimeState::Starting
    }) {
        remove_lease(paths, instance_id)?;
    }
    Ok(())
}

fn remove_lease(paths: &AppPaths, instance_id: &str) -> LauncherResult<()> {
    match fs::remove_file(lease_path(paths, instance_id)?) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(LauncherError::Generic {
            code: "ERR_RUNTIME_LEASE".into(),
            message: format!("Could not clear the runtime lease: {error}"),
        }),
    }
}

/// Whether the runtime lease proves the recorded game is gone. Only a `Running` lease whose
/// process identity no longer verifies is proof; no lease at all is not, because a delegated
/// launch keeps no process identity and the game may still run. Never clears anything.
pub fn game_is_provably_gone(paths: &AppPaths, instance_id: &str) -> bool {
    match read(paths, instance_id) {
        Ok(Some(lease)) => match (lease.state, lease.identity) {
            // Provably gone, not merely unlooked-up: a failed check proves nothing.
            (RuntimeState::Running, Some(identity)) => {
                process_identity::check(&identity) == ProcessCheck::Gone
            }
            _ => false,
        },
        _ => false,
    }
}

/// Whether this instance has any runtime record at all, readable or not. An unreadable record
/// counts as present: it cannot prove the game is gone.
pub fn game_has_record(paths: &AppPaths, instance_id: &str) -> bool {
    !matches!(read(paths, instance_id), Ok(None))
}

/// What to do about a launch that was recorded but never verified. The same words reach the player
/// from the `ERR_INSTANCE_LAUNCH_INDETERMINATE` refusal, from [`game_activity`]'s can't-tell answer
/// and from [`ensure_game_not_running`], so the instruction cannot drift between them.
///
/// It names no command and no instance id: this sentence is shared by the desktop app, where
/// neither belongs. Each frontend adds its own way to clear the launch state — a button in the
/// desktop, `agora instance clear-launch <id>` in the CLI — because each already knows which
/// instance it is asking about.
fn indeterminate_guidance() -> &'static str {
    "Close the game if it is open, then clear the launch state and try again."
}

/// The whole indeterminate refusal for an instance: what was seen, and what to do about it.
fn indeterminate_message(game: &str) -> String {
    format!(
        "A launch was recorded but never finished starting, so it is not possible to tell \
         whether {game} is running. {}",
        indeterminate_guidance()
    )
}

/// What to call an instance's game in a sentence a player reads.
///
/// This module is shared by every game, so a message that names one of them is wrong for an
/// instance of another: a killed Skyrim launch used to say it could not tell whether *Minecraft*
/// was running. The instance's own game definition supplies the display name; an instance whose
/// game is not installed here — or whose row cannot be read — falls back to "the game", which is
/// true of every game and never names the wrong one.
pub(crate) fn game_label(ctx: &Ctx, instance_id: &str) -> String {
    let Ok(Some(game)) = crate::game_instance::game_of(ctx, instance_id) else {
        return "the game".to_string();
    };
    ctx.games
        .game(&game)
        .map(|definition| definition.name.clone())
        .unwrap_or_else(|| "the game".to_string())
}

/// Establish that no game is using this instance.
///
/// Call while holding the instance lock, before any mutation. A lease whose game cannot be looked
/// up is not cleared: a question that got no answer proves nothing, so it refuses.
///
/// `game` names the game in the refusal, so a player of any game reads the right one; callers that
/// have a [`Ctx`] get it from [`game_label`].
pub fn check_idle(paths: &AppPaths, instance_id: &str, game: &str) -> LauncherResult<()> {
    let Some(lease) = read(paths, instance_id)? else {
        return Ok(());
    };
    match (lease.state, &lease.identity) {
        (RuntimeState::Running, Some(identity)) => {
            match process_identity::check(identity) {
                ProcessCheck::Alive => {
                    return Err(LauncherError::Generic {
                        code: "ERR_INSTANCE_RUNNING".into(),
                        message: format!(
                            "{game} is still running. Close the game before changing this \
                             instance."
                        ),
                    });
                }
                // The recorded process is provably gone — pid, start time, and executable no
                // longer match — so the lease is stale.
                ProcessCheck::Gone => remove_lease(paths, instance_id)?,
                ProcessCheck::CantTell(why) => {
                    let guidance = indeterminate_guidance();
                    return Err(LauncherError::Generic {
                        code: "ERR_RUNTIME_LEASE_UNREADABLE".into(),
                        message: format!(
                            "A launch recorded a process that could not be checked ({why}), so it is \
                             not possible to tell whether the game is running. {guidance}"
                        ),
                    });
                }
            }
            Ok(())
        }
        // Recorded as running but with nothing to verify: the same
        // indeterminate case as Starting.
        (RuntimeState::Running, None) | (RuntimeState::Starting, _) => {
            Err(LauncherError::Generic {
                code: "ERR_INSTANCE_LAUNCH_INDETERMINATE".into(),
                message: indeterminate_message(game),
            })
        }
    }
}

/// What is known about whether an instance's game is using it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameActivity {
    /// A verified live game, or a view/wrap of the instance.
    Running,
    /// A launch was recorded but never verified: the files may be swapped in and the process that
    /// was starting the game has not recorded it. Something holds the instance, but no game is
    /// proven to be running — so a refusal must not tell the player to close one.
    Starting,
    /// Nothing says a game is using it.
    Idle,
    /// A record that answers the question cannot be read. The risky action must refuse.
    CouldNotTell(String),
}

/// Whether this instance's game is using it, from one place for every caller.
///
/// Game-free: it reads the instance's own user-files journal (which names its game and store), the
/// session ledger's open sessions, and the runtime lease the Minecraft launch publishes. An open
/// session with a live owner is a launch that has not ended, which is the only record a Linux view
/// writes; a game with no journaled files writes no journal either. An unreadable record is
/// [`GameActivity::CouldNotTell`], never `Idle`: a missing or unreadable store must not be read as
/// "no game is running".
pub fn game_activity(ctx: &Ctx, instance_id: &str) -> GameActivity {
    // The runtime lease. Minecraft publishes one; another game has none.
    match read(&ctx.paths, instance_id) {
        Err(error) => return GameActivity::CouldNotTell(error.to_string()),
        Ok(Some(lease)) => match (lease.state, &lease.identity) {
            (RuntimeState::Running, Some(identity)) => match ctx.process_check(identity) {
                ProcessCheck::Alive => return GameActivity::Running,
                // Provably gone, so the lease is stale: what else is using the instance is the
                // next question.
                ProcessCheck::Gone => {}
                // The record is there and the OS gave no answer: not Idle, and not a game to close
                // either.
                ProcessCheck::CantTell(why) => {
                    return GameActivity::CouldNotTell(format!(
                        "a launch recorded a process that could not be checked ({why})"
                    ))
                }
            },
            (RuntimeState::Running, None) | (RuntimeState::Starting, _) => {
                return GameActivity::Starting;
            }
        },
        Ok(None) => {}
    }

    // The instance's user-files journal: live processes, a running-from folder, or a launch that
    // swapped the files in and has not spawned yet.
    match instance_game_and_store(ctx, instance_id) {
        Ok(Some((game, store))) => match crate::game_user_files::details(ctx, &game, &store) {
            Err(error) => return GameActivity::CouldNotTell(error.to_string()),
            Ok(Some(details)) if details.instance == instance_id => {
                if details.running {
                    return if details.starting {
                        GameActivity::Starting
                    } else {
                        GameActivity::Running
                    };
                }
                if crate::game_user_files::details_spawning_without_dead_process(&details) {
                    return GameActivity::Starting;
                }
            }
            _ => {}
        },
        Ok(None) => {}
        Err(error) => return GameActivity::CouldNotTell(error),
    }

    // The session ledger's open sessions. A live owner means the session has not ended; this is
    // the only record a Linux view or a game with no journaled files writes.
    match ledger_session_running(ctx, instance_id) {
        Ok(true) => GameActivity::Running,
        Ok(false) => GameActivity::Idle,
        Err(error) => GameActivity::CouldNotTell(error),
    }
}

/// Refuse a change while the instance's game may be using it. `action` completes the sentence
/// "close the game before ...". Only proven idle passes: running, starting and "could not tell"
/// all refuse.
///
/// The refusal says what the player can do about it: a verified game gets "close the game", while a
/// launch that never finished starting gets the [`indeterminate_guidance`] the
/// `ERR_INSTANCE_LAUNCH_INDETERMINATE` error gives, because there is no game to close.
pub fn ensure_game_not_running(ctx: &Ctx, instance_id: &str, action: &str) -> Result<(), String> {
    match game_activity(ctx, instance_id) {
        GameActivity::Idle => Ok(()),
        GameActivity::Running => Err(format!(
            "'{instance_id}' is running; close the game before {action}"
        )),
        GameActivity::Starting => Err(format!(
            "{} Refusing to {action}.",
            indeterminate_message(&game_label(ctx, instance_id))
        )),
        GameActivity::CouldNotTell(reason) => Err(format!(
            "could not tell whether '{instance_id}' is running ({reason}); refusing to {action}"
        )),
    }
}

/// One typed answer to "may this process change instance X now?" (MASTER_SPEC §32.13).
///
/// The question used to have four differently shaped answers — an `InstanceGuard` or a
/// `LauncherError` code, a [`GameActivity`], a lock error code and a boolean — so every caller
/// compared code strings to tell "the game is running" from "a record could not be read". This is
/// the one decision: [`may_mutate`] asks it, [`InstanceGuard::for_mutation`] and its siblings are
/// this answer turned back into the guard-or-error the UI matches on, and a caller that needs to
/// know *why* matches a variant instead of a string.
///
/// `CantTell` never permits a change: an unreadable lease, an unreadable user-files session or
/// session store, and a launch that recorded nothing to verify all refuse.
#[derive(Debug)]
pub enum MayMutate {
    /// Nothing is using the instance, and the caller holds its exclusive writer lock. Dropping the
    /// guard releases the lock.
    Yes(InstanceGuard),
    /// Something is using it now. Wait for it to finish; a change would race it.
    Busy {
        cause: BusyCause,
        /// The refusal as the existing callers' error codes describe it, so the UI keeps
        /// `ERR_INSTANCE_RUNNING` / `ERR_LOCK_TIMEOUT` and their messages.
        error: LauncherError,
    },
    /// A record that answers the question could not be read, or a launch was recorded with no
    /// process identity to verify, or the instance lock could not be taken for a reason other
    /// than someone holding it, or an interrupted change in the instance could not be settled
    /// (`ERR_INSTANCE_NEEDS_ATTENTION`, resolved by [`crate::instance_recovery::resolve`]).
    /// Nothing is known, so nothing may change.
    CantTell { error: LauncherError },
}

/// What is using the instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyCause {
    /// The instance's game: a live runtime lease, a live user-files session, or an open session
    /// whose owner is alive.
    Game,
    /// Another Agora operation holding the instance's writer lock.
    Lock,
}

/// The liveness half of the answer: before the lock is tried, and again (by
/// [`liveness_holding`]) once it is held.
pub(crate) enum Liveness {
    /// Nothing says a game is using the instance.
    Free,
    /// The instance's game is using it.
    Busy(LauncherError),
    /// A record could not be read, or a launch has nothing to verify.
    CantTell(LauncherError),
}

impl MayMutate {
    /// This answer as the guard or error [`InstanceGuard`]'s functions have always returned.
    ///
    /// The codes and messages are unchanged on purpose: the desktop UI and the CLI match on them,
    /// and this slice moves the decision, not the user-visible behaviour.
    fn into_result(self) -> LauncherResult<InstanceGuard> {
        match self {
            MayMutate::Yes(guard) => Ok(guard),
            MayMutate::Busy { error, .. } | MayMutate::CantTell { error } => Err(error),
        }
    }
}

/// May this process change `instance_id` now? Takes the instance's writer lock when it may.
///
/// One decision, in this order: the runtime lease, then the game's own session records, then the
/// lock (waiting the lock manager's default), then the lease and the sessions again — a launch
/// that was already in flight can have published its record while this call waited. The game
/// checks come first so a running game is refused at once instead of after a 30-second wait.
pub fn may_mutate(ctx: &Ctx, instance_id: &str, operation: &str) -> MayMutate {
    decide(ctx, instance_id, operation, false, |resource, operation| {
        ctx.lock_manager.acquire_typed(resource, operation)
    })
}

/// [`may_mutate`] with the user's explicit "change it while the game runs" answer (MASTER_SPEC
/// §32.13 override). The lock is still taken: two Agora operations never change one instance at
/// once, whatever the user allowed.
pub fn may_mutate_while_running(ctx: &Ctx, instance_id: &str, operation: &str) -> MayMutate {
    decide(ctx, instance_id, operation, true, |resource, operation| {
        ctx.lock_manager.acquire_typed(resource, operation)
    })
}

/// [`may_mutate`] without waiting for the lock: startup settles an instance only when nothing holds
/// it, and reports one that is held rather than queueing behind it.
pub(crate) fn may_mutate_now(ctx: &Ctx, instance_id: &str, operation: &str) -> MayMutate {
    decide(ctx, instance_id, operation, false, |resource, operation| {
        ctx.lock_manager.acquire_with_timeout_typed(
            resource,
            operation,
            std::time::Duration::ZERO,
            None,
        )
    })
}

/// [`may_mutate`] with a bounded lock wait. Test-only: the production entry points use the lock
/// manager's default wait, and a test must not spend thirty seconds proving it.
#[cfg(test)]
fn may_mutate_within(
    ctx: &Ctx,
    instance_id: &str,
    operation: &str,
    wait: std::time::Duration,
) -> MayMutate {
    decide(ctx, instance_id, operation, false, |resource, operation| {
        ctx.lock_manager
            .acquire_with_timeout_typed(resource, operation, wait, None)
    })
}

fn decide(
    ctx: &Ctx,
    instance_id: &str,
    operation: &str,
    allow_while_running: bool,
    acquire: impl FnOnce(LockResource, &str) -> Result<LockGuard, LockRefusal>,
) -> MayMutate {
    if !allow_while_running {
        if let Some(refusal) = refusal(liveness_answer(ctx, instance_id)) {
            return refusal;
        }
    }
    let lock = match acquire(LockResource::Instance(instance_id.to_string()), operation) {
        Ok(lock) => lock,
        // A held lock is busy: something is using the instance and the change has to wait.
        Err(LockRefusal::Held(error)) => {
            return MayMutate::Busy {
                cause: BusyCause::Lock,
                error,
            }
        }
        // The lock could not be asked for at all (a lock directory that is not a directory, a
        // name that is not a lock name, a cancelled wait): nothing was learned about any holder,
        // so the answer is can't-tell, not "busy".
        Err(LockRefusal::Unavailable(error)) => return MayMutate::CantTell { error },
    };
    if let Some(refusal) = check_holding(ctx, instance_id, &lock, allow_while_running) {
        return refusal;
    }
    admit(ctx, instance_id, lock, allow_while_running)
}

/// The checks [`decide`] and [`InstanceGuard::take_async`] make once the lock is held: the
/// liveness answer again, unless the user allowed the change while the game runs (a stale lease is
/// cleared either way, by the holder of the lock).
fn check_holding(
    ctx: &Ctx,
    instance_id: &str,
    lock: &LockGuard,
    allow_while_running: bool,
) -> Option<MayMutate> {
    if allow_while_running {
        // Held, so this process is the one that may write: a lease whose game is provably gone is
        // stale, and is cleared. A lease that cannot be released is can't-tell, never permission.
        return match clear_stale_lease(ctx, instance_id) {
            Ok(()) => None,
            Err(error) => Some(MayMutate::CantTell { error }),
        };
    }
    refusal(liveness_holding(ctx, instance_id, lock))
}

/// The guard, once its checks passed: what a crash left in the instance is settled first (only
/// when its game is provably not running, whatever the user allowed; see
/// [`crate::staged_apply::settle_under_new_guard`]).
fn admit(ctx: &Ctx, instance_id: &str, lock: LockGuard, allow_while_running: bool) -> MayMutate {
    let resource = LockResource::Instance(instance_id.to_string());
    if !lock.is_for_in(&ctx.paths.locks_root(), &resource) {
        return MayMutate::CantTell {
            error: LauncherError::Generic {
                code: "ERR_INVALID_LOCK".into(),
                message: format!(
                    "cannot guard '{instance_id}' under lock {}, which is not this instance's lock",
                    lock.path().display()
                ),
            },
        };
    }
    let mut guard = InstanceGuard {
        instance_id: instance_id.to_string(),
        locks_root: ctx.paths.locks_root(),
        lock: Box::new(lock),
        allow_while_running,
        settled: Box::default(),
    };
    match crate::staged_apply::settle_under_new_guard(ctx, &guard) {
        Ok(settled) => guard.settled = Box::new(settled),
        Err(error) => return MayMutate::CantTell { error },
    }
    MayMutate::Yes(guard)
}

/// Whether the instance's game is provably not running, asked by the holder of the instance's lock:
/// the answer [`decide`] acts on after it takes the lock (the runtime lease, then the game's own
/// session records), with a lease whose game is provably gone cleared first. Every path that
/// settles or moves an instance's interrupted-change records asks this with the lock held, and
/// acts only on [`Liveness::Free`].
pub(crate) fn liveness_holding(ctx: &Ctx, instance_id: &str, lock: &LockGuard) -> Liveness {
    let resource = LockResource::Instance(instance_id.to_string());
    if !lock.is_for_in(&ctx.paths.locks_root(), &resource) {
        return Liveness::CantTell(LauncherError::Generic {
            code: "ERR_INVALID_LOCK".into(),
            message: format!(
                "cannot check whether '{instance_id}' is running under lock {}, which is not this \
                 instance's lock",
                lock.path().display()
            ),
        });
    }
    // Held, so this process is the one that may write: a lease whose game is provably gone is
    // stale, and clearing it here (rather than while asking) keeps the question read-only. A lease
    // that cannot be released is can't-tell, never permission.
    if let Err(error) = clear_stale_lease(ctx, instance_id) {
        return Liveness::CantTell(error);
    }
    liveness_answer(ctx, instance_id)
}

/// The liveness answer as a refusal, or `None` when a change may proceed.
fn refusal(answer: Liveness) -> Option<MayMutate> {
    match answer {
        Liveness::Free => None,
        Liveness::Busy(error) => Some(MayMutate::Busy {
            cause: BusyCause::Game,
            error,
        }),
        Liveness::CantTell(error) => Some(MayMutate::CantTell { error }),
    }
}

/// The one liveness decision, answered by the records that exist. It only reads: a question about
/// who is using an instance must not change the answer, so a stale lease is cleared later, by the
/// holder of the lock ([`clear_stale_lease`]).
pub(crate) fn liveness_answer(ctx: &Ctx, instance_id: &str) -> Liveness {
    match lease_answer(ctx, instance_id) {
        Liveness::Free => activity_answer(ctx, instance_id),
        refusal => refusal,
    }
}

/// The runtime lease's half of the answer.
///
/// The lease is asked first because it is the record that keeps its own error codes — a live game
/// is `ERR_INSTANCE_RUNNING` and a launch with nothing to verify is `ERR_INSTANCE_LAUNCH_INDETERMINATE`
/// — and because those codes are what the UI shows.
///
/// It never clears anything: a stale lease is still a lease until the process that may change the
/// instance holds the lock (see [`clear_stale_lease`]). A lease whose recorded game cannot be
/// looked up is can't-tell, never "gone".
fn lease_answer(ctx: &Ctx, instance_id: &str) -> Liveness {
    let lease = match read(&ctx.paths, instance_id) {
        Ok(Some(lease)) => lease,
        Ok(None) => return Liveness::Free,
        Err(error) => return Liveness::CantTell(error),
    };
    match (lease.state, &lease.identity) {
        (RuntimeState::Running, Some(identity)) => match ctx.process_check(identity) {
            ProcessCheck::Alive => Liveness::Busy(LauncherError::Generic {
                code: "ERR_INSTANCE_RUNNING".into(),
                message: format!(
                    "{} is still running. Close the game before changing this instance.",
                    game_label(ctx, instance_id)
                ),
            }),
            // Provably gone: the lease is stale, and the holder of the lock clears it. Nothing is
            // known about anything else, so the next record is asked.
            ProcessCheck::Gone => Liveness::Free,
            ProcessCheck::CantTell(why) => {
                let guidance = indeterminate_guidance();
                Liveness::CantTell(LauncherError::Generic {
                    code: "ERR_RUNTIME_LEASE_UNREADABLE".into(),
                    message: format!(
                        "A launch recorded a process that could not be checked ({why}), so it is \
                         not possible to tell whether the game is running. {guidance}"
                    ),
                })
            }
        },
        // Recorded as running but with nothing to verify: the same indeterminate case as Starting.
        (RuntimeState::Running, None) | (RuntimeState::Starting, _) => {
            Liveness::CantTell(LauncherError::Generic {
                code: "ERR_INSTANCE_LAUNCH_INDETERMINATE".into(),
                message: indeterminate_message(&game_label(ctx, instance_id)),
            })
        }
    }
}

/// Release a lease whose recorded game is provably gone.
///
/// Only the holder of the instance lock calls this, after taking it: a question about the instance
/// must not write, and two processes asking at once must not both rewrite the same lease.
fn clear_stale_lease(ctx: &Ctx, instance_id: &str) -> LauncherResult<()> {
    let Some(lease) = read(&ctx.paths, instance_id)? else {
        return Ok(());
    };
    match (lease.state, &lease.identity) {
        (RuntimeState::Running, Some(identity))
            if ctx.process_check(identity) == ProcessCheck::Gone =>
        {
            remove_lease(&ctx.paths, instance_id)
        }
        _ => Ok(()),
    }
}

/// The game-activity half of the answer: [`game_activity`] as Busy, can't-tell or free.
fn activity_answer(ctx: &Ctx, instance_id: &str) -> Liveness {
    match game_activity(ctx, instance_id) {
        GameActivity::Idle => Liveness::Free,
        GameActivity::Running => Liveness::Busy(LauncherError::Generic {
            code: "ERR_INSTANCE_RUNNING".into(),
            message: format!(
                "The game is running in '{instance_id}'; close it before changing this instance."
            ),
        }),
        // Nothing proves a game is running, so this is not "busy with a game": it is a launch
        // that has to be resolved by hand, the same answer the lease gives for that state.
        GameActivity::Starting => Liveness::CantTell(LauncherError::Generic {
            code: "ERR_INSTANCE_LAUNCH_INDETERMINATE".into(),
            message: indeterminate_message(&game_label(ctx, instance_id)),
        }),
        GameActivity::CouldNotTell(reason) => Liveness::CantTell(LauncherError::Generic {
            code: "ERR_INSTANCE_LAUNCH_INDETERMINATE".into(),
            message: format!(
                "could not tell whether the game is running in '{instance_id}' ({reason}); \
                 refusing to change this instance."
            ),
        }),
    }
}

/// Permission to change an instance, from one place for every service.
///
/// Holding this proves two things at once: this process has the instance's
/// exclusive writer lock, and (unless the user explicitly overrode it) the
/// instance's game is not running. Services that change an instance take it
/// instead of calling [`check_idle`] and `LockManager::acquire` themselves;
/// functions they call while it is held take `&InstanceGuard` rather than
/// taking the lock again (it is not re-entrant).
///
/// The game check comes *before* the wait for the lock. A running game holds no
/// lock — the lock covers only the mutation or the launch through spawn — so
/// asking first turns a 30-second timeout into an immediate, named refusal.
/// The check is repeated after the lock is taken, because a launch that was
/// already in flight can have published its lease while this guard waited.
///
/// The decision behind it is [`may_mutate`]; these functions keep the
/// guard-or-error shape and the error codes the UI matches on.
#[derive(Debug)]
pub struct InstanceGuard {
    instance_id: String,
    locks_root: PathBuf,
    lock: Box<LockGuard>,
    allow_while_running: bool,
    /// What settling the instance's interrupted changes did when this guard was taken.
    settled: Box<crate::staged_apply::SettledRecords>,
}

impl InstanceGuard {
    /// Take the instance lock and make sure no game is using the instance.
    ///
    /// Blocks while another Agora operation holds the lock (the default
    /// timeout). Use [`Self::for_mutation_async`] from async code.
    pub fn for_mutation(ctx: &Ctx, instance_id: &str, operation: &str) -> LauncherResult<Self> {
        may_mutate(ctx, instance_id, operation).into_result()
    }

    /// The explicit user override for the running-game check: take the lock and
    /// allow the change while a game is running. The lock itself is never
    /// skipped, so two Agora operations still never change one instance at once.
    pub fn for_mutation_while_running(
        ctx: &Ctx,
        instance_id: &str,
        operation: &str,
    ) -> LauncherResult<Self> {
        may_mutate_while_running(ctx, instance_id, operation).into_result()
    }

    /// Async counterpart of [`Self::for_mutation`]. The wait for a contested
    /// lock yields to the runtime instead of blocking a worker thread.
    pub async fn for_mutation_async(
        ctx: &Ctx,
        instance_id: &str,
        operation: &str,
    ) -> LauncherResult<Self> {
        Self::take_async(ctx, instance_id, operation, false)
            .await
            .into_result()
    }

    /// Async counterpart of [`Self::for_mutation_while_running`].
    pub async fn for_mutation_while_running_async(
        ctx: &Ctx,
        instance_id: &str,
        operation: &str,
    ) -> LauncherResult<Self> {
        Self::take_async(ctx, instance_id, operation, true)
            .await
            .into_result()
    }

    /// The same decision as [`may_mutate`] with the lock wait awaited instead of blocking:
    /// [`liveness_answer`] and [`refusal`] are shared, only the wait differs.
    async fn take_async(
        ctx: &Ctx,
        instance_id: &str,
        operation: &str,
        allow_while_running: bool,
    ) -> MayMutate {
        if !allow_while_running {
            if let Some(refusal) = refusal(liveness_answer(ctx, instance_id)) {
                return refusal;
            }
        }
        let lock = match ctx
            .lock_manager
            .acquire_async_typed(LockResource::Instance(instance_id.to_string()), operation)
            .await
        {
            Ok(lock) => lock,
            Err(LockRefusal::Held(error)) => {
                return MayMutate::Busy {
                    cause: BusyCause::Lock,
                    error,
                }
            }
            Err(LockRefusal::Unavailable(error)) => return MayMutate::CantTell { error },
        };
        // Held, so this process is the one that may write (see [`decide`]).
        if let Some(refusal) = check_holding(ctx, instance_id, &lock, allow_while_running) {
            return refusal;
        }
        admit(ctx, instance_id, lock, allow_while_running)
    }

    /// Whether the user explicitly allowed this change while the game runs. Services
    /// that have their own running-session check use this to skip it as well.
    pub fn allows_running(&self) -> bool {
        self.allow_while_running
    }

    /// What settling an interrupted content conversion kept aside when this guard was taken (the
    /// conversion that takes it reports these with its own result).
    pub fn settled_conversion(&self) -> &[crate::content_store::convert::ConvertSkip] {
        match &self.settled.conversion {
            Some(skipped) => skipped,
            None => &[],
        }
    }

    /// What settling the instance's interrupted changes did when this guard was taken (startup
    /// reports it).
    pub(crate) fn settled(&self) -> &crate::staged_apply::SettledRecords {
        &self.settled
    }

    /// The instance this guard authorises changes to.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// The underlying lock path, for callers that pass it on.
    pub fn lock(&self) -> &LockGuard {
        &self.lock
    }

    /// The locks root under which this guard's lock was taken.
    pub(crate) fn locks_root(&self) -> &std::path::Path {
        &self.locks_root
    }
}

fn instance_game_and_store(
    ctx: &Ctx,
    instance_id: &str,
) -> Result<Option<(agora_game_api::GameId, agora_game_api::StoreId)>, String> {
    // The manifest is the instance's own record and needs no database row. It names the game and
    // store the user-files journal is keyed by.
    match crate::game_instance::get_manifest(ctx, instance_id) {
        Ok(manifest) => crate::game_instance::session_store(ctx, &manifest)
            .map(|store| store.map(|store| (manifest.game, store)))
            .map_err(|error| error.to_string()),
        Err(crate::game_instance::InstanceError::NotFound(_)) => Ok(None),
        Err(error) => {
            // A Minecraft manifest is not a generic instance manifest: it has no generic `base`
            // and therefore no user-files journal keyed by a store. That is "no journal", not an
            // unreadable record. A generic manifest whose base is present but damaged still
            // fails closed.
            let manifest_path = ctx
                .paths
                .instance_manifest(instance_id)
                .map_err(|e| e.to_string())?;
            let Ok(bytes) = std::fs::read(&manifest_path) else {
                return Err(error.to_string());
            };
            let value: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let game_is_minecraft = value
                .get("game")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|game| game == "minecraft");
            match value.get("base") {
                None | Some(serde_json::Value::Null) if game_is_minecraft => Ok(None),
                _ => Err(error.to_string()),
            }
        }
    }
}

fn ledger_session_running(ctx: &Ctx, instance_id: &str) -> Result<bool, String> {
    let conn = ctx
        .db()
        .map_err(|error| format!("the session store could not be read: {error}"))?;
    let open = crate::session_ledger::open_sessions_for_instance(&conn, instance_id)
        .map_err(|error| format!("the session store could not be read: {error}"))?;
    if open.is_empty() {
        return Ok(false);
    }
    for session in &open {
        if ledger_entry_running(ctx, session)? {
            return Ok(true);
        }
    }
    // A gone owner says nothing about the game. With a runtime record that cannot prove the game
    // gone, the session may still be running (a delegated launch keeps no process identity).
    Ok(game_has_record(&ctx.paths, instance_id) && !game_is_provably_gone(&ctx.paths, instance_id))
}

fn ledger_entry_running(
    ctx: &Ctx,
    session: &crate::session_ledger::OpenSession,
) -> Result<bool, String> {
    if let Some(process) = &session.game_process {
        return match ctx.process_check(process) {
            ProcessCheck::Alive => Ok(true),
            ProcessCheck::Gone => Ok(false),
            ProcessCheck::CantTell(why) => Err(why),
        };
    }
    Ok(session
        .owner_pid
        .zip(session.owner_start)
        .is_some_and(|(pid, started)| crate::session_ledger::Owner::is_alive(pid, started as u64)))
}

/// Every instance whose game may still be using its saves: a live user-files journal, an open
/// ledger session, or a runtime lease that cannot be shown to be over. Journals and leases can
/// precede a ledger entry, or remain when the entry could not be written.
pub(crate) fn active_save_instances(ctx: &Ctx) -> Result<Vec<String>, String> {
    use crate::session_ledger;
    use std::collections::BTreeSet;

    let journals =
        crate::game_user_files::list_statuses(ctx, None).map_err(|error| error.to_string())?;
    let mut instances: BTreeSet<String> = journals
        .into_iter()
        .filter(|(_, _, status)| status.running)
        .map(|(_, _, status)| status.instance)
        .collect();
    let conn = ctx.db().map_err(|error| error.to_string())?;
    for session in session_ledger::open_sessions(&conn).map_err(|error| error.to_string())? {
        // A session whose records cannot be read may still be running: it is kept.
        if !matches!(ledger_entry_running(ctx, &session), Ok(false)) {
            instances.insert(session.instance_id);
        }
    }
    let locks = match fs::read_dir(ctx.paths.locks_root()) {
        Ok(locks) => locks,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(instances.into_iter().collect())
        }
        Err(error) => return Err(error.to_string()),
    };
    for entry in locks {
        let name = entry.map_err(|error| error.to_string())?.file_name();
        let Some(id) = name.to_str().and_then(|name| {
            name.strip_prefix("instance-")?
                .strip_suffix(".runtime.json")
        }) else {
            continue;
        };
        if !matches!(lease_answer(ctx, id), Liveness::Free) {
            instances.insert(id.to_owned());
        }
    }
    Ok(instances.into_iter().collect())
}

/// Another instance of `game` with a live session, other than `instance_id`: its id and name, or
/// `None` when every other instance of that game is provably idle.
///
/// Instances of one game share its save folder and its per-user files (the swap journals are kept
/// per game and store), so two copies running at once can overwrite each other's. A session whose
/// liveness cannot be told counts as live: nothing proves the game is over.
pub(crate) fn another_live_instance(
    ctx: &Ctx,
    instance_id: &str,
    game: &agora_game_api::GameId,
) -> Result<Option<(String, String)>, String> {
    let conn = ctx.db().map_err(|error| error.to_string())?;
    let peers = crate::db::game_instance_peers(&conn, game.as_str(), instance_id)
        .map_err(|error| error.to_string())?;
    for (id, name) in peers {
        match liveness_answer(ctx, &id) {
            Liveness::Free => continue,
            Liveness::Busy(_) => return Ok(Some((id, name))),
            Liveness::CantTell(error) => {
                return Err(format!(
                    "could not tell whether {game} is still running as {name} ({error})"
                ))
            }
        }
    }
    Ok(None)
}

/// Serialize same-game launch admission and shared-save restores across Agora processes.
/// Take before an instance lock. Release once the launch is visible in the liveness records.
pub fn lock_game_activity(
    ctx: &Ctx,
    game: &agora_game_api::GameId,
    operation: &str,
) -> LauncherResult<LockGuard> {
    ctx.lock_manager
        .acquire(LockResource::GameActivity(game.clone()), operation)
}

/// The live session, other than `instance_id`, that saves into `folder`; `None` when every other
/// live session of the same game is known to save elsewhere.
///
/// Instances of one game normally share one physical save folder, so another instance of that game
/// writing there is enough to ruin a restore into it. Another game's instances keep their saves
/// elsewhere and are ignored. A session of this game whose folder cannot be resolved may be using
/// it, which is an error and never permission, and so is a session whose game cannot be read.
pub(crate) fn session_using_folder(
    ctx: &Ctx,
    instance_id: &str,
    game: &agora_game_api::GameId,
    folder: &std::path::Path,
) -> Result<Option<String>, String> {
    use crate::game_user_files::{paths_eq_exact, resolved_destination};

    let folder = resolved_destination(folder, "save folder").map_err(|error| error.to_string())?;
    for other in active_save_instances(ctx)? {
        if other == instance_id {
            continue;
        }
        match crate::game_instance::game_of(ctx, &other)? {
            Some(other_game) if &other_game != game => continue,
            Some(_) => {}
            None => {
                return Err(format!(
                    "could not tell which game '{other}' runs, so it cannot be ruled out as a \
                     user of {}",
                    folder.display()
                ))
            }
        }
        match save_folder_of(ctx, &other) {
            Ok(Some(path)) => {
                let path = resolved_destination(&path, "live save folder")
                    .map_err(|error| error.to_string())?;
                if paths_eq_exact(&path, &folder) {
                    return Ok(Some(other));
                }
            }
            Ok(None) => continue,
            Err(error) => {
                return Err(format!(
                    "could not tell which save folder '{other}' uses ({error})"
                ))
            }
        }
    }
    Ok(None)
}

/// The save folder another instance's game uses now, by the same rule a restore resolves its own
/// with. `None` when its game declares no save location for its store.
fn save_folder_of(
    ctx: &Ctx,
    instance_id: &str,
) -> Result<Option<PathBuf>, crate::game_saves::SavesError> {
    use crate::game_saves::SavesError;

    let Some(game) = crate::game_instance::game_of(ctx, instance_id).map_err(SavesError::Other)?
    else {
        return Err(SavesError::Other(format!(
            "instance '{instance_id}' is not in the instance table"
        )));
    };
    let definition = ctx
        .games
        .game(&game)
        .ok_or_else(|| SavesError::Other(format!("Agora has no game definition for '{game}'")))?;
    match crate::game_saves::in_use_folder(ctx, instance_id, definition) {
        Err(SavesError::NoSaveLocation { .. }) => Ok(None),
        resolved => resolved.map(Some),
    }
}

/// Stop the game running an instance, from any process.
///
/// A session this process launched is stopped through the session it tracks. Otherwise the game
/// is found through the runtime lease the launch published, which carries its OS identity, and is
/// stopped through [`ProcessSessionManager::terminate`](crate::process_session_manager::ProcessSessionManager::terminate)
/// with the same pid and identity checks: a pid that now belongs to another program is never
/// killed. A launch that recorded no identity (one that never finished starting, or the official
/// launcher's, which Agora does not track) cannot be stopped here. Returns the stopped pid.
pub fn stop_game(ctx: &Ctx, instance_id: &str) -> LauncherResult<u32> {
    let sessions = &ctx.process_session_manager;
    if let Some(session) = sessions
        .list()
        .into_iter()
        .find(|session| session.instance_id == instance_id)
    {
        sessions.terminate_with(session.session_id, session.pid, &*ctx.process_view())?;
        return Ok(session.pid);
    }
    let not_running = || LauncherError::Generic {
        code: "ERR_GAME_NOT_RUNNING".into(),
        message: "Agora has no record of a running game for this instance.".to_string(),
    };
    let lease = read(&ctx.paths, instance_id)?.ok_or_else(not_running)?;
    let identity = match (lease.state, lease.identity) {
        (RuntimeState::Running, Some(identity)) => identity,
        (RuntimeState::Running, None) | (RuntimeState::Starting, _) => {
            return Err(LauncherError::Generic {
                code: "ERR_GAME_IDENTITY_UNKNOWN".into(),
                message: "A launch was recorded without the game's process identity, so Agora \
                          cannot safely tell which process to stop. Close the game yourself, then \
                          clear the launch state."
                    .to_string(),
            })
        }
    };
    let pid = identity.pid;
    let session_id = uuid::Uuid::new_v4().as_u64_pair().0;
    sessions.register(crate::process_session_manager::ProcessSession {
        instance_id: instance_id.to_string(),
        session_id,
        pid,
        process_identity: identity,
        snapshot_id: String::new(),
        start_time: std::time::SystemTime::now(),
        attached: false,
        user_cancelled: false,
    })?;
    let result = sessions.terminate_with(session_id, pid, &*ctx.process_view());
    // The session existed only to run the checks; nothing in this process waits on its exit.
    sessions.remove(session_id);
    sessions.take_user_stop(session_id);
    result.map(|()| pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_test_state(ctx: &Ctx) {
        crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    }

    fn paths() -> (AppPaths, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::from_root(tmp.path().to_path_buf());
        fs::create_dir_all(paths.locks_root()).unwrap();
        (paths, tmp)
    }

    /// A context whose registry defines one game under a display name of its own, and whose
    /// identity table says `instance` belongs to it.
    fn ctx_with_an_instance_of(
        instance: &str,
        game_id: &str,
        name: &str,
    ) -> (tempfile::TempDir, Ctx) {
        struct NoServices;
        impl crate::game_hooks::CompiledServices for NoServices {}
        struct Named(agora_game_api::PackageDefinition);
        impl agora_game_api::GamePackage for Named {
            fn definition(&self) -> &agora_game_api::PackageDefinition {
                &self.0
            }
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let ctx = Ctx::for_testing(tmp.path().to_path_buf());
        init_test_state(&ctx);
        let mut definition = crate::game_registry::test_support::package(game_id)
            .definition()
            .clone();
        definition.games[0].name = name.to_string();
        let mut builder = crate::game_registry::GameRegistry::builder();
        builder
            .add_compiled(
                "test",
                std::sync::Arc::new(Named(definition)),
                std::sync::Arc::new(NoServices),
            )
            .unwrap();
        let ctx = ctx.with_games(std::sync::Arc::new(builder.build()));
        ctx.db()
            .unwrap()
            .execute(
                "INSERT INTO instances (instance_id, game, name, created_at)
                 VALUES (?1, ?2, ?1, datetime('now'))",
                rusqlite::params![instance, game_id],
            )
            .unwrap();
        (tmp, ctx)
    }

    /// A killed launch is reported to a player of any game, so it must not name Minecraft when the
    /// instance is not one (B6): the instance's own game is what the definition calls it.
    #[test]
    fn an_unverified_launch_names_the_instance_own_game_not_minecraft() {
        let (_tmp, ctx) = ctx_with_an_instance_of("skyrim", "skyrim-se", "Skyrim Special Edition");
        publish_starting(&ctx.paths, "skyrim").unwrap();

        let refusal = InstanceGuard::for_mutation(&ctx, "skyrim", "test").unwrap_err();
        assert_eq!(refusal.code(), "ERR_INSTANCE_LAUNCH_INDETERMINATE");
        assert!(
            refusal.to_string().contains("Skyrim Special Edition"),
            "the refusal must name the instance's own game: {refusal}"
        );
        assert!(
            !refusal.to_string().contains("Minecraft"),
            "a Skyrim instance must not be told Minecraft is running: {refusal}"
        );
    }

    /// The same refusals reach the desktop app, which has no command line and does not name
    /// instances by id. Core says what happened; each frontend says how to fix it in its own terms
    /// (a button there, `agora instance clear-launch` in the CLI, which knows the id it was given).
    #[test]
    fn a_launch_refusal_carries_no_command_and_no_instance_id() {
        let (_tmp, ctx) =
            ctx_with_an_instance_of("skyrim-se-1", "skyrim-se", "Skyrim Special Edition");
        publish_starting(&ctx.paths, "skyrim-se-1").unwrap();

        let refusal = InstanceGuard::for_mutation(&ctx, "skyrim-se-1", "test").unwrap_err();
        let message = refusal.to_string();
        assert!(
            !message.contains("agora "),
            "no command line belongs in a message both frontends show: {message}"
        );
        assert!(
            !message.contains("skyrim-se-1"),
            "the desktop does not name instances by id: {message}"
        );
    }

    #[test]
    fn no_lease_means_idle() {
        let (paths, _tmp) = paths();
        check_idle(&paths, "demo", "the game").unwrap();
    }

    #[test]
    fn a_live_game_blocks_mutation() {
        let (paths, _tmp) = paths();
        // This test process is a live process with a verifiable identity.
        let identity = process_identity::capture(std::process::id()).unwrap();
        let generation = publish_starting(&paths, "demo").unwrap();
        publish_running(&paths, "demo", &generation, identity).unwrap();

        let error = check_idle(&paths, "demo", "the game").unwrap_err();
        assert!(format!("{error:?}").contains("ERR_INSTANCE_RUNNING"));
        clear(&paths, "demo", Some(&generation)).unwrap();
        clear(&paths, "demo", None).unwrap();
        assert!(read(&paths, "demo").unwrap().is_some());
    }

    #[test]
    fn an_unverified_running_lease_needs_a_liveness_or_child_exit_witness() {
        let (paths, _tmp) = paths();
        let generation = publish_starting(&paths, "demo").unwrap();
        let identity = ProcessIdentity {
            pid: 1234,
            start_time: 0,
            expected_exe: None,
            job: None,
        };
        publish_running(&paths, "demo", &generation, identity).unwrap();
        clear(&paths, "demo", Some(&generation)).unwrap();
        clear_after_child_exit(&paths, "demo", &generation, 4321).unwrap();
        assert!(read(&paths, "demo").unwrap().is_some());
        clear_after_child_exit(&paths, "demo", &generation, 1234).unwrap();
        assert!(read(&paths, "demo").unwrap().is_none());
    }

    /// The launcher dying does not prove the game did, so a half-published
    /// launch must not silently become "idle".
    #[test]
    fn an_unfinished_launch_is_indeterminate_not_idle() {
        let (paths, _tmp) = paths();
        publish_starting(&paths, "demo").unwrap();
        let error = check_idle(&paths, "demo", "the game").unwrap_err();
        assert!(format!("{error:?}").contains("ERR_INSTANCE_LAUNCH_INDETERMINATE"));

        // ...and it clears only when something explicitly says so.
        clear(&paths, "demo", None).unwrap();
        check_idle(&paths, "demo", "the game").unwrap();
    }

    #[test]
    fn a_stale_generation_cannot_release_a_newer_launch() {
        let (paths, _tmp) = paths();
        let old = publish_starting(&paths, "demo").unwrap();
        let new = publish_starting(&paths, "demo").unwrap();
        clear(&paths, "demo", Some(&old)).unwrap();
        assert!(
            read(&paths, "demo").unwrap().is_some(),
            "the newer lease was released by a stale generation"
        );
        clear(&paths, "demo", Some(&new)).unwrap();
        assert!(read(&paths, "demo").unwrap().is_none());
    }

    #[test]
    fn an_unreadable_lease_is_not_treated_as_idle() {
        let (paths, _tmp) = paths();
        let path = lease_path(&paths, "demo").unwrap();
        fs::write(&path, b"{ this is not a lease").unwrap();
        assert!(check_idle(&paths, "demo", "the game").is_err());
    }

    /// A lease record that cannot be read at all (a directory at its path, a permission denial or
    /// a sharing violation) must be can't-tell, never a missing lease that reads as idle.
    #[test]
    fn an_io_failure_reading_a_lease_is_not_idle() {
        let (paths, _tmp) = paths();
        let path = lease_path(&paths, "demo").unwrap();
        fs::create_dir(&path).unwrap();

        let error = read(&paths, "demo").unwrap_err();
        assert_eq!(error.code(), "ERR_RUNTIME_LEASE_UNREADABLE");
        assert!(
            error.to_string().contains("try again"),
            "a transient read failure must give a retryable message: {error}"
        );
        let idle = check_idle(&paths, "demo", "the game").unwrap_err();
        assert_eq!(idle.code(), "ERR_RUNTIME_LEASE_UNREADABLE");
        assert!(game_has_record(&paths, "demo"));
        assert!(!game_is_provably_gone(&paths, "demo"));
    }

    #[test]
    fn a_running_game_refuses_the_guard_at_once() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ctx = Ctx::for_testing(tmp.path().to_path_buf());
        init_test_state(&ctx);
        let identity = process_identity::capture(std::process::id()).unwrap();
        let generation = publish_starting(&ctx.paths, "demo").unwrap();
        publish_running(&ctx.paths, "demo", &generation, identity).unwrap();

        let error = InstanceGuard::for_mutation(&ctx, "demo", "test").unwrap_err();
        assert_eq!(error.code(), "ERR_INSTANCE_RUNNING");
    }

    // ------------------------------------------------------------------
    // MayMutate: one typed answer (MASTER_SPEC §32.13)
    // ------------------------------------------------------------------

    fn guard_ctx() -> (Ctx, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let ctx = Ctx::for_testing(tmp.path().to_path_buf());
        init_test_state(&ctx);
        (ctx, tmp)
    }

    /// Write a generic instance manifest whose base names `store`, so the instance has a
    /// user-files journal keyed by it. The id and name are invented; no real user data is used.
    fn write_generic_instance(ctx: &Ctx, id: &str, game: &str, store: &str) {
        let game_id = agora_game_api::GameId::new(game).unwrap();
        let manifest = crate::game_instance::GameInstanceManifest {
            manifest_version: 1,
            game: game_id.clone(),
            instance_id: id.to_string(),
            name: "Demo".to_string(),
            runtime_identity: None,
            runtime_source: None,
            base: agora_game_api::BaseReference::Pinned {
                id: "base-1".to_string(),
                runtime: agora_game_api::RuntimeIdentity {
                    game: game_id,
                    store: agora_game_api::StoreId::new(store).unwrap(),
                    version: "1.0".to_string(),
                    build: None,
                },
                mode: agora_game_api::BaseMode::Linked,
            },
            frameworks: Vec::new(),
            layers: agora_game_api::LayerStack::default(),
            deployment: None,
            saves: crate::game_instance::SavesChoice::Shared,
            save_scope: None,
            imported_from: None,
        };
        let dir = ctx.paths.instance_dir(id).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("instance_manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn an_idle_instance_may_mutate() {
        let (ctx, _tmp) = guard_ctx();
        match may_mutate(&ctx, "demo", "test") {
            MayMutate::Yes(guard) => assert_eq!(guard.instance_id(), "demo"),
            other => panic!("an idle instance must be allowed: {other:?}"),
        }
    }

    /// A held lock is Busy, not a grant and not can't-tell: the change has to wait, and the
    /// existing `ERR_LOCK_TIMEOUT` answer is what the caller and the UI still see.
    #[test]
    fn a_held_instance_lock_is_busy() {
        let (ctx, _tmp) = guard_ctx();
        let holder = crate::lock_manager::LockManager::new(ctx.paths.locks_root().to_path_buf());
        let _held = holder
            .acquire(LockResource::Instance("demo".into()), "holder")
            .unwrap();

        match may_mutate_within(&ctx, "demo", "test", std::time::Duration::from_millis(150)) {
            MayMutate::Busy { cause, error } => {
                assert_eq!(cause, BusyCause::Lock);
                assert_eq!(error.code(), "ERR_LOCK_TIMEOUT");
            }
            other => panic!("a held lock must be busy: {other:?}"),
        }
    }

    /// A lock that cannot be taken for a reason other than "someone holds it" is can't-tell: it
    /// is unknown whether another operation holds it, so a change may not proceed — and it must
    /// not be reported as busy, which would say a holder exists.
    #[test]
    fn a_lock_that_cannot_be_taken_is_cant_tell() {
        let (ctx, _tmp) = guard_ctx();
        // The lock file's place is a directory, so opening the lock file fails with an I/O error.
        let lock_path = ctx.paths.instance_lock("demo").unwrap();
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        fs::create_dir(&lock_path).unwrap();

        let refusal = match may_mutate(&ctx, "demo", "test") {
            MayMutate::CantTell { error } => error,
            other => panic!("a lock that cannot be taken must be can't-tell: {other:?}"),
        };
        assert_eq!(refusal.code(), "ERR_LOCK_IO");
        // The legacy wrapper keeps the code the UI matches on.
        let error = InstanceGuard::for_mutation(&ctx, "demo", "test").unwrap_err();
        assert_eq!(error.code(), "ERR_LOCK_IO");
    }

    /// A live game is Busy(Game), and the code the callers translate is unchanged.
    #[test]
    fn a_live_lease_is_busy_for_the_game() {
        let (ctx, _tmp) = guard_ctx();
        let identity = process_identity::capture(std::process::id()).unwrap();
        let generation = publish_starting(&ctx.paths, "demo").unwrap();
        publish_running(&ctx.paths, "demo", &generation, identity).unwrap();

        match may_mutate(&ctx, "demo", "test") {
            MayMutate::Busy { cause, error } => {
                assert_eq!(cause, BusyCause::Game);
                assert_eq!(error.code(), "ERR_INSTANCE_RUNNING");
            }
            other => panic!("a live game must be busy: {other:?}"),
        }
    }

    /// A launch that recorded nothing to verify is can't-tell, not "idle" and not "running".
    #[test]
    fn an_indeterminate_launch_is_cant_tell() {
        let (ctx, _tmp) = guard_ctx();
        publish_starting(&ctx.paths, "demo").unwrap();

        match may_mutate(&ctx, "demo", "test") {
            MayMutate::CantTell { error } => {
                assert_eq!(error.code(), "ERR_INSTANCE_LAUNCH_INDETERMINATE")
            }
            other => panic!("an unfinished launch must be can't-tell: {other:?}"),
        }
    }

    /// A launch that never finished starting is not a game the player can close: the refusal has to
    /// carry the `ERR_INSTANCE_LAUNCH_INDETERMINATE` guidance instead.
    #[test]
    fn a_launch_that_never_finished_starting_gets_the_indeterminate_guidance() {
        let (ctx, _tmp) = guard_ctx();
        publish_starting(&ctx.paths, "demo").unwrap();

        let refusal = ensure_game_not_running(&ctx, "demo", "take a snapshot").unwrap_err();
        assert!(
            refusal.contains("clear the launch state"),
            "an unfinished launch gets the indeterminate guidance: {refusal}"
        );
        assert!(
            !refusal.contains("agora "),
            "the desktop app shows this too, so it names no command: {refusal}"
        );
        assert!(
            refusal.contains("Close the game if it is open"),
            "there may be a game to close, so say so: {refusal}"
        );
        assert!(
            refusal.contains("take a snapshot"),
            "the refusal still names the action: {refusal}"
        );
    }

    /// A verified live game keeps the instruction a player can follow: close it.
    #[test]
    fn a_verified_live_game_is_refused_with_close_the_game() {
        let (ctx, _tmp) = guard_ctx();
        let identity = process_identity::capture(std::process::id()).unwrap();
        let generation = publish_starting(&ctx.paths, "demo").unwrap();
        publish_running(&ctx.paths, "demo", &generation, identity).unwrap();

        let refusal = ensure_game_not_running(&ctx, "demo", "take a snapshot").unwrap_err();
        assert!(
            refusal.contains("close the game"),
            "a live game gets the instruction it can follow: {refusal}"
        );
        assert!(
            !refusal.contains("clear the launch state"),
            "a live game does not need the launch-state guidance: {refusal}"
        );
    }

    /// Write the instance's user-files journal: the processes the session recorded, and the launcher
    /// that swapped the files in when there is one. `running_from` does not exist, so the process
    /// scan has nothing to look at and the recorded identities decide.
    fn write_session_journal(
        ctx: &Ctx,
        processes: Vec<ProcessIdentity>,
        starting_launcher: Option<ProcessIdentity>,
    ) {
        let journal = ctx.paths.user_files_journal_path("skyrim-se", "steam");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let mut record = crate::game_user_files::with_new_envelope(
            serde_json::json!({
                "game": "skyrim-se",
                "store": "steam",
                "instance_id": "demo",
                "created_at": "2026-01-01T00:00:00Z",
                "running_from": ctx.paths.instance_dir("demo").unwrap().join("no-such-folder"),
                "processes": processes,
                "files": [],
            }),
            &agora_game_api::GameId::new("skyrim-se").unwrap(),
            &agora_game_api::StoreId::steam(),
            crate::game_user_files::SessionState::Swapped,
        )
        .unwrap();
        if let Some(launcher) = starting_launcher {
            record["starting_launcher"] = serde_json::to_value(launcher).unwrap();
        }
        std::fs::write(&journal, serde_json::to_vec(&record).unwrap()).unwrap();
    }

    /// A journal whose only live process is the launcher that has not recorded its game yet: the
    /// launch holds the session, but nothing proves a game is running.
    #[test]
    fn a_journal_with_only_a_live_starting_launcher_is_not_a_running_game() {
        let (ctx, _tmp) = guard_ctx();
        write_generic_instance(&ctx, "demo", "skyrim-se", "steam");
        let launcher = process_identity::capture(std::process::id()).unwrap();
        write_session_journal(&ctx, Vec::new(), Some(launcher));

        let refusal = ensure_game_not_running(&ctx, "demo", "take a snapshot").unwrap_err();
        assert!(
            refusal.contains("clear the launch state"),
            "an unfinished launch gets the indeterminate guidance: {refusal}"
        );
        assert!(
            !refusal.contains("agora "),
            "the desktop app shows this too, so it names no command: {refusal}"
        );
        assert!(
            refusal.contains("Close the game if it is open"),
            "there may be a game to close, so say so: {refusal}"
        );
    }

    /// A journal with the game's own live process is a verified live game, not a starting one.
    #[test]
    fn a_journal_with_a_live_game_process_is_a_running_game() {
        let (ctx, _tmp) = guard_ctx();
        write_generic_instance(&ctx, "demo", "skyrim-se", "steam");
        let game = process_identity::capture(std::process::id()).unwrap();
        write_session_journal(&ctx, vec![game], None);

        let refusal = ensure_game_not_running(&ctx, "demo", "take a snapshot").unwrap_err();
        assert!(
            refusal.contains("close the game"),
            "a live game gets the instruction it can follow: {refusal}"
        );
        assert!(
            !refusal.contains("clear the launch state"),
            "a live game does not need the launch-state guidance: {refusal}"
        );
    }

    /// A lease record that cannot be read is can't-tell, never a grant.
    #[test]
    fn an_unreadable_lease_is_cant_tell() {
        let (ctx, _tmp) = guard_ctx();
        let path = lease_path(&ctx.paths, "demo").unwrap();
        fs::create_dir_all(&path).unwrap();

        let refusal = match may_mutate(&ctx, "demo", "test") {
            MayMutate::CantTell { error } => error,
            other => panic!("an unreadable lease must be can't-tell: {other:?}"),
        };
        assert_eq!(refusal.code(), "ERR_RUNTIME_LEASE_UNREADABLE");
        // One decision: the existing guard function refuses with the same error, not its own.
        let error = InstanceGuard::for_mutation(&ctx, "demo", "test").unwrap_err();
        assert_eq!(error.code(), refusal.code());
    }

    /// An unreadable user-files journal is a record that answers the question, so it is
    /// can't-tell, not "no session".
    #[test]
    fn an_unreadable_user_files_journal_is_cant_tell() {
        let (ctx, _tmp) = guard_ctx();
        write_generic_instance(&ctx, "demo", "skyrim-se", "steam");
        let journal = ctx.paths.user_files_journal_path("skyrim-se", "steam");
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        // A parse failure must not read as "no session": that is the class of bug this closes.
        fs::write(&journal, b"{ this is not a journal").unwrap();

        match may_mutate(&ctx, "demo", "test") {
            MayMutate::CantTell { error } => assert!(
                error.to_string().contains("journal"),
                "the refusal must name the unreadable record: {error}"
            ),
            other => panic!("an unreadable journal must be can't-tell: {other:?}"),
        }
    }

    #[test]
    fn the_running_game_override_still_takes_the_lock() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ctx = Ctx::for_testing(tmp.path().to_path_buf());
        init_test_state(&ctx);
        let identity = process_identity::capture(std::process::id()).unwrap();
        let generation = publish_starting(&ctx.paths, "demo").unwrap();
        publish_running(&ctx.paths, "demo", &generation, identity).unwrap();

        let guard = InstanceGuard::for_mutation_while_running(&ctx, "demo", "test").unwrap();
        assert_eq!(guard.instance_id(), "demo");
        // Another operation still cannot take the same lock, override or not.
        let other = crate::lock_manager::LockManager::new(ctx.paths.locks_root().to_path_buf());
        assert!(other
            .acquire_with_timeout(
                LockResource::Instance("demo".into()),
                "other",
                std::time::Duration::ZERO,
                None,
            )
            .is_err());
    }

    #[test]
    fn an_idle_instance_yields_the_guard_and_blocks_a_second_writer() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ctx = Ctx::for_testing(tmp.path().to_path_buf());
        init_test_state(&ctx);
        let guard = InstanceGuard::for_mutation(&ctx, "demo", "first").unwrap();
        let other = crate::lock_manager::LockManager::new(ctx.paths.locks_root().to_path_buf());
        assert!(other
            .acquire_with_timeout(
                LockResource::Instance("demo".into()),
                "second",
                std::time::Duration::ZERO,
                None,
            )
            .is_err());
        drop(guard);
        InstanceGuard::for_mutation(&ctx, "demo", "third").unwrap();
    }

    /// The async form must wait with the runtime, not block its only thread.
    #[test]
    fn an_async_guard_does_not_block_a_current_thread_runtime() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ctx = Ctx::for_testing(tmp.path().to_path_buf());
        init_test_state(&ctx);
        let holder = crate::lock_manager::LockManager::new(ctx.paths.locks_root().to_path_buf());
        let _held = holder
            .acquire(LockResource::Instance("demo".into()), "holder")
            .unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // If the guard blocked the thread instead of awaiting, the timer
            // could not fire and this test would hang instead of failing.
            let waited = tokio::time::timeout(
                std::time::Duration::from_millis(100),
                InstanceGuard::for_mutation_async(&ctx, "demo", "waiter"),
            )
            .await;
            assert!(waited.is_err(), "the async guard should have yielded");
            drop(_held);
            InstanceGuard::for_mutation_async(&ctx, "demo", "after")
                .await
                .unwrap();
        });
    }

    #[test]
    fn only_a_stale_running_lease_proves_the_game_is_gone() {
        let (paths, _tmp) = paths();
        assert!(
            !game_is_provably_gone(&paths, "demo"),
            "no lease is not proof"
        );

        let identity = process_identity::capture(std::process::id()).unwrap();
        let generation = publish_starting(&paths, "demo").unwrap();
        publish_running(&paths, "demo", &generation, identity.clone()).unwrap();
        assert!(
            !game_is_provably_gone(&paths, "demo"),
            "a live game is not gone"
        );

        let stale = crate::process_identity::ProcessIdentity {
            pid: u32::MAX - 2,
            ..identity
        };
        publish_running(&paths, "demo", &generation, stale).unwrap();
        assert!(game_is_provably_gone(&paths, "demo"));

        publish_starting(&paths, "demo").unwrap();
        assert!(
            !game_is_provably_gone(&paths, "demo"),
            "an unfinished launch is not proof"
        );
    }

    fn stop_ctx() -> (Ctx, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let ctx = crate::ctx::CoreContext::for_testing(tmp.path().to_path_buf());
        fs::create_dir_all(ctx.paths.locks_root()).unwrap();
        (ctx, tmp)
    }

    #[test]
    fn stopping_an_instance_with_no_launch_record_is_an_error() {
        let (ctx, _tmp) = stop_ctx();
        let error = stop_game(&ctx, "demo").unwrap_err();
        assert_eq!(error.code(), "ERR_GAME_NOT_RUNNING");
    }

    #[test]
    fn a_launch_without_an_identity_is_never_guessed_at() {
        let (ctx, _tmp) = stop_ctx();
        publish_starting(&ctx.paths, "demo").unwrap();
        let error = stop_game(&ctx, "demo").unwrap_err();
        assert_eq!(error.code(), "ERR_GAME_IDENTITY_UNKNOWN");
        assert!(ctx.process_session_manager.list().is_empty());
    }

    #[test]
    fn a_recorded_game_that_is_gone_is_reported_stale_and_nothing_is_kept() {
        let (ctx, _tmp) = stop_ctx();
        let me = process_identity::capture_self().expect("identity of this test process");
        let gone = ProcessIdentity {
            pid: u32::MAX - 2,
            ..me
        };
        let generation = publish_starting(&ctx.paths, "demo").unwrap();
        publish_running(&ctx.paths, "demo", &generation, gone).unwrap();
        let error = stop_game(&ctx, "demo").unwrap_err();
        assert!(
            matches!(error, LauncherError::ProcessStale { .. }),
            "{error:?}"
        );
        assert!(ctx.process_session_manager.list().is_empty());
    }

    // -- liveness may not turn "could not tell" into "gone" (MASTER_SPEC §32.13) ---------------

    /// A process table a test writes the answers of, so each source of "could not tell" can be
    /// made to happen.
    struct StandInTable {
        answer: process_identity::Lookup,
        job: Result<usize, String>,
    }

    impl process_identity::ProcessView for StandInTable {
        fn lookup(&self, _pid: u32) -> process_identity::Lookup {
            self.answer.clone()
        }
        fn job_members(&self, _job: &str) -> Result<usize, String> {
            self.job.clone()
        }
    }

    #[test]
    fn a_live_job_with_a_reused_parent_pid_blocks_mutation_and_refuses_stop() {
        let (ctx, _tmp) = guard_ctx();
        let identity = ProcessIdentity {
            pid: u32::MAX - 2,
            start_time: 42,
            expected_exe: Some("game.exe".into()),
            job: Some(r"Local\agora-session-0123456789abcdef".into()),
        };
        let generation = publish_starting(&ctx.paths, "demo").unwrap();
        publish_running(&ctx.paths, "demo", &generation, identity).unwrap();
        ctx.test_seams
            .set_process_view(Some(std::sync::Arc::new(StandInTable {
                answer: process_identity::Lookup::Found {
                    start_time: 43,
                    exe: Some("other.exe".into()),
                    zombie: false,
                    exited: false,
                },
                job: Ok(1),
            })));
        assert!(matches!(
            may_mutate(&ctx, "demo", "test"),
            MayMutate::Busy { .. }
        ));
        let hits = ctx.test_seams.process_view_hits();
        let error = stop_game(&ctx, "demo").unwrap_err();
        assert!(
            matches!(error, LauncherError::ProcessStale { .. }),
            "{error:?}"
        );
        assert!(ctx.test_seams.process_view_hits() > hits);
        assert!(read(&ctx.paths, "demo").unwrap().is_some());
    }

    /// The three ways the OS can decline to answer, each of which used to be read as "gone".
    fn cant_tell_tables() -> Vec<(&'static str, StandInTable, Option<String>)> {
        vec![
            (
                "a lookup that failed",
                StandInTable {
                    answer: process_identity::Lookup::CantTell(
                        "the process table could not be read".into(),
                    ),
                    job: Ok(0),
                },
                None,
            ),
            (
                "a targeted refresh that returned no entry",
                StandInTable {
                    answer: process_identity::Lookup::CantTell(
                        "the targeted refresh returned no entry".into(),
                    ),
                    job: Ok(0),
                },
                None,
            ),
            (
                "a job query that failed",
                StandInTable {
                    answer: process_identity::Lookup::Absent,
                    job: Err("the job object could not be opened".into()),
                },
                // A job name, so the job query is the thing that fails.
                Some(r"Local\agora-session-0123456789abcdef".into()),
            ),
        ]
    }

    /// A lease whose recorded game cannot be looked up must refuse a change, with the code the UI
    /// matches on, and must leave the lease exactly as it was: a question does not write.
    #[test]
    fn a_game_that_cannot_be_checked_refuses_a_change_and_clears_nothing() {
        for (label, table, job) in cant_tell_tables() {
            let (ctx, _tmp) = guard_ctx();
            let mut identity = process_identity::capture_self().expect("this test process");
            identity.job = job;
            let generation = publish_starting(&ctx.paths, "demo").unwrap();
            publish_running(&ctx.paths, "demo", &generation, identity.clone()).unwrap();
            let lease = lease_path(&ctx.paths, "demo").unwrap();

            ctx.test_seams
                .set_process_view(Some(std::sync::Arc::new(table)));

            match may_mutate_within(&ctx, "demo", "test", std::time::Duration::from_millis(150)) {
                MayMutate::CantTell { error } => {
                    assert_eq!(
                        error.code(),
                        "ERR_RUNTIME_LEASE_UNREADABLE",
                        "{label} must refuse as an unreadable launch record, not as a running game"
                    );
                }
                other => {
                    panic!("{label} must be can't-tell, not permission and not busy: {other:?}")
                }
            }
            assert!(
                lease.exists(),
                "{label}: refusing a change wrote to the instance's lease"
            );
            assert_eq!(
                ctx.test_seams.process_view_hits(),
                1,
                "{label}: the seam was not consulted, so the test proved nothing"
            );
            ctx.test_seams.set_process_view(None);
        }
    }

    /// The same three answers reach the game-activity report as "could not tell", never as idle.
    #[test]
    fn game_activity_reports_could_not_tell_for_every_unanswered_check() {
        for (label, table, job) in cant_tell_tables() {
            let (ctx, _tmp) = guard_ctx();
            let mut identity = process_identity::capture_self().expect("this test process");
            identity.job = job;
            let generation = publish_starting(&ctx.paths, "demo").unwrap();
            publish_running(&ctx.paths, "demo", &generation, identity).unwrap();

            ctx.test_seams
                .set_process_view(Some(std::sync::Arc::new(table)));

            match game_activity(&ctx, "demo") {
                GameActivity::CouldNotTell(why) => assert!(
                    why.contains("could not be checked"),
                    "{label}: the report must say what failed: {why}"
                ),
                other => panic!("{label} must not read as idle or running: {other:?}"),
            }
            ctx.test_seams.set_process_view(None);
        }
    }

    /// A stale lease is cleared by the holder of the lock, and by nobody else: an operation that
    /// cannot get the lock leaves it alone, because the answer to "who is using this" must not
    /// change what is on disk.
    #[test]
    fn a_stale_lease_is_only_cleared_by_the_holder_of_the_lock() {
        let (ctx, _tmp) = guard_ctx();
        let me = process_identity::capture_self().expect("this test process");
        let gone = ProcessIdentity {
            pid: u32::MAX - 2,
            ..me
        };
        let generation = publish_starting(&ctx.paths, "demo").unwrap();
        publish_running(&ctx.paths, "demo", &generation, gone).unwrap();
        let lease = lease_path(&ctx.paths, "demo").unwrap();
        assert!(lease.exists());

        // Another Agora process holds the instance lock.
        let held = crate::lock_manager::LockManager::new(ctx.paths.locks_root())
            .acquire_typed(
                LockResource::Instance("demo".to_string()),
                "another-operation",
            )
            .expect("the other operation takes the lock");
        match may_mutate_within(&ctx, "demo", "test", std::time::Duration::from_millis(150)) {
            MayMutate::Busy {
                cause: BusyCause::Lock,
                ..
            } => {}
            other => panic!("a held lock is busy: {other:?}"),
        }
        assert!(
            lease.exists(),
            "a change that could not take the lock cleared the stale lease: the question wrote"
        );
        drop(held);

        // With the lock free the same call is the holder, so the stale lease goes.
        match may_mutate(&ctx, "demo", "test") {
            MayMutate::Yes(_) => {}
            other => panic!("a stale lease with the lock free permits the change: {other:?}"),
        }
        assert!(
            !lease.exists(),
            "the holder of the lock did not clear the stale lease"
        );
    }

    #[test]
    fn liveness_holding_refuses_a_guard_for_another_resource_or_data_root() {
        let (ctx, _tmp) = guard_ctx();
        let other_lock = ctx
            .lock_manager
            .acquire(LockResource::Instance("other".into()), "wrong-instance")
            .unwrap();
        match liveness_holding(&ctx, "demo", &other_lock) {
            Liveness::CantTell(error) => assert!(
                error.to_string().contains("lock"),
                "expected lock mismatch refusal: {error}"
            ),
            Liveness::Free => panic!("liveness_holding accepted a lock for another instance"),
            Liveness::Busy(error) => panic!("expected CantTell, got Busy: {error}"),
        }
        drop(other_lock);

        let (other_ctx, _other_tmp) = guard_ctx();
        let foreign_root_lock = other_ctx
            .lock_manager
            .acquire(LockResource::Instance("demo".into()), "foreign-root")
            .unwrap();
        match liveness_holding(&ctx, "demo", &foreign_root_lock) {
            Liveness::CantTell(error) => assert!(
                error.to_string().contains("lock"),
                "expected lock mismatch refusal: {error}"
            ),
            Liveness::Free => panic!("liveness_holding accepted a lock from another data root"),
            Liveness::Busy(error) => panic!("expected CantTell, got Busy: {error}"),
        }
    }

    #[test]
    fn clear_launch_refuses_live_job_and_folder_and_clears_spawning() {
        struct LiveEvidenceView {
            job_members: usize,
            running_in_folder: Option<PathBuf>,
        }

        impl process_identity::ProcessView for LiveEvidenceView {
            fn lookup(&self, _pid: u32) -> process_identity::Lookup {
                process_identity::Lookup::Absent
            }

            fn job_members(&self, _job: &str) -> Result<usize, String> {
                Ok(self.job_members)
            }

            fn running_from(&self, folder: &std::path::Path) -> crate::game_launch::RunningFrom {
                let mut result = crate::game_launch::RunningFrom::default();
                if self
                    .running_in_folder
                    .as_ref()
                    .is_some_and(|dir| dir == folder)
                {
                    result
                        .processes
                        .push(crate::game_launch::RunningGameProcess {
                            pid: 4242,
                            exe: folder.join("game.exe"),
                        });
                }
                result
            }
        }

        let (ctx, _tmp) = guard_ctx();
        let generation = publish_starting(&ctx.paths, "demo").unwrap();
        let dead_with_job = ProcessIdentity {
            pid: u32::MAX,
            start_time: 1,
            expected_exe: None,
            job: Some(r"Local\agora-session-live".into()),
        };
        publish_running(&ctx.paths, "demo", &generation, dead_with_job).unwrap();

        // 1. Live job members refuse and name the job.
        ctx.test_seams
            .set_process_view(Some(std::sync::Arc::new(LiveEvidenceView {
                job_members: 2,
                running_in_folder: None,
            })));
        let err = clear_launch(&ctx, "demo").unwrap_err();
        assert_eq!(err.code(), "ERR_INSTANCE_RUNNING");
        assert!(
            err.to_string().contains("still has 2 running process"),
            "refusal says how much is still running, in words a player can read: {err}"
        );

        // 2. Process running from the instance folder refuses and names it.
        let instance_dir = ctx.paths.instance_dir("demo").unwrap();
        fs::create_dir_all(&instance_dir).unwrap();
        ctx.test_seams
            .set_process_view(Some(std::sync::Arc::new(LiveEvidenceView {
                job_members: 0,
                running_in_folder: Some(instance_dir.clone()),
            })));
        let err = clear_launch(&ctx, "demo").unwrap_err();
        assert_eq!(err.code(), "ERR_INSTANCE_RUNNING");
        assert!(
            err.to_string().contains("4242"),
            "refusal must name the process running from the instance folder: {err}"
        );
        ctx.test_seams.set_process_view(None);

        // 3. Clearing an unverified lease plus a user-files spawning mark clears both.
        publish_starting(&ctx.paths, "generic-demo").unwrap();
        write_generic_instance(&ctx, "generic-demo", "skyrim-se", "steam");
        let journal = ctx.paths.user_files_journal_path("skyrim-se", "steam");
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let mut record = crate::game_user_files::with_new_envelope(
            serde_json::json!({
                "game": "skyrim-se",
                "store": "steam",
                "instance_id": "generic-demo",
                "created_at": "2026-01-01T00:00:00Z",
                "running_from": ctx.paths.instance_dir("generic-demo").unwrap().join("no-such-folder"),
                "processes": [],
                "spawning": true,
                "files": [],
            }),
            &agora_game_api::GameId::new("skyrim-se").unwrap(),
            &agora_game_api::StoreId::steam(),
            crate::game_user_files::SessionState::Swapped,
        )
        .unwrap();
        record["spawning"] = serde_json::json!(true);
        fs::write(&journal, serde_json::to_vec(&record).unwrap()).unwrap();

        let cleared = clear_launch(&ctx, "generic-demo").unwrap();
        assert!(cleared.cleared_lease);
        assert!(cleared.cleared_spawning);
        assert!(cleared.swapped_user_files.is_none());
        let after: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        assert_eq!(after["spawning"], false);
        assert!(!lease_path(&ctx.paths, "generic-demo").unwrap().exists());
    }
}
