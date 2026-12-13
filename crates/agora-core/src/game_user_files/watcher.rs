//! The detached trigger for the same locked restore instance catch-up uses.

use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use agora_game_api::{GameId, StoreId};
use serde::{Deserialize, Serialize};

use super::{FinishedRestore, Journal, UserFilesError};
use crate::app_paths::AppPaths;
use crate::ctx::Ctx;
use crate::error::LauncherResult;
use crate::process_identity::{self, ProcessCheck, ProcessIdentity, ProcessView, RunLiveness};

const POLL_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) type Start = dyn Fn(&AppPaths, &Session) -> io::Result<()> + Send + Sync;

/// A watcher's target. The launch ID is unique even when the same instance launches twice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub game: GameId,
    pub store: StoreId,
    pub instance_id: String,
    pub launch_id: String,
}

/// Prepared by the adapter with its executable and arguments. Keep the watcher off the parent's
/// console and stdio, and send its diagnostics to the instance's usual launch log.
pub fn start_detached(mut command: Command, paths: &AppPaths, session: &Session) -> io::Result<()> {
    let log_path = crate::game_instance::launch_log_path_for(paths, &session.instance_id)
        .map_err(io::Error::other)?;
    if let Some(dir) = log_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe after fork, before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = command.spawn()?;
    // Reap the exited watcher when the launcher is still open. The OS takes over if it exits.
    #[cfg(unix)]
    let _ = std::thread::Builder::new()
        .name("user-files-watcher-reaper".into())
        .spawn(move || {
            let mut child = child;
            let _ = child.wait();
        });
    #[cfg(not(unix))]
    drop(child);
    Ok(())
}

fn read_target(path: &Path, session: &Session) -> Result<Option<Journal>, UserFilesError> {
    let Some(text) = super::read_journal(path)? else {
        return Ok(None);
    };
    let journal = super::parse_journal(&text, path)?;
    Ok((journal.instance_id == session.instance_id
        && journal.game == session.game
        && journal.store == session.store
        && journal.launch_id.as_deref() == Some(session.launch_id.as_str()))
    .then_some(journal))
}

/// Wait with no Agora locks held. Open the core context only if this journal needs restoring.
/// Initialization can take time, so read the targeted journal and check the run again afterward.
pub fn watch(
    paths: &AppPaths,
    session: &Session,
    initialize: impl FnOnce() -> LauncherResult<Ctx>,
) -> Result<Option<FinishedRestore>, UserFilesError> {
    watch_with_process_view(paths, session, &process_identity::OsProcesses, initialize)
}

#[doc(hidden)]
pub fn watch_with_process_view(
    paths: &AppPaths,
    session: &Session,
    view: &dyn ProcessView,
    initialize: impl FnOnce() -> LauncherResult<Ctx>,
) -> Result<Option<FinishedRestore>, UserFilesError> {
    let path = paths.user_files_journal_path(session.game.as_str(), session.store.as_str());
    let Some(checked) = wait_for_restore(&path, session, view, None)? else {
        return Ok(None);
    };
    let ctx = initialize().map_err(|error| UserFilesError::Other(error.to_string()))?;
    while let Some(journal) =
        wait_for_restore(&path, session, view, Some(&checked.envelope.operation_id))?
    {
        let outcome = match super::restore_finished_journal(&ctx, &journal) {
            Ok(Some(report)) => Ok(report),
            Ok(None) => return Ok(None),
            // The locked check can see a change since our last poll. The lock has been
            // released, so wait for the same session again.
            Err(UserFilesError::CannotRestoreRunning { .. }) => {
                std::thread::sleep(POLL_INTERVAL);
                continue;
            }
            Err(error) => Err(error.to_string()),
        };
        return Ok(Some(FinishedRestore::from_outcome(&journal, outcome)));
    }
    Ok(None)
}

fn wait_for_restore(
    path: &Path,
    session: &Session,
    view: &dyn ProcessView,
    operation_id: Option<&str>,
) -> Result<Option<Journal>, UserFilesError> {
    let mut gone_launcher = None;
    loop {
        let Some(journal) = read_target(path, session)? else {
            return Ok(None);
        };
        if operation_id.is_some_and(|id| id != journal.envelope.operation_id) {
            return Ok(None);
        }

        // The writer still owns the launch when a VFS fallback or an unverified spawn clears
        // the starting mark. Use it when the journal has no starting launcher.
        let launcher = journal
            .starting_launcher
            .as_ref()
            .or(journal.envelope.writer.as_ref());
        let pending_launcher = launcher.filter(|process| Some(*process) != gone_launcher.as_ref());
        if let Some(launcher) = pending_launcher {
            match process_identity::check_with(launcher, view) {
                ProcessCheck::Gone => {
                    // The launcher may have recorded the game after this read and before dying.
                    gone_launcher = Some(launcher.clone());
                    continue;
                }
                ProcessCheck::Alive if wait_on_process(launcher) => continue,
                ProcessCheck::Alive | ProcessCheck::CantTell(_) => {}
            }
            std::thread::sleep(POLL_INTERVAL);
            continue;
        }

        // A verified game process can wake us without a full process-table scan.
        if journal.processes.iter().any(wait_on_process) {
            continue;
        }
        // The spawning rule can take precedence over an indeterminate process lookup.
        let can_report = launcher.is_some()
            && (!journal.spawning
                || journal.processes.iter().all(|process| {
                    process_identity::check_with(process, view) == ProcessCheck::Gone
                }));
        match super::run_check(&journal, view) {
            RunLiveness::Over => return Ok(Some(journal)),
            RunLiveness::NeedsHand(why) if can_report => {
                return Err(UserFilesError::Other(super::needs_hand_for_run(
                    path, &journal, view, &why,
                )));
            }
            RunLiveness::Running(_)
            | RunLiveness::IndeterminateRunning(_)
            | RunLiveness::NeedsHand(_) => {}
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Entry point for the bundled CLI and the desktop executable's fallback flag.
pub fn run(
    paths: AppPaths,
    session: &Session,
    games: crate::game_registry::GameRegistryBuilder,
) -> bool {
    let outcome = watch(&paths, session, || {
        let (ctx, warnings) = Ctx::initialize(paths.clone(), games)?;
        for warning in warnings {
            eprintln!("User-files watcher: {warning}");
        }
        Ok(ctx)
    });
    match outcome {
        Ok(None) => true,
        Ok(Some(report)) => {
            if let Some(error) = report.error {
                eprintln!("User-files watcher: {error}");
                return false;
            }
            eprintln!(
                "User-files watcher put back {} file(s) after the game closed.",
                report.restored
            );
            for note in report.kept {
                eprintln!("User-files watcher: {note}");
            }
            true
        }
        Err(error) => {
            eprintln!("User-files watcher: {error}");
            false
        }
    }
}

#[cfg(windows)]
fn wait_on_process(process: &ProcessIdentity) -> bool {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    // SAFETY: OpenProcess returns a handle owned by this call, or null on failure.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, process.pid) };
    if handle.is_null() {
        return false;
    }
    // SAFETY: the successful open returned a live handle that OwnedHandle closes on drop.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    if process_identity::check_exact_with(process, &process_identity::OsProcesses)
        != ProcessCheck::Alive
    {
        return false;
    }
    // SAFETY: this handle was opened with SYNCHRONIZE and lives through the bounded wait.
    let result =
        unsafe { WaitForSingleObject(handle.as_raw_handle(), POLL_INTERVAL.as_millis() as u32) };
    matches!(result, WAIT_OBJECT_0 | WAIT_TIMEOUT)
}

#[cfg(target_os = "linux")]
fn wait_on_process(process: &ProcessIdentity) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(fd) = crate::linux_view::supervisor::pidfd(process.pid as i32) else {
        return false;
    };
    if process_identity::check_exact_with(process, &process_identity::OsProcesses)
        != ProcessCheck::Alive
    {
        return false;
    }
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll points to one initialized pollfd, whose descriptor lives through the wait.
    unsafe { libc::poll(&mut poll, 1, POLL_INTERVAL.as_millis() as i32) >= 0 }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn wait_on_process(_: &ProcessIdentity) -> bool {
    false
}
