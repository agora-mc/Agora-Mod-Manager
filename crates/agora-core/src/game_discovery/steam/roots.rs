//! Automatically found Steam roots, and the extra ones the player connected, kept in
//! `steam-roots.json` under the data root beside `game-folders.json`.

use std::path::{Path, PathBuf};

use agora_game_api::path::absolute_host_path;
use serde::{Deserialize, Serialize};

use crate::app_paths::AppPaths;
use crate::error::{LauncherError, LauncherResult};
use crate::error_code::ErrorCode;
use crate::game_discovery::platform;
use crate::game_user_files::paths_eq_exact;

/// The file under the data root that lists the Steam roots the player connected.
pub const ROOTS_FILE: &str = "steam-roots.json";
const ROOTS_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct RootsFile {
    version: u32,
    roots: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RootSource {
    Found,
    Connected,
}

#[derive(Debug, Serialize)]
pub struct RootStatus {
    pub path: PathBuf,
    pub source: RootSource,
    pub valid: bool,
    pub sandbox_warning: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SandboxedSteam {
    Snap,
    Flatpak,
}

impl SandboxedSteam {
    pub(crate) fn at(root: &Path, home: Option<&Path>) -> Option<Self> {
        let home = home?;
        let classify = |root: &Path, home: &Path| {
            [
                ("snap/steam", Self::Snap),
                (".snap/data/steam", Self::Snap),
                (".var/app/com.valvesoftware.Steam", Self::Flatpak),
            ]
            .into_iter()
            .find_map(|(layout, package)| {
                let sandbox = home.join(layout);
                root.ancestors()
                    .any(|ancestor| paths_eq_exact(ancestor, &sandbox))
                    .then_some(package)
            })
        };
        match (root.canonicalize(), home.canonicalize()) {
            (Ok(root), Ok(home)) => classify(&root, &home),
            _ => classify(root, home),
        }
    }

    pub(crate) fn warning(self) -> String {
        let package = match self {
            Self::Snap => "Snap",
            Self::Flatpak => "Flatpak",
        };
        format!(
            "This Steam is the {package} version, which runs games in a sandbox Agora's wrapper can't reach yet. Install Steam from Valve's package (on Ubuntu: `sudo apt install steam-installer`), or use the other-launcher route."
        )
    }
}

impl RootStatus {
    fn new(path: PathBuf, source: RootSource, home: Option<&Path>) -> Self {
        Self {
            valid: valid_root(&path),
            sandbox_warning: SandboxedSteam::at(&path, home).map(SandboxedSteam::warning),
            path,
            source,
        }
    }
}

/// A connected Steam client must have its config directory and a library list file.
fn valid_root(root: &Path) -> bool {
    root.join("config").is_dir() && root.join("steamapps/libraryfolders.vdf").is_file()
}

pub(crate) fn same_directory(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => paths_eq_exact(&a, &b),
        _ => false,
    }
}

fn same_root(a: &Path, b: &Path) -> bool {
    paths_eq_exact(a, b) || same_directory(a, b)
}

pub(crate) fn unique_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique = Vec::new();
    for root in roots {
        if !unique
            .iter()
            .any(|previous: &PathBuf| same_root(previous, &root))
        {
            unique.push(root);
        }
    }
    unique
}

fn roots_file(paths: &AppPaths) -> PathBuf {
    paths.root().join(ROOTS_FILE)
}

/// The roots the player connected. No file means none; a file that cannot be read or is damaged is
/// an error, never "none", so a Steam the player connected is not silently dropped.
fn read_connected(paths: &AppPaths) -> LauncherResult<Vec<PathBuf>> {
    let path = roots_file(paths);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(storage_error(format!("{}: {error}", path.display()))),
    };
    let file: RootsFile = serde_json::from_slice(&bytes).map_err(|error| {
        storage_error(format!(
            "{} is damaged ({error}). Fix or delete the file; Agora will not guess which Steam you connected",
            path.display()
        ))
    })?;
    if file.version != ROOTS_VERSION {
        return Err(storage_error(format!(
            "{} is version {}, which this Agora does not read",
            path.display(),
            file.version
        )));
    }
    if file
        .roots
        .iter()
        .any(|root| absolute_host_path(root).is_none())
    {
        return Err(storage_error(format!(
            "{} lists a Steam root that is not an absolute path",
            path.display()
        )));
    }
    Ok(file.roots)
}

/// Write the list through a synced temp file and a rename, so a crash leaves the old list or the
/// new one, never half of one.
fn save_connected(paths: &AppPaths, roots: Vec<PathBuf>) -> LauncherResult<()> {
    use std::io::Write;
    let path = roots_file(paths);
    let root = paths.root();
    std::fs::create_dir_all(root).map_err(storage_error)?;
    let bytes = serde_json::to_vec_pretty(&RootsFile {
        version: ROOTS_VERSION,
        roots,
    })
    .map_err(storage_error)?;
    let tmp = root.join(format!(
        "{ROOTS_FILE}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &path)
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(storage_error(format!("{}: {error}", path.display())));
    }
    Ok(())
}

pub fn status(paths: &AppPaths) -> LauncherResult<Vec<RootStatus>> {
    let connected = read_connected(paths)?;
    let home = dirs::home_dir();
    let mut status: Vec<RootStatus> = platform::find_steam_roots()
        .into_iter()
        .map(|path| RootStatus::new(path, RootSource::Found, home.as_deref()))
        .collect();
    for path in connected {
        let entry = RootStatus::new(path, RootSource::Connected, home.as_deref());
        if let Some(previous) = status
            .iter_mut()
            .find(|previous| same_root(&previous.path, &entry.path))
        {
            *previous = entry;
        } else {
            status.push(entry);
        }
    }
    Ok(status)
}

pub(crate) fn active(paths: &AppPaths) -> LauncherResult<Vec<PathBuf>> {
    with_connected(paths, platform::find_steam_roots())
}

pub(crate) fn with_connected(
    paths: &AppPaths,
    mut found: Vec<PathBuf>,
) -> LauncherResult<Vec<PathBuf>> {
    found.extend(
        read_connected(paths)?
            .into_iter()
            .filter(|root| valid_root(root)),
    );
    Ok(unique_roots(found))
}

pub fn connect(paths: &AppPaths, folder: &Path) -> LauncherResult<()> {
    let root = folder
        .canonicalize()
        .map_err(|error| invalid_root(folder, error))?;
    if !valid_root(&root) {
        return Err(invalid_root(
            folder,
            "expected a config directory and a steamapps/libraryfolders.vdf file",
        ));
    }
    edit_roots(paths, |roots| {
        if !roots.iter().any(|existing| same_root(existing, &root)) {
            roots.push(root);
        }
        Ok(())
    })
}

pub fn disconnect(paths: &AppPaths, folder: &Path) -> LauncherResult<()> {
    edit_roots(paths, |roots| {
        let Some(index) = roots.iter().position(|root| same_root(root, folder)) else {
            return Err(refused(
                ErrorCode::GameFolderNotListed,
                format!("Steam is not connected at '{}'.", folder.display()),
            ));
        };
        roots.remove(index);
        Ok(())
    })
}

fn edit_roots(
    paths: &AppPaths,
    edit: impl FnOnce(&mut Vec<PathBuf>) -> LauncherResult<()>,
) -> LauncherResult<()> {
    let mut roots = read_connected(paths)?;
    edit(&mut roots)?;
    save_connected(paths, roots)
}

fn invalid_root(folder: &Path, reason: impl std::fmt::Display) -> LauncherError {
    refused(
        ErrorCode::GameFolderInvalid,
        format!(
            "'{}' is not a usable Steam root: {reason}.",
            folder.display()
        ),
    )
}

fn storage_error(error: impl std::fmt::Display) -> LauncherError {
    refused(
        ErrorCode::Db,
        format!("Could not read or save the Steam roots you connected: {error}"),
    )
}

fn refused(code: ErrorCode, message: String) -> LauncherError {
    LauncherError::Generic {
        code: code.as_str().to_owned(),
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layouts a packaged Steam keeps its client in: Snap under `~/snap/steam/<rev>` (every
    /// revision, not one number) or `~/.snap/data/steam`, Flatpak under its app id.
    #[test]
    fn a_root_inside_a_snap_or_flatpak_home_is_that_package() {
        let home = tempfile::tempdir().unwrap();
        for (layout, package) in [
            ("snap/steam/123/.local/share/Steam", SandboxedSteam::Snap),
            ("snap/steam/common/.steam/steam", SandboxedSteam::Snap),
            (
                ".snap/data/steam/common/.local/share/Steam",
                SandboxedSteam::Snap,
            ),
            (
                ".var/app/com.valvesoftware.Steam/data/Steam",
                SandboxedSteam::Flatpak,
            ),
        ] {
            let root = home.path().join(layout);
            assert_eq!(
                SandboxedSteam::at(&root, Some(home.path())),
                Some(package),
                "{layout}"
            );
        }
    }

    /// A native Steam is not a packaged one, whatever a folder further up is called, and with no
    /// home to compare against the answer is "not sandboxed" rather than a guess.
    #[test]
    fn a_native_root_is_not_sandboxed() {
        let home = tempfile::tempdir().unwrap();
        for layout in [
            ".local/share/Steam",
            ".steam/steam",
            "archives/snap/steam/common/.local/share/Steam",
            ".var/app/com.valvesoftware.Steam-old/data/Steam",
        ] {
            assert_eq!(
                SandboxedSteam::at(&home.path().join(layout), Some(home.path())),
                None,
                "{layout}"
            );
        }
        let snap = home.path().join("snap/steam/123/.local/share/Steam");
        assert_eq!(SandboxedSteam::at(&snap, None), None);
    }

    /// What `games steam status` and the settings panel print for a sandboxed root.
    #[test]
    fn a_sandboxed_root_status_names_the_package_and_what_to_do() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("snap/steam/123/.local/share/Steam");
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::create_dir_all(root.join("steamapps")).unwrap();
        std::fs::write(root.join("steamapps/libraryfolders.vdf"), b"x").unwrap();

        let status = RootStatus::new(root.clone(), RootSource::Found, Some(home.path()));
        assert!(status.valid);
        let warning = status.sandbox_warning.expect("a Snap root says so");
        assert!(
            warning.contains("This Steam is the Snap version"),
            "{warning}"
        );
        assert!(
            warning.contains("runs games in a sandbox Agora's wrapper can't reach yet"),
            "{warning}"
        );
        assert!(
            warning.contains("sudo apt install steam-installer"),
            "{warning}"
        );
        assert!(warning.contains("other-launcher route"), "{warning}");

        let native = RootStatus::new(
            home.path().join(".local/share/Steam"),
            RootSource::Found,
            Some(home.path()),
        );
        assert_eq!(native.sandbox_warning, None);
    }
}
