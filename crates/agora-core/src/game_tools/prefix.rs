//! Detect and, with consent, end processes in the recorded Proton prefix.

use std::ffi::OsStr;
use std::fs;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

use nix::libc as c;

use super::{GameDefinition, ToolError};

struct Process {
    pid: i32,
    fd: OwnedFd,
    name: String,
    game: bool,
    wrapper: bool,
}

fn env_path<'a>(environment: &'a [u8], key: &[u8]) -> Option<&'a Path> {
    environment.split(|byte| *byte == 0).find_map(|entry| {
        entry
            .strip_prefix(key)
            .map(|value| Path::new(OsStr::from_bytes(value)))
    })
}

fn matches_path(path: &Path, expected: &Path) -> bool {
    path.is_absolute()
        && (path == expected || path.canonicalize().is_ok_and(|path| path == expected))
}

fn program_name(argument: &str) -> &str {
    let unquoted = argument.trim_matches('"');
    unquoted.rsplit(['/', '\\']).next().unwrap_or(unquoted)
}

fn live(fd: &OwnedFd) -> bool {
    let mut poll = c::pollfd {
        fd: fd.as_raw_fd(),
        events: c::POLLIN,
        revents: 0,
    };
    loop {
        let ready = unsafe { c::poll(&mut poll, 1, 0) };
        if ready >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(c::EINTR) {
            return ready == 0;
        }
    }
}

fn inspect(
    process: &Path,
    prefix: &Path,
    uid: u32,
    game: Option<&GameDefinition>,
) -> Option<(String, bool, bool)> {
    let status = fs::read(process.join("status")).ok()?;
    let status = String::from_utf8_lossy(&status);
    let uids = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
    if !uids.split_whitespace().all(|id| id.parse() == Ok(uid)) {
        return None;
    }
    let environment = fs::read(process.join("environ")).ok()?;
    let wine = env_path(&environment, b"WINEPREFIX=");
    if wine.is_some_and(|path| !matches_path(path, prefix)) {
        return None;
    }
    let cmdline = fs::read(process.join("cmdline")).ok()?;
    let arguments = String::from_utf8_lossy(&cmdline);
    let args: Vec<_> = arguments
        .split('\0')
        .filter(|arg| !arg.is_empty())
        .collect();
    let program = *args.first()?;
    // Proton sets WINEPREFIX for Wine, but the waiting Python and runtime wrappers start before
    // that variable exists. Match their tool/game operand and Steam's exact compatdata path.
    let wrapped = args.windows(3).find_map(|parts| {
        (program_name(parts[0]) == "proton" && matches!(parts[1], "waitforexitandrun" | "run"))
            .then_some(parts[2])
    });
    let wrapper = wrapped.is_some();
    let matches = wine.is_some()
        || wrapper
            && env_path(&environment, b"STEAM_COMPAT_DATA_PATH=").is_some_and(|path| {
                prefix
                    .parent()
                    .is_some_and(|parent| matches_path(path, parent))
            });
    if !matches {
        return None;
    }
    let name = program_name(wrapped.unwrap_or(program));
    let comm = status.lines().find_map(|line| line.strip_prefix("Name:\t"));
    let is_game = game.is_some_and(|game| {
        std::iter::once(name).chain(comm).any(|name| {
            crate::game_wrap::is_game_executable_arg(name, game)
                || game
                    .session
                    .processes
                    .iter()
                    .any(|exe| exe.eq_ignore_ascii_case(name))
                || game.launch_alternatives.iter().any(|alternative| {
                    match &alternative.executable {
                        agora_game_api::GamePath::Runtime { path } => {
                            program_name(path.as_str()).eq_ignore_ascii_case(name)
                        }
                        _ => false,
                    }
                })
        })
    });
    let name: String = name.chars().filter(|ch| !ch.is_control()).collect();
    Some((name, is_game, wrapper))
}

fn scan(prefix: &Path, game: Option<&GameDefinition>) -> std::io::Result<Vec<Process>> {
    let uid = unsafe { c::geteuid() };
    let mut matches = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == std::process::id() as i32 {
            continue;
        }
        let path = entry.path();
        if inspect(&path, prefix, uid, game).is_none() {
            continue;
        }
        // Establish identity before re-reading the process. A recycled PID cannot be signalled
        // through an older pidfd.
        let fd = match crate::linux_view::supervisor::pidfd(pid) {
            Ok(fd) => fd,
            Err(error) if error.raw_os_error() == Some(c::ESRCH) => continue,
            Err(error) => return Err(error),
        };
        if let Some((name, game, wrapper)) = inspect(&path, prefix, uid, game) {
            if live(&fd) {
                matches.push(Process {
                    pid,
                    fd,
                    name,
                    game,
                    wrapper,
                });
            }
        }
    }
    Ok(matches)
}

fn wait(processes: &[Process]) {
    let until = Instant::now() + Duration::from_secs(1);
    while processes.iter().any(|process| live(&process.fd)) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn signal(
    processes: &[Process],
    prefix: &Path,
    game: &GameDefinition,
    signal: i32,
) -> Result<(), ToolError> {
    for process in processes.iter().filter(|process| live(&process.fd)) {
        let path = Path::new("/proc").join(process.pid.to_string());
        let Some((_, is_game, _)) = inspect(&path, prefix, unsafe { c::geteuid() }, Some(game))
        else {
            continue;
        };
        if is_game {
            return Err(game_running(game));
        }
        let result = unsafe {
            c::syscall(
                c::SYS_pidfd_send_signal,
                process.fd.as_raw_fd(),
                signal,
                std::ptr::null::<c::siginfo_t>(),
                0u32,
            )
        };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(c::ESRCH) {
                return Err(ToolError::Other(format!(
                    "Could not end {}. {error}",
                    process.name
                )));
            }
        }
    }
    Ok(())
}

fn game_running(game: &GameDefinition) -> ToolError {
    ToolError::Invalid(format!(
        "{} is running. Close it before running a tool.",
        game.name
    ))
}

fn busy(processes: &[Process], game: &GameDefinition) -> ToolError {
    if processes.iter().any(|process| process.game) {
        return game_running(game);
    }
    let names = processes
        .iter()
        .map(|process| process.name.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let verb = if names.len() == 1 { "is" } else { "are" };
    let names = names.into_iter().collect::<Vec<_>>().join(", ");
    ToolError::BusyPrefix {
        message: format!(
            "{names} {verb} still running in the {} Proton prefix.",
            game.name
        ),
    }
}

/// The caller holds Agora's prefix lock and has checked the recorded game session.
pub(super) fn check(
    prefix: &Path,
    game: &GameDefinition,
    end_running: bool,
) -> Result<(), ToolError> {
    let processes = scan(prefix, Some(game))?;
    if processes.is_empty() {
        return Ok(());
    }
    if !end_running || processes.iter().any(|process| process.game) {
        return Err(busy(&processes, game));
    }
    // End queued Proton launches before their wineserver -w can unblock and run the old tool.
    let (wrappers, wine): (Vec<_>, Vec<_>) =
        processes.into_iter().partition(|process| process.wrapper);
    signal(&wrappers, prefix, game, c::SIGKILL)?;
    wait(&wrappers);
    if wrappers.iter().any(|process| live(&process.fd)) {
        return Err(busy(&wrappers, game));
    }
    signal(&wine, prefix, game, c::SIGTERM)?;
    wait(&wine);
    signal(&wine, prefix, game, c::SIGKILL)?;
    wait(&wine);
    let remaining = scan(prefix, Some(game))?;
    if remaining.is_empty() {
        Ok(())
    } else {
        Err(busy(&remaining, game))
    }
}

pub(super) fn is_busy(prefix: &Path) -> std::io::Result<bool> {
    Ok(!scan(prefix, None)?.is_empty())
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;

    use super::*;

    #[test]
    fn linux_tool_lifetime_filters_a_different_uid() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("status"), "Uid:\t1001\t1001\t1001\t1001\n").unwrap();
        fs::write(temp.path().join("environ"), b"WINEPREFIX=/test/pfx\0").unwrap();
        fs::write(temp.path().join("cmdline"), b"Pandora.exe\0").unwrap();
        let prefix = Path::new("/test/pfx");
        assert!(inspect(temp.path(), prefix, 1000, None).is_none());
        assert_eq!(
            inspect(temp.path(), prefix, 1001, None).unwrap().0,
            "Pandora.exe"
        );
    }

    #[test]
    fn linux_tool_lifetime_finds_proton_waiting_to_enter_the_prefix() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("status"), "Uid:\t1001\t1001\t1001\t1001\n").unwrap();
        fs::write(
            temp.path().join("cmdline"),
            b"python3\0/Steam/Proton/proton\0waitforexitandrun\0Z:\\Tools\\Pandora.exe\0",
        )
        .unwrap();
        let environ = temp.path().join("environ");
        let prefix = Path::new("/test/compatdata/pfx");
        fs::write(&environ, b"STEAM_COMPAT_DATA_PATH=/test/compatdata\0").unwrap();
        assert_eq!(
            inspect(temp.path(), prefix, 1001, None),
            Some(("Pandora.exe".into(), false, true)),
        );
        fs::write(
            environ,
            b"STEAM_COMPAT_DATA_PATH=/test/compatdata\0WINEPREFIX=/elsewhere/pfx\0",
        )
        .unwrap();
        assert!(inspect(temp.path(), prefix, 1001, None).is_none());
    }

    // Root can read both users' environments. The caller UID filter must still apply.
    #[test]
    fn linux_tool_lifetime_leaves_other_users_process_alone_as_root() {
        if unsafe { c::geteuid() } != 0 {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().canonicalize().unwrap();
        let mut other = std::process::Command::new("sleep")
            .arg0("Pandora.exe")
            .arg("60")
            .uid(65534)
            .gid(65534)
            .env("WINEPREFIX", &prefix)
            .spawn()
            .unwrap();
        let found = scan(&prefix, None);
        let was_running = other.try_wait();
        let _ = other.kill();
        let _ = other.wait();
        assert!(found.unwrap().is_empty());
        assert!(was_running.unwrap().is_none());
    }
}
