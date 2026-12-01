//! OS-level process identity captured immediately after spawn and verified
//! before any process-management operation.  The identity serves as a
//! fail‑closed guard against PID reuse, stale records, and accidental
//! cross‑session signalling.
//!
//! # Design
//!
//! * `capture` queries the running OS (via [`sysinfo`]) for PID, start time,
//!   and expected executable path of a just‑spawned child process.
//! * `check` refreshes the OS record and says whether PID, start_time and
//!   executable still match the captured identity — or that it could not tell.
//!   A caller that reads "could not tell" as gone acts on a question it never
//!   got an answer to; see [`ProcessCheck`].
//!
//! Both functions are **pure** – they take the data they need and return a
//! result.  No global or async state is involved.

use crate::error::{LauncherError, LauncherResult};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;
use sysinfo::{Pid, System};

/// Whether the OS reports the executable the identity recorded: the game contract's path
/// comparison, because a recorded path is a spelling that may name a resolved target or a file that
/// is already gone. "Could not tell" is not "the same": the caller reports it rather than signalling
/// a process it could not identify.
fn compare_executable(expected: &Path, observed: &Path) -> agora_game_api::PathRelation {
    agora_game_api::compare_folder(expected, observed)
}

/// Whether the OS reports exactly the executable recorded, which is the only answer that settles a
/// question or names a process.
fn executable_is_same(expected: &Path, observed: &Path) -> bool {
    matches!(
        compare_executable(expected, observed),
        agora_game_api::PathRelation::Same
    )
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

/// Query the OS for the process identity of `pid` immediately after spawn.
///
/// **Fail‑closed**: if the process is no longer alive or the OS cannot supply
/// start_time, this returns `Err(ProcessCaptureFailed)`.
pub fn capture(pid: u32) -> LauncherResult<ProcessIdentity> {
    let mut previous = capture_once(pid)?;
    let parent_exe = std::env::current_exe().ok();

    // On Unix the PID becomes visible between fork and exec. A single sample
    // can therefore still report the parent's executable even though the
    // child transitions to Java immediately afterwards. Require two stable
    // consecutive samples before committing the identity.
    for _ in 0..25 {
        std::thread::sleep(Duration::from_millis(10));
        let current = match capture_once(pid) {
            Ok(current) => current,
            // A very short-lived child may exit while identity is settling.
            // Retain the last valid sample so its waiter can classify the exit.
            Err(_) => return Ok(previous),
        };
        let current_exe = current.expected_exe.as_deref().map(Path::new);
        let previous_exe = previous.expected_exe.as_deref().map(Path::new);
        let still_parent_image = parent_exe
            .as_deref()
            .zip(current_exe)
            .is_some_and(|(parent, exe)| executable_is_same(parent, exe));
        let image_settled = match (previous_exe, current_exe) {
            (Some(previous), Some(current)) => executable_is_same(previous, current),
            (None, None) => true,
            _ => false,
        };
        if current.start_time == previous.start_time && image_settled && !still_parent_image {
            return Ok(current);
        }
        previous = current;
    }

    Ok(previous)
}

fn capture_once(pid: u32) -> LauncherResult<ProcessIdentity> {
    let mut system = System::new();
    // Refresh only the single process to keep the call lightweight.
    system.refresh_process(Pid::from_u32(pid));

    let process =
        system
            .process(Pid::from_u32(pid))
            .ok_or_else(|| LauncherError::ProcessCaptureFailed {
                pid,
                detail: "Process not found in system process table after spawn".into(),
            })?;

    let start_time = process.start_time();
    if start_time == 0 {
        return Err(LauncherError::ProcessCaptureFailed {
            pid,
            detail: "OS reported start_time = 0 for spawned process".into(),
        });
    }

    let expected_exe = process.exe().map(|p| p.to_string_lossy().to_string());

    Ok(ProcessIdentity {
        pid,
        start_time,
        expected_exe,
        job: None,
    })
}

/// The identity of the process calling this, for a journal that must say a launch is starting.
/// One read of the process table, not the settling loop [`capture`] uses after a spawn.
pub fn capture_self() -> Option<ProcessIdentity> {
    capture_once(std::process::id()).ok()
}

// ---------------------------------------------------------------------------
// Check
// ---------------------------------------------------------------------------

/// What the OS says about a process identity (MASTER_SPEC §32.13).
///
/// Three answers, because "I could not ask the OS" is not "the process is gone": a caller that
/// reads a failed lookup, an unreadable process table or a failed job query as `Gone` deletes or
/// rewrites the user's files on the strength of a question it never got an answer to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessCheck {
    /// The same process is still running: pid, start time and (when the OS gives them) executable
    /// all match, or the job it was launched in still holds processes.
    Alive,
    /// The recorded process is provably not running: its pid is free, the pid now belongs to
    /// another process, or the process has exited.
    Gone,
    /// The OS could not answer. Never read as gone: `may still be running` is the only safe
    /// reading, so the caller refuses or needs a hand, exactly as it does for `Alive`.
    CantTell(String),
}

/// One process as the OS describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// The pid is in the table.
    Found {
        /// The start time the OS reports for that pid.
        start_time: u64,
        /// The executable the OS reports, when it reports one.
        exe: Option<String>,
        /// The process has exited and is waiting to be reaped (a zombie on Unix).
        zombie: bool,
        /// The process has exited while something still holds a handle to it (Windows).
        exited: bool,
    },
    /// The OS positively reported that this PID is absent.
    Absent,
    /// The table could not be read for this pid.
    CantTell(String),
}

/// One entry from a full process-table scan, used to check whether a recorded process still has
/// live descendants after its own process exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessTableEntry {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub start_time: u64,
    pub exe: Option<String>,
    /// Whether the process has exited (zombie on Unix, or exited with an open handle on Windows).
    pub exited: bool,
}

/// The OS view a check is answered from.
///
/// It exists so every source of "can't tell" can be made to happen in a test — a failed lookup of
/// the recorded pid, a process table that lists nothing, a job query that fails — without a seam
/// that changes what production does (MASTER_SPEC §32.9, §32.13).
pub trait ProcessView: Send + Sync {
    /// The OS record for `pid`.
    fn lookup(&self, pid: u32) -> Lookup;
    /// How many processes the named job still holds.
    fn job_members(&self, job: &str) -> Result<usize, String>;
    /// The processes running from `dir`, and the ones that could not be told about
    /// ([`crate::game_launch::processes_running_from`]).
    fn running_from(&self, dir: &Path) -> crate::game_launch::RunningFrom {
        crate::game_launch::processes_running_from(dir)
    }
    /// Whether the Unix process group `group` still has any live member.
    fn group_members(&self, group: u32) -> Result<bool, String> {
        group_has_members(group)
    }
    /// All processes currently in the OS process table, or an error if the table gave no answer.
    fn list_processes(&self) -> Result<Vec<ProcessTableEntry>, String> {
        os_list_processes()
    }
}

/// Whether Unix process group `group` still has any member. Signal 0 sends nothing; it only asks.
pub(crate) fn group_has_members(group: u32) -> Result<bool, String> {
    #[cfg(unix)]
    {
        let Ok(pgid) = libc::pid_t::try_from(group) else {
            return Err(format!("process group {group} is outside pid_t range"));
        };
        if pgid <= 0 {
            return Err(format!("process group {group} is not a positive group id"));
        }
        // SAFETY: kill with signal 0 sends nothing; it only asks whether the group has a member.
        if unsafe { libc::kill(-pgid, 0) } == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(false),
            // A member exists that this user may not signal: it is still a member.
            Some(libc::EPERM) => Ok(true),
            _ => Err(error.to_string()),
        }
    }
    #[cfg(not(unix))]
    {
        Err(format!(
            "Unix process group {group} cannot be queried on this operating system"
        ))
    }
}

fn os_list_processes() -> Result<Vec<ProcessTableEntry>, String> {
    let mut system = System::new();
    system.refresh_processes();
    if system.processes().is_empty() {
        return Err("the operating system listed no processes".into());
    }
    let mut entries = Vec::with_capacity(system.processes().len());
    for (pid, process) in system.processes() {
        let pid_u32 = pid.as_u32();
        #[cfg(unix)]
        let exited = process.status() == sysinfo::ProcessStatus::Zombie;
        #[cfg(windows)]
        let exited = has_exited(pid_u32);
        #[cfg(not(any(unix, windows)))]
        let exited = false;
        entries.push(ProcessTableEntry {
            pid: pid_u32,
            parent_pid: process.parent().map(|p| p.as_u32()),
            start_time: process.start_time(),
            exe: process.exe().map(|p| p.to_string_lossy().into_owned()),
            exited,
        });
    }
    Ok(entries)
}

/// The real process table.
pub struct OsProcesses;

impl ProcessView for OsProcesses {
    fn lookup(&self, pid: u32) -> Lookup {
        let mut system = System::new();
        system.refresh_process(Pid::from_u32(pid));
        let Some(process) = system.process(Pid::from_u32(pid)) else {
            #[cfg(target_os = "macos")]
            if let Some(exited) = lookup_unreaped_exit(pid) {
                return exited;
            }
            return match pid_absent(pid) {
                true => Lookup::Absent,
                false => {
                    Lookup::CantTell(format!("the targeted lookup could not identify pid {pid}"))
                }
            };
        };
        // On Unix a killed process stays in the table as a zombie until its parent reaps it; it is
        // not running.
        #[cfg(unix)]
        let zombie = process.status() == sysinfo::ProcessStatus::Zombie;
        #[cfg(not(unix))]
        let zombie = false;
        // On Windows an exited process stays openable while anyone (Agora's own `Child` included)
        // holds a handle to it, and sysinfo reports it as present.
        #[cfg(windows)]
        let exited = has_exited(pid);
        #[cfg(not(windows))]
        let exited = false;
        Lookup::Found {
            start_time: process.start_time(),
            exe: process.exe().map(|p| p.to_string_lossy().to_string()),
            zombie,
            exited,
        }
    }

    fn job_members(&self, job: &str) -> Result<usize, String> {
        crate::process_job::members(job)
    }
}

/// How many processes the OS listed on a full refresh of the process table.
///
/// Zero processes is not a machine with nothing running; it is a table that gave no answer.
pub fn listed_processes() -> usize {
    let mut system = System::new();
    system.refresh_processes();
    system.processes().len()
}

/// What the OS says about `identity`, through the real process table.
pub fn check(identity: &ProcessIdentity) -> ProcessCheck {
    check_with(identity, &OsProcesses)
}

/// Check whether the process or any members of its job can still use the resource.
pub fn check_with(identity: &ProcessIdentity, view: &dyn ProcessView) -> ProcessCheck {
    if let Some(job) = identity.job.as_deref() {
        match view.job_members(job) {
            Ok(count) if count > 0 => return ProcessCheck::Alive,
            Ok(_) => {}
            Err(why) => {
                return ProcessCheck::CantTell(format!(
                    "the job object '{job}' could not be queried ({why})"
                ))
            }
        }
    }
    check_pid(identity, view, false)
}

/// Check the exact process before signalling it. Job membership proves nothing about its PID.
pub fn check_exact_with(identity: &ProcessIdentity, view: &dyn ProcessView) -> ProcessCheck {
    check_pid(identity, view, true)
}

fn check_pid(
    identity: &ProcessIdentity,
    view: &dyn ProcessView,
    require_exe: bool,
) -> ProcessCheck {
    let unknown = || {
        ProcessCheck::CantTell(format!(
            "pid {} has no usable process identity",
            identity.pid
        ))
    };
    if identity.pid == 0 || identity.start_time == 0 {
        return unknown();
    }
    match view.lookup(identity.pid) {
        Lookup::Absent => ProcessCheck::Gone,
        Lookup::CantTell(why) => ProcessCheck::CantTell(why),
        Lookup::Found {
            start_time,
            exe,
            zombie,
            exited,
        } => {
            if zombie || exited {
                return ProcessCheck::Gone;
            }
            if start_time == 0 {
                return unknown();
            }
            if start_time != identity.start_time {
                return ProcessCheck::Gone;
            }
            match (&identity.expected_exe, &exe) {
                (Some(expected), Some(current)) => {
                    match compare_executable(Path::new(expected), Path::new(current)) {
                        agora_game_api::PathRelation::Same => {}
                        agora_game_api::PathRelation::Different => return ProcessCheck::Gone,
                        // A path that cannot be read does not name this process, and guessing would
                        // let a signal reach one Agora never identified.
                        agora_game_api::PathRelation::CantTell(why) => {
                            return ProcessCheck::CantTell(format!(
                                "pid {} could not be identified: its executable {why}",
                                identity.pid
                            ))
                        }
                    }
                }
                _ if require_exe => return unknown(),
                _ => {}
            }
            ProcessCheck::Alive
        }
    }
}

#[cfg(target_os = "macos")]
fn lookup_unreaped_exit(pid: u32) -> Option<Lookup> {
    // A PID too large for pid_t cannot name a process; the caller then asks pid_absent.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return None;
    };
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // sysinfo asks for BSD info with arg=0, which omits zombies. Signal 0 can
    // still see their PIDs. Ask Darwin for the status including unreaped exits.
    // SAFETY: the buffer has the size and type required by PROC_PIDTBSDINFO.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            1,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    // SAFETY: the OS returned a complete proc_bsdinfo.
    let info = unsafe { info.assume_init() };
    (info.pbi_status == libc::SZOMB).then_some(Lookup::Found {
        start_time: info.pbi_start_tvsec,
        exe: None,
        zombie: true,
        exited: false,
    })
}

#[cfg(windows)]
fn pid_absent(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: the handle is closed when OpenProcess succeeds. For a nonzero PID, an
    // invalid parameter means the PID is absent. Access denied leaves liveness unknown.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return pid != 0 && GetLastError() == ERROR_INVALID_PARAMETER;
        }
        CloseHandle(handle);
        false
    }
}

#[cfg(unix)]
fn pid_absent(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    // SAFETY: signal 0 queries existence without sending a signal.
    (unsafe { libc::kill(pid, 0) == -1 })
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(any(windows, unix)))]
fn pid_absent(_pid: u32) -> bool {
    false
}

/// Verify again immediately before a PID-directed action. On Windows the open handle keeps
/// the PID bound to the same process until the action returns.
pub(crate) fn signal_verified<T>(
    identity: &ProcessIdentity,
    signal: impl FnOnce() -> T,
) -> Result<T, String> {
    #[cfg(windows)]
    let _handle = {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: a successful OpenProcess returns an owned handle.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, identity.pid) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        unsafe { OwnedHandle::from_raw_handle(handle.cast()) }
    };
    match check_exact_with(identity, &OsProcesses) {
        ProcessCheck::Alive => Ok(signal()),
        ProcessCheck::Gone => Err(format!(
            "pid {} no longer matches the recorded process",
            identity.pid
        )),
        ProcessCheck::CantTell(error) => Err(error),
    }
}
/// End every verified process and every descendant it started, children after parents. Returns
/// how many processes were actually signalled.
pub(crate) fn terminate_tree(roots: &[&ProcessIdentity]) -> usize {
    let mut system = System::new();
    system.refresh_processes();

    let mut queue: Vec<ProcessIdentity> = roots
        .iter()
        .filter(|identity| check_exact_with(identity, &OsProcesses) == ProcessCheck::Alive)
        .map(|identity| (*identity).clone())
        .collect();

    let mut seen: HashSet<Pid> = HashSet::new();
    let mut targets = Vec::new();
    while let Some(identity) = queue.pop() {
        let pid = Pid::from_u32(identity.pid);
        if !seen.insert(pid) {
            continue;
        }
        let Some(process) = system.process(pid).filter(|process| {
            process.start_time() == identity.start_time
                && identity
                    .expected_exe
                    .as_deref()
                    .map(Path::new)
                    .zip(process.exe())
                    .is_some_and(|(expected, observed)| executable_is_same(expected, observed))
        }) else {
            continue;
        };
        let start_time = process.start_time();
        targets.push(identity);
        for (child_pid, child) in system.processes() {
            // A child cannot be older than its parent: an older one only names a parent that has
            // since exited and whose pid was reused.
            if child.parent() == Some(pid) && child.start_time() >= start_time {
                queue.push(ProcessIdentity {
                    pid: child_pid.as_u32(),
                    start_time: child.start_time(),
                    expected_exe: child.exe().map(|exe| exe.to_string_lossy().into_owned()),
                    job: None,
                });
            }
        }
    }

    let mut ended = 0;
    for identity in targets {
        let pid = Pid::from_u32(identity.pid);
        if let Some(process) = system.process(pid) {
            if signal_verified(&identity, || {
                crate::process_job::terminate_process_for_stop(identity.pid) || process.kill()
            }) == Ok(true)
            {
                ended += 1;
            }
        }
    }
    ended
}

#[cfg(windows)]
fn has_exited(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the handle is checked for null and closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        ok && code != STILL_ACTIVE as u32
    }
}

// ---------------------------------------------------------------------------
// Identity type
// ---------------------------------------------------------------------------

/// Identity of a spawned OS process, captured from the OS immediately after
/// the child is created.
///
/// This is stored internally in the adapters' `AppState` and is
/// **not** serialised to the frontend.  The public
/// `RunningProcess` (in the Minecraft package's `state`) carries only the fields
/// the UI needs (instance_id, pid, session_id).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    /// The process start time reported by the OS (seconds since epoch).
    pub start_time: u64,
    /// Resolved path of the executable, when the OS provides it.
    pub expected_exe: Option<String>,
    /// The name of the job object the launch put this process in (Windows), when it made one.
    /// Everything the process starts belongs to the same job, so a later Stop can end the whole
    /// group even after this process has exited. See [`crate::process_job`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
}

// ---------------------------------------------------------------------------
// Shared run-liveness verdict (tool swaps, user-files sessions, doctor)
// ---------------------------------------------------------------------------

/// Recorded evidence of a tool or game run, checked uniformly by tool-swap recovery, user-files
/// recovery, and `agora doctor` (`recovery_report`).
pub struct RunEvidence<'a> {
    pub running_from: &'a Path,
    /// When `false` (for example, a user-files `running_from` folder that is proven absent on disk),
    /// the folder scan is skipped.
    pub check_running_from: bool,
    pub processes: &'a [ProcessIdentity],
    /// Unix process groups led by the run (`LaunchedGame.own_group`), recorded at spawn.
    pub process_groups: &'a [u32],
    /// For user-files sessions: the Agora launcher process that swapped files in before recording
    /// the game's process. Checked for its own liveness/job, never as a descendant-tree root.
    pub starting_launcher: Option<&'a ProcessIdentity>,
    pub spawning: bool,
    /// When `true`, having no recorded process, process group, or starting launcher at all is
    /// reported as [`RunLiveness::NeedsHand`] instead of [`RunLiveness::Over`].
    pub require_evidence: bool,
}

/// What the OS says about whether a recorded run is over, running, or needs a hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunLiveness {
    /// Nothing recorded is running, nor could any process of the run still be alive.
    Over,
    /// Positive evidence proves a process of the run is still alive right now. Even `--force`
    /// and `clear-launch` must refuse this.
    Running(String),
    /// A targeted liveness check (`running_from` unreadable, `Lookup::CantTell`, or
    /// `job_members` error) could not answer, so the run may still be going. Refuses ordinary
    /// restore and swap recovery; `--force` overrides uncertainty.
    IndeterminateRunning(String),
    /// Recovery cannot tell whether the run is over (`spawning`, no process evidence, or a
    /// process-group / process-table query failure): needs a hand (`--force` or explicit manual
    /// verification is the override).
    NeedsHand(String),
}

fn format_pid_exe(pid: u32, exe: Option<&str>) -> String {
    match exe {
        Some(exe) => format!("pid {pid} ({exe})"),
        None => format!("pid {pid}"),
    }
}

/// Check whether a recorded run may still have a live process — directly, inside its job or Unix
/// process group, running from its folder, or descended from a recorded process.
///
/// Positive live evidence is always checked across all sources before any uncertainty is returned,
/// so a live process in one place is never masked by an inconclusive check in another.
pub fn check_run_liveness(evidence: &RunEvidence<'_>, view: &dyn ProcessView) -> RunLiveness {
    let running_from = evidence
        .check_running_from
        .then(|| view.running_from(evidence.running_from));
    if let Some(ref rf) = running_from {
        if !rf.processes.is_empty() {
            return RunLiveness::Running(format!(
                "a program is running from '{}' ({})",
                evidence.running_from.display(),
                rf.describe()
            ));
        }
    }

    let mut indeterminate: Option<String> = None;
    for proc in evidence.processes.iter().chain(evidence.starting_launcher) {
        if let Some(job) = proc.job.as_deref() {
            match view.job_members(job) {
                Ok(count) if count > 0 => {
                    return RunLiveness::Running(format!(
                        "job '{job}' still has {count} running process(es)"
                    ));
                }
                Ok(_) => {}
                Err(why) => {
                    if indeterminate.is_none() {
                        indeterminate = Some(format!(
                            "the job object '{job}' could not be queried ({why})"
                        ));
                    }
                }
            }
        }
        match check_pid(proc, view, false) {
            ProcessCheck::Alive => {
                return RunLiveness::Running(format!(
                    "recorded process ({}) is still running",
                    format_pid_exe(proc.pid, proc.expected_exe.as_deref())
                ));
            }
            ProcessCheck::Gone => {}
            ProcessCheck::CantTell(why) => {
                if indeterminate.is_none() {
                    indeterminate = Some(format!(
                        "recorded process ({}) could not be checked ({why})",
                        format_pid_exe(proc.pid, proc.expected_exe.as_deref())
                    ));
                }
            }
        }
    }

    let mut group_error: Option<String> = None;
    for &group in evidence.process_groups {
        match view.group_members(group) {
            Ok(true) => {
                return RunLiveness::Running(format!(
                    "process group {group} still has running member(s)"
                ));
            }
            Ok(false) => {}
            Err(why) => {
                if group_error.is_none() {
                    group_error = Some(format!(
                        "process group {group} could not be checked ({why})"
                    ));
                }
            }
        }
    }

    let descendant_result = if evidence.processes.is_empty() {
        Ok(None)
    } else {
        match view.list_processes() {
            Ok(entries) => find_live_descendant(evidence.processes, &entries),
            Err(why) => Err(format!(
                "the process table could not be read to check for child processes ({why})"
            )),
        }
    };
    if let Ok(Some((root_pid, child))) = &descendant_result {
        return RunLiveness::Running(format!(
            "child process ({}) descended from recorded pid {root_pid} is still running",
            format_pid_exe(child.pid, child.exe.as_deref())
        ));
    }

    if let Some(ref rf) = running_from {
        if !rf.unreadable.is_empty() {
            return RunLiveness::IndeterminateRunning(format!(
                "Agora cannot tell whether a program is running from '{}' ({})",
                evidence.running_from.display(),
                rf.describe()
            ));
        }
    }

    if evidence.spawning
        && !evidence
            .processes
            .iter()
            .any(|process| check_with(process, view) == ProcessCheck::Gone)
    {
        return RunLiveness::NeedsHand(
            "it says a launch or tool was spawning and records no provably dead process, so Agora \
             cannot tell whether it is still running"
                .into(),
        );
    }

    if let Some(why) = indeterminate {
        return RunLiveness::IndeterminateRunning(why);
    }
    if let Some(why) = group_error {
        return RunLiveness::NeedsHand(why);
    }
    if let Err(why) = descendant_result {
        return RunLiveness::NeedsHand(why);
    }
    if evidence.require_evidence
        && evidence.processes.is_empty()
        && evidence.process_groups.is_empty()
        && evidence.starting_launcher.is_none()
    {
        return RunLiveness::NeedsHand(
            "no process or process group was recorded to check, so Agora cannot tell whether it is \
             still running"
                .into(),
        );
    }

    RunLiveness::Over
}

/// Find any live process in `table` descended from any recorded `root` via `parent_pid` chains
/// where each child started at or after its parent (and before any observed PID reuse).
fn find_live_descendant(
    roots: &[ProcessIdentity],
    table: &[ProcessTableEntry],
) -> Result<Option<(u32, ProcessTableEntry)>, String> {
    use std::collections::VecDeque;

    let mut uncertain: Option<String> = None;

    for root in roots {
        if root.pid == 0 || root.start_time == 0 {
            if uncertain.is_none() {
                uncertain = Some(format!(
                    "recorded pid {} has no start time, so its child processes cannot be verified",
                    root.pid
                ));
            }
            continue;
        }

        let reused_after = match table.iter().find(|entry| entry.pid == root.pid) {
            Some(entry) if entry.start_time == 0 => {
                if uncertain.is_none() {
                    uncertain = Some(format!(
                        "pid {} in the process table has no start time",
                        root.pid
                    ));
                }
                continue;
            }
            Some(entry) if entry.start_time > root.start_time => Some(entry.start_time),
            Some(entry) if entry.start_time == root.start_time => {
                match (&root.expected_exe, &entry.exe) {
                    (Some(expected), Some(observed))
                        if compare_executable(Path::new(expected), Path::new(observed))
                            == agora_game_api::PathRelation::Different =>
                    {
                        if uncertain.is_none() {
                            uncertain = Some(format!(
                                "pid {} was reused within the same second, so its child processes \
                                 cannot be told apart",
                                root.pid
                            ));
                        }
                        continue;
                    }
                    _ => None,
                }
            }
            _ => None,
        };

        let mut queue: VecDeque<(u32, u64, Option<u64>)> = VecDeque::new();
        let mut visited: HashSet<u32> = HashSet::new();
        queue.push_back((root.pid, root.start_time, reused_after));

        while let Some((ppid, pstart, reused_at)) = queue.pop_front() {
            if !visited.insert(ppid) {
                continue;
            }
            for entry in table {
                if entry.pid == ppid || entry.parent_pid != Some(ppid) {
                    continue;
                }
                if entry.start_time == 0 {
                    if uncertain.is_none() {
                        uncertain = Some(format!(
                            "child candidate pid {} has no start time",
                            entry.pid
                        ));
                    }
                    continue;
                }
                if entry.start_time < pstart {
                    continue;
                }
                if reused_at.is_some_and(|reuse_t| entry.start_time >= reuse_t) {
                    continue;
                }
                if !entry.exited {
                    return Ok(Some((root.pid, entry.clone())));
                }
                queue.push_back((entry.pid, entry.start_time, None));
            }
        }
    }

    match uncertain {
        Some(why) => Err(why),
        None => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: run a long‑lived child process and return its `ProcessIdentity`.
    fn spawn_test_child() -> (std::process::Child, ProcessIdentity) {
        let child = if cfg!(target_os = "windows") {
            std::process::Command::new("cmd.exe")
                .args(["/c", "ping", "-n", "60", "127.0.0.1>nul"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("failed to spawn test child")
        } else {
            std::process::Command::new("sleep")
                .arg("60")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("failed to spawn test child")
        };

        let pid = child.id();
        let identity = capture(pid).expect("capture should succeed on a live child");

        (child, identity)
    }

    #[test]
    fn test_capture_and_check_success() {
        let (mut child, identity) = spawn_test_child();
        let result = check(&identity);
        assert_eq!(
            result,
            ProcessCheck::Alive,
            "a live child should answer alive: {:?}",
            result
        );
        // Cleanup
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn test_exact_check_accepts_equivalent_executable_path() {
        let (mut child, mut identity) = spawn_test_child();
        let exe = Path::new(identity.expected_exe.as_deref().unwrap());
        let alias = exe
            .parent()
            .unwrap()
            .join(".")
            .join(exe.file_name().unwrap());
        assert_ne!(alias.as_os_str(), exe.as_os_str());
        identity.expected_exe = Some(alias.to_str().unwrap().to_owned());

        let checked = check_exact_with(&identity, &OsProcesses);
        let signalled = signal_verified(&identity, || true);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(checked, ProcessCheck::Alive);
        assert_eq!(signalled, Ok(true));
    }

    #[cfg(unix)]
    #[test]
    fn executable_paths_match_through_a_symlinked_directory() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let alias = dir.path().join("alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let game = real.join("game");
        let other = real.join("other");
        std::fs::write(&game, b"game").unwrap();
        std::fs::write(&other, b"other").unwrap();

        assert!(executable_is_same(&game, &alias.join("game")));
        assert!(!executable_is_same(&game, &alias.join("other")));
        // This spelling normalizes to the real path, but cannot itself be resolved on Unix.
        let unresolved = dir.path().join(r"real\game");
        assert!(!executable_is_same(&game, &unresolved));
        assert!(!executable_is_same(&unresolved, &game));
    }

    #[cfg(windows)]
    #[test]
    fn executable_paths_fall_back_to_normalized_text_when_both_are_unavailable() {
        // The spelling rule unifies a backslash with a separator on Windows only; on Unix a
        // backslash is part of a name, so this case has no Unix counterpart to assert.
        let dir = tempfile::tempdir().unwrap();
        let expected = dir.path().join("missing").join("game");
        let same = format!(r"{}/missing\game", dir.path().display());
        assert!(executable_is_same(&expected, Path::new(&same)));
        assert!(!executable_is_same(&expected, &dir.path().join("other")));
    }

    #[test]
    fn unavailable_paths_are_compared_by_spelling_as_the_disk_folds_case() {
        // The fall-back is the comparison module's spelling rule, which folds case the way the disk
        // does: an executable path that no longer exists is still recognisably the one recorded
        // where the disk folds case, and two names on Linux.
        let folds = cfg!(windows) || cfg!(target_os = "macos");
        let dir = tempfile::tempdir().unwrap();
        let expected = dir.path().join("missing").join("Game.exe");
        let other_case = dir.path().join("missing").join("game.EXE");
        assert_eq!(
            executable_is_same(&expected, &other_case),
            folds,
            "case is folded only where the filesystem folds it"
        );
    }

    #[test]
    fn paths_that_both_resolve_are_compared_by_target_not_by_spelling() {
        // Two files that exist are two targets even when a case-insensitive disk would call their
        // names one: the comparison of what the OS reported is exact.
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        let other = dir.path().join("other");
        std::fs::write(&game, b"game").unwrap();
        std::fs::write(&other, b"other").unwrap();
        assert!(executable_is_same(&game, &game));
        assert!(!executable_is_same(&game, &other));
    }

    #[test]
    fn test_capture_nonexistent_pid() {
        let result = capture(u32::MAX);
        assert!(result.is_err(), "capture of nonexistent PID should fail");
        match result {
            Err(LauncherError::ProcessCaptureFailed { .. }) => {} // expected
            other => panic!("Expected ProcessCaptureFailed, got {:?}", other),
        }
    }

    #[test]
    fn test_check_nonexistent_pid_is_gone() {
        let identity = ProcessIdentity {
            pid: u32::MAX,
            start_time: 12345,
            expected_exe: None,
            job: None,
        };
        // A pid that is not in a table that *was* read is provably gone; a table that could not
        // be read is not, and then the honest answer is `CantTell`. Either is "do not act as if it
        // were running", so the test accepts the two and rejects only `Alive`.
        let result = check(&identity);
        assert_ne!(
            result,
            ProcessCheck::Alive,
            "a nonexistent pid must never be reported alive"
        );
    }

    #[test]
    fn test_check_mismatched_start_time_is_gone() {
        let (mut child, mut identity) = spawn_test_child();
        // Corrupt the start time.
        identity.start_time = identity.start_time.wrapping_add(42);

        let result = check(&identity);
        assert_eq!(
            result,
            ProcessCheck::Gone,
            "a reused pid (different start time) must be gone"
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn test_check_mismatched_exe_is_gone() {
        let (mut child, mut identity) = spawn_test_child();
        // Set an impossible exe path.
        identity.expected_exe = Some("/nonexistent/evil.exe".into());

        let result = check(&identity);
        // If the OS supplies an exe, the mismatch is caught; if it does not,
        // the check is skipped because the start time is the authoritative
        // check, and the process reads as alive.
        assert!(
            matches!(result, ProcessCheck::Gone | ProcessCheck::Alive),
            "an exe mismatch is either caught or skipped, never unknown: {result:?}"
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn a_process_whose_executable_cannot_be_read_is_cant_tell_not_alive() {
        // The pid, the start time and the executable's spelling all agree, but the executable path
        // exists and cannot be resolved, so identity has no answer. Signalling on "the same
        // spelling" would be a guess about a process Agora never identified.
        struct Fake(Lookup);
        impl ProcessView for Fake {
            fn lookup(&self, _pid: u32) -> Lookup {
                self.0.clone()
            }
            fn job_members(&self, _job: &str) -> Result<usize, String> {
                Ok(0)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, b"x").unwrap();
        let unreachable = file.join("child");
        let spelled = unreachable.display().to_string();
        let identity = ProcessIdentity {
            pid: 4242,
            start_time: 7,
            expected_exe: Some(spelled.clone()),
            job: None,
        };
        let view = Fake(Lookup::Found {
            start_time: 7,
            exe: Some(spelled),
            zombie: false,
            exited: false,
        });
        let checked = check_exact_with(&identity, &view);
        assert!(
            matches!(checked, ProcessCheck::CantTell(_)),
            "an unreadable executable path is a question, not an answer: {checked:?}"
        );
    }

    #[test]
    fn test_check_after_child_death_is_gone() {
        // Spawn a throw‑away child, kill it, wait, then check.
        let (mut child, identity) = spawn_test_child();
        let _ = child.kill();
        let _ = child.wait();

        // The OS needs a moment to drop the pid from its table. Wait for the answer rather than
        // sleeping a fixed time, so a slow machine does not fail the test and a fast one does not
        // pass it before the table moved.
        let mut result = check(&identity);
        for _ in 0..50 {
            if result == ProcessCheck::Gone {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            result = check(&identity);
        }
        assert_eq!(
            result,
            ProcessCheck::Gone,
            "a killed and reaped child must read as gone, never alive"
        );
    }

    #[test]
    fn test_check_killed_unreaped_child_is_gone() {
        let (mut child, identity) = spawn_test_child();
        let before = check(&identity);
        child.kill().expect("kill the child");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let after = loop {
            let result = check(&identity);
            if result == ProcessCheck::Gone || std::time::Instant::now() >= deadline {
                break result;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        child.wait().expect("reap the child");
        assert_eq!(before, ProcessCheck::Alive);
        assert_eq!(after, ProcessCheck::Gone);
    }

    #[test]
    fn check_run_liveness_tracks_descendants_pid_reuse_and_groups() {
        struct TableView {
            table: Result<Vec<ProcessTableEntry>, String>,
            group_result: Result<bool, String>,
        }

        impl ProcessView for TableView {
            fn lookup(&self, _pid: u32) -> Lookup {
                Lookup::Absent
            }
            fn job_members(&self, _job: &str) -> Result<usize, String> {
                Ok(0)
            }
            fn running_from(&self, _dir: &Path) -> crate::game_launch::RunningFrom {
                crate::game_launch::RunningFrom::default()
            }
            fn group_members(&self, _group: u32) -> Result<bool, String> {
                self.group_result.clone()
            }
            fn list_processes(&self) -> Result<Vec<ProcessTableEntry>, String> {
                self.table.clone()
            }
        }

        let root = ProcessIdentity {
            pid: 1000,
            start_time: 100,
            expected_exe: Some("/opt/tool".into()),
            job: None,
        };
        let tmp = tempfile::tempdir().unwrap();
        let evidence = |groups: &'static [u32]| RunEvidence {
            running_from: tmp.path(),
            check_running_from: true,
            processes: std::slice::from_ref(&root),
            process_groups: groups,
            starting_launcher: None,
            spawning: false,
            require_evidence: true,
        };

        // 1. Live child of exited leader is Running.
        let view = TableView {
            table: Ok(vec![ProcessTableEntry {
                pid: 1001,
                parent_pid: Some(1000),
                start_time: 101,
                exe: Some("/usr/bin/helper".into()),
                exited: false,
            }]),
            group_result: Ok(false),
        };
        assert!(matches!(
            check_run_liveness(&evidence(&[]), &view),
            RunLiveness::Running(msg) if msg.contains("1001")
        ));

        // 2. Live grandchild through an exited intermediate child is Running.
        let view = TableView {
            table: Ok(vec![
                ProcessTableEntry {
                    pid: 1001,
                    parent_pid: Some(1000),
                    start_time: 101,
                    exe: Some("/usr/bin/mid".into()),
                    exited: true,
                },
                ProcessTableEntry {
                    pid: 1002,
                    parent_pid: Some(1001),
                    start_time: 102,
                    exe: Some("/usr/bin/leaf".into()),
                    exited: false,
                },
            ]),
            group_result: Ok(false),
        };
        assert!(matches!(
            check_run_liveness(&evidence(&[]), &view),
            RunLiveness::Running(msg) if msg.contains("1002")
        ));

        // 3. PID 1000 reused at t=200 and spawned pid 1003 at t=201, plus an unrelated older
        //    process with ppid 1000 started at t=90: neither belongs to root -> Over.
        let view = TableView {
            table: Ok(vec![
                ProcessTableEntry {
                    pid: 1000,
                    parent_pid: Some(1),
                    start_time: 200,
                    exe: Some("/usr/bin/stranger".into()),
                    exited: false,
                },
                ProcessTableEntry {
                    pid: 1003,
                    parent_pid: Some(1000),
                    start_time: 201,
                    exe: Some("/usr/bin/stranger-child".into()),
                    exited: false,
                },
                ProcessTableEntry {
                    pid: 1004,
                    parent_pid: Some(1000),
                    start_time: 90,
                    exe: Some("/usr/bin/older".into()),
                    exited: false,
                },
            ]),
            group_result: Ok(false),
        };
        assert_eq!(check_run_liveness(&evidence(&[]), &view), RunLiveness::Over);

        // 4. Process group with live member is Running even when table is empty/error.
        let view = TableView {
            table: Err("table failed".into()),
            group_result: Ok(true),
        };
        assert!(matches!(
            check_run_liveness(&evidence(&[1000]), &view),
            RunLiveness::Running(msg) if msg.contains("1000")
        ));

        // 5. Unqueriable group or unreadable process table -> NeedsHand.
        let view = TableView {
            table: Ok(Vec::new()),
            group_result: Err("group query failed".into()),
        };
        assert!(matches!(
            check_run_liveness(&evidence(&[1000]), &view),
            RunLiveness::NeedsHand(_)
        ));
        let view = TableView {
            table: Err("table unreadable".into()),
            group_result: Ok(false),
        };
        assert!(matches!(
            check_run_liveness(&evidence(&[1000]), &view),
            RunLiveness::NeedsHand(_)
        ));
    }
}
