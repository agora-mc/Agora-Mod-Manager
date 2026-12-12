use std::io;
use std::path::PathBuf;
use std::process::Command;

use agora_core::app_paths::AppPaths;
use agora_core::game_user_files::watcher::{self, Session};

const FLAG: &str = "--watch-user-files";

pub(crate) fn start(paths: &AppPaths, session: &Session) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let target = serde_json::to_string(session)?;
    let command = if let Some(cli) = crate::commands::bundled_cli_executable(&exe) {
        let mut command = Command::new(cli);
        command
            .arg("--data-dir")
            .arg(paths.root())
            .arg("watch-user-files")
            .arg(target);
        command
    } else {
        let mut command = Command::new(exe);
        command.arg(FLAG).arg(paths.root()).arg(target);
        command
    };
    watcher::start_detached(command, paths, session)
}

/// A development or standalone app can watch its own session without starting Tauri.
pub(crate) fn run_if_requested() -> Option<bool> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.as_os_str() != FLAG {
        return None;
    }
    let Some((root, target)) = args.next().zip(args.next()) else {
        eprintln!("User-files watcher needs a data directory and session.");
        return Some(false);
    };
    let session = match serde_json::from_str(&target.to_string_lossy()) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("User-files watcher could not read its session: {error}");
            return Some(false);
        }
    };
    let paths = AppPaths::from_root(PathBuf::from(root));
    Some(watcher::run(paths, &session, super::build_game_registry()))
}
