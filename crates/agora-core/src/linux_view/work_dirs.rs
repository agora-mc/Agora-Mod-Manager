use std::fs;
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use nix::fcntl::{self, OFlag};
use nix::sys::stat::{self, Mode};
use nix::unistd::geteuid;

/// Sweep dead wrappers' work folders. Only a tool run holding its instance guard and prefix
/// lock may also sweep `tool-view-*`.
pub(crate) fn sweep(instance: &Path, include_tool_views: bool, mut warn: impl FnMut(&str)) {
    let entries = match fs::read_dir(instance) {
        Ok(entries) => entries,
        Err(error) => {
            warn(&warning(instance, &error));
            return;
        }
    };
    for entry in entries {
        let result = entry.and_then(|entry| {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return Ok(());
            };
            let stale = if let Some(owner) = name.strip_prefix("view-work.") {
                let pid = owner
                    .split('-')
                    .next()
                    .and_then(|id| id.parse::<u32>().ok());
                pid.is_some_and(|pid| pid > 0 && !owner_alive(pid))
            } else {
                include_tool_views && name.starts_with("tool-view-")
            };
            if !stale {
                return Ok(());
            }
            let kind = entry.file_type()?;
            if kind.is_dir() || kind.is_symlink() {
                let path = entry.path();
                if let Err(error) = remove(&path) {
                    warn(&warning(&path, &error));
                }
            }
            Ok(())
        });
        if let Err(error) = result {
            if error.kind() != ErrorKind::NotFound {
                warn(&warning(instance, &error));
            }
        }
    }
}

/// Whether the wrapper that named a `view-work.<pid>` folder may still be running. Any live
/// process with that pid counts, whatever its program is called: deleting a work folder under a
/// mounted game view breaks the running session, and Agora runs under more names than one (an
/// AppImage, a renamed binary). A reused pid only keeps a small empty folder until it exits.
fn owner_alive(pid: u32) -> bool {
    match fs::symlink_metadata(format!("/proc/{pid}")) {
        Ok(_) => true,
        Err(error) => error.kind() != ErrorKind::NotFound,
    }
}

pub(super) fn warning(path: &Path, error: &io::Error) -> String {
    format!(
        "Could not clean up a Linux view at '{}': {error}",
        path.display()
    )
}

pub(super) fn remove(path: &Path) -> io::Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            // Overlayfs creates a mode-000 `work` inside its workdir. For a tool the workdir
            // itself is `tool-view-*/work`; for a game it is the top-level `view-work.*`.
            // Use directory descriptors to avoid chmod through any symlink in these paths.
            let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
            if let Ok(root) = fcntl::open(path, flags, Mode::empty()) {
                make_removable(&root)?;
                if let Ok(work) = fcntl::openat(&root, "work", flags, Mode::empty()) {
                    make_removable(&work)?;
                    if let Ok(inner) = fcntl::openat(&work, "work", flags, Mode::empty()) {
                        make_removable(&inner)?;
                    }
                }
            }
            fs::remove_dir_all(path)
        }
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn make_removable(dir: &impl std::os::fd::AsFd) -> io::Result<()> {
    let metadata = stat::fstat(dir)?;
    if metadata.st_uid == geteuid().as_raw() && metadata.st_mode & 0o700 != 0o700 {
        // The fd was opened with O_PATH so even a mode-000 directory can be identified.
        let path = format!("/proc/self/fd/{}", dir.as_fd().as_raw_fd());
        fs::set_permissions(path, fs::Permissions::from_mode(metadata.st_mode | 0o700))?;
    }
    Ok(())
}
