use std::io;
use std::path::PathBuf;
use std::process::Command;

use agora_core::app_paths::AppPaths;
use agora_core::game_user_files::watcher::{self, Session};

pub(crate) fn start(paths: &AppPaths, session: &Session) -> io::Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--data-dir")
        .arg(paths.root())
        .arg("watch-user-files")
        .arg(serde_json::to_string(session)?);
    watcher::start_detached(command, paths, session)
}

pub(crate) fn run(data_dir: Option<PathBuf>, target: &str) -> bool {
    let session = match serde_json::from_str(target) {
        Ok(session) => session,
        Err(error) => {
            eprintln!("User-files watcher could not read its session: {error}");
            return false;
        }
    };
    let paths = data_dir.map_or_else(AppPaths::platform_default, AppPaths::from_root);
    watcher::run(paths, &session, super::build_game_registry())
}
