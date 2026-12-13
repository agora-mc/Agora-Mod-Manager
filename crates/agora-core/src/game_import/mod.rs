//! Importing an existing Mod Organizer 2 setup (MASTER_SPEC §26.10).
//!
//! An import is read-only on the setup. Every mod folder the chosen profile lists, enabled or not,
//! is stored in the content store as it is on disk ("bytes first"), so a local edit survives and
//! nothing is downloaded. Then an instance is made, pinned to a base for the game's install, and its
//! content layers, generated layers, plugin list, INI copies and saves choice are set from the
//! profile. Nothing is written under the setup, and nothing under the player's Documents unless the
//! caller asks for saves to be copied.
//!
//! The module is split in two: [`mo2`] reads MO2's files and checks their names, and this module
//! decides what they mean for a game and what to store.

pub mod mo2;
pub mod profiles;
pub mod vortex;
pub mod vortex_store;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use agora_game_api::{
    fold_path_case, glob_match, BaseReference, GameDefinition, GameId, RelPath, StoreId, ToolId,
};
use serde::{Deserialize, Serialize};

use crate::content_store::{self, ContentError, ContentSource, Mo2Provenance};
use crate::ctx::Ctx;
use crate::game_base::{BaseMode, BuildOptions, BuildOutcome};
use crate::game_deploy::{self, DeployError};
use crate::game_import::mo2::{Mo2Ini, ModState};
use crate::game_ini;
use crate::game_instance::{self, GameInstanceManifest, InstanceError, SavesChoice};
use crate::game_load_order::{self, LoadOrderError};
use crate::game_plugins::{self, PluginListError};
use crate::game_registry::{GameInventory, IdentifiedInstall, RuntimeResolution};
use crate::game_saves::{self, SavesError};
use crate::game_tools::{self, ToolError};
use crate::game_user_tools;

/// The `overwrite` files that no tool claims become one content layer with this name.
pub const OVERWRITE_LAYER_NAME: &str = "MO2 overwrite";

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("no ModOrganizer.ini at {0}")]
    NoSetup(PathBuf),
    #[error("cannot read {path}: {reason}")]
    Unreadable { path: PathBuf, reason: String },
    #[error("profile '{profile}' is not in this setup (its profiles are in {folder})")]
    NoProfile { profile: String, folder: PathBuf },
    #[error("the profile name '{profile}' is not a folder name: {reason}")]
    BadProfileName { profile: String, reason: String },
    #[error("the setup's game '{0}' matches no game Agora supports (no package names it for Mod Organizer 2)")]
    UnknownGame(String),
    #[error("the setup names no game folder (gamePath is missing from ModOrganizer.ini)")]
    NoGamePath,
    /// The setup's gamePath is not a discovered install. `candidates` are the game's installs
    /// Agora did find (by install id), any of which an import can be pointed at instead.
    #[error("no discovered install of {game} is at {path}{}", no_install_hint(.candidates))]
    NoInstall {
        game: String,
        game_id: GameId,
        path: PathBuf,
        candidates: Vec<String>,
    },
    #[error(
        "no discovered install has the id '{0}'; `agora games list` shows the installs Agora found"
    )]
    NoSuchInstall(String),
    #[error("the install '{install}' is {install_game}, not {game}, so this setup cannot be imported onto it")]
    InstallOfAnotherGame {
        install: String,
        install_game: String,
        game: String,
    },
    #[error(
        "the install at {path} is not identified ({reasons}), so it cannot be pinned to a base"
    )]
    Unidentified { path: PathBuf, reasons: String },
    #[error("this setup and profile were already imported as instance '{instance}'. Give --name to import them again as a new instance")]
    AlreadyImported { instance: String },
    #[error("name at least one profile to import")]
    NoProfiles,
    #[error(
        "this import needs {needed} bytes, but only {free} are free on the content store's drive"
    )]
    NotEnoughSpace { needed: u64, free: u64 },
    #[error("the setup's mod folder cannot be read: {0}")]
    ModsUnreadable(String),
    #[error("the setup has no modlist.txt for profile '{0}'")]
    NoModlist(String),
    #[error("the overwrite folder cannot be read: {0}")]
    OverwriteUnreadable(String),
    #[error("the Vortex state holds no mods (`persistent.mods` is missing), so there is nothing to import")]
    VortexNoMods,
    #[error("the Vortex state names no game Agora supports ({0}); its games are listed by `agora games import vortex scan`")]
    NoVortexGame(String),
    #[error("Vortex has no profile named '{profile}' for {game} (its profiles are listed by `agora games import vortex scan`)")]
    NoVortexProfile { profile: String, game: String },
    #[error("the staging folder Vortex names for {game} is not there: {path}")]
    NoStaging { game: String, path: PathBuf },
    #[error("Vortex never discovered a game folder for {game}; discover the game in Vortex, or add its folder in Agora first")]
    VortexFolderMissing { game: String },
    #[error("{reason}")]
    VortexFolderNotAdded { reason: String },
    #[error("Vortex's game folder for {game} is {path}, which Agora cannot use: {reason}")]
    VortexFolderNotGame {
        game: String,
        path: PathBuf,
        reason: String,
    },
    #[error("Agora could not add Vortex's game folder: {0}")]
    FolderAdd(String),
    #[error("the store cannot say where {game}'s staging folder is: {reason}")]
    BadStagingPath { game: String, reason: String },
    #[error(transparent)]
    VortexStore(#[from] vortex_store::VortexStoreError),
    #[error("cannot store mod '{mod_folder}': {reason}")]
    Store { mod_folder: String, reason: String },
    #[error(transparent)]
    Content(#[from] ContentError),
    #[error(transparent)]
    Instance(#[from] InstanceError),
    #[error(transparent)]
    Deploy(#[from] DeployError),
    #[error(transparent)]
    Tool(#[from] ToolError),
    #[error(transparent)]
    PluginList(#[from] PluginListError),
    #[error(transparent)]
    LoadOrder(#[from] LoadOrderError),
    #[error(transparent)]
    Saves(#[from] SavesError),
    #[error(transparent)]
    Lock(#[from] crate::error::LauncherError),
    #[error(transparent)]
    Ini(#[from] game_ini::IniError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
    /// Setting the new instance up failed, and the half-made instance could not be removed either.
    #[error("{cause}. The half-made instance '{instance_id}' could not be removed ({cleanup}), so it was left behind{}", left_behind_note(.listed, .labelled))]
    CleanupFailed {
        cause: String,
        instance_id: String,
        cleanup: String,
        /// The instance is still in the instance list.
        listed: bool,
        /// Why it could not be labelled incomplete, if it is listed and the label failed.
        labelled: Result<(), String>,
    },
}

fn no_install_hint(candidates: &[String]) -> String {
    if candidates.is_empty() {
        ". Install the game, or point the setup at the folder the game is in; `agora games list` shows what Agora found".into()
    } else {
        format!(
            ". Agora found it at another place: give --install with one of {} to import onto that install",
            candidates.join(", ")
        )
    }
}

fn left_behind_note(listed: &bool, labelled: &Result<(), String>) -> String {
    match (listed, labelled) {
        (false, _) => ". It is no longer in the instance list; its folder can be deleted by hand".into(),
        (true, Ok(())) => format!(
            ". It is listed as \"{INCOMPLETE_LABEL}\": delete it, then import again"
        ),
        (true, Err(why)) => format!(
            ". It is still listed under its own name and could not be labelled incomplete ({why}): delete it, then import again"
        ),
    }
}

/// Added to the name of an import's half-made instance that could not be removed.
pub const INCOMPLETE_LABEL: &str = "(incomplete import)";

/// Recorded on an instance that came from an import, so a second import of the same setup and
/// profile can be refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRecord {
    /// `mo2` for now.
    pub kind: String,
    pub setup: String,
    pub profile: String,
    pub imported_at_unix_ms: i64,
}

// ---------------------------------------------------------------------------
// Finding setups
// ---------------------------------------------------------------------------

/// One MO2 setup found on this machine, without reading its mods.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupFound {
    pub ini_path: PathBuf,
    pub game_name: Option<String>,
    pub profiles: Vec<String>,
    /// Folders in the setup's `mods` folder. `None` when that folder cannot be read.
    pub mod_count: Option<usize>,
    /// Where it was found: the usual place, or the drive it was on.
    pub found_by: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    pub setups: Vec<SetupFound>,
    pub warnings: Vec<String>,
}

/// Look for MO2 setups: the instance folders under `%LOCALAPPDATA%\ModOrganizer`, and a shallow scan
/// of each fixed drive for `ModOrganizer.ini` (to depth 3, skipping `Windows`, `Program Files*` and
/// `$Recycle.Bin`). The mods are not read; only the setup's own folders are listed.
pub fn scan() -> ScanReport {
    let mut report = ScanReport::default();
    let mut seen: HashSet<String> = HashSet::new();
    let mut found: Vec<(PathBuf, String)> = Vec::new();

    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let root = PathBuf::from(local).join("ModOrganizer");
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let ini = entry.path().join("ModOrganizer.ini");
                if ini.is_file() {
                    found.push((ini, "the usual place (ModOrganizer folder)".to_string()));
                }
            }
        }
    }

    for drive in fixed_drives() {
        scan_dir(&drive, 0, &mut found);
    }

    for (ini, how) in found {
        let key = fold_path_case(&ini.to_string_lossy());
        if !seen.insert(key) {
            continue;
        }
        report.setups.push(summarise(&ini, how));
    }
    report.setups.sort_by(|a, b| a.ini_path.cmp(&b.ini_path));
    report
}

/// Summarise one setup the user chose (a `ModOrganizer.ini` path), for the same view a scan gives.
/// Unlike the scan, an unreadable file is an error here, so a chosen setup is never shown as one
/// with no profiles when the real reason is that it could not be read.
pub fn inspect_setup(ini_path: &Path) -> Result<SetupFound, ImportError> {
    if !ini_path.is_file() {
        return Err(ImportError::NoSetup(ini_path.to_path_buf()));
    }
    read_text_optional(ini_path)?;
    Ok(summarise(ini_path, "chosen by you".to_string()))
}

fn summarise(ini_path: &Path, found_by: String) -> SetupFound {
    let text = std::fs::read(ini_path)
        .map(|b| String::from_utf8_lossy(&b).to_string())
        .unwrap_or_default();
    let dir = ini_path.parent().map(Path::to_path_buf).unwrap_or_default();
    let ini = mo2::parse_ini(&text, dir);
    let profiles = list_dirs(&ini.profiles);
    let mod_count = std::fs::read_dir(&ini.mods)
        .ok()
        .map(|rd| rd.flatten().filter(|e| e.path().is_dir()).count());
    SetupFound {
        ini_path: ini_path.to_path_buf(),
        game_name: ini.game_name,
        profiles,
        mod_count,
        found_by,
    }
}

fn list_dirs(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = match std::fs::read_dir(path) {
        Ok(rd) => rd
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

const SCAN_DEPTH: usize = 3;
/// Folders the drive scan does not enter: Windows, the recycle bin, and every `Program Files*`.
const SKIPPED_DIRS: [&str; 2] = ["windows", "$recycle.bin"];

fn scan_dir(dir: &Path, depth: usize, found: &mut Vec<(PathBuf, String)>) {
    let ini = dir.join("ModOrganizer.ini");
    if ini.is_file() {
        found.push((ini, format!("drive scan ({})", dir.display())));
    }
    if depth >= SCAN_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || content_store::is_reparse_point_or_symlink(&path) {
            continue;
        }
        let name = fold_path_case(&entry.file_name().to_string_lossy());
        if SKIPPED_DIRS.contains(&name.as_str()) || name.starts_with("program files") {
            continue;
        }
        scan_dir(&path, depth + 1, found);
    }
}

#[cfg(windows)]
fn fixed_drives() -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    // GetDriveType's DRIVE_FIXED: a hard disk, not removable, network or optical.
    const DRIVE_FIXED: u32 = 3;
    let mut out = Vec::new();
    for letter in b'A'..=b'Z' {
        let root = format!("{}:\\", letter as char);
        let wide: Vec<u16> = std::ffi::OsStr::new(&root)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a valid, NUL-terminated UTF-16 string that lives across the call.
        let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
        if kind == DRIVE_FIXED {
            out.push(PathBuf::from(root));
        }
    }
    out
}

#[cfg(not(windows))]
fn fixed_drives() -> Vec<PathBuf> {
    Vec::new()
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

/// What an import was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mo2Request {
    /// The setup's `ModOrganizer.ini`.
    pub ini_path: PathBuf,
    pub profile: String,
    /// The new instance's name. Required to import a setup and profile a second time.
    pub name: Option<String>,
    /// Copy the profile's saves into the instance's own save folder (under Documents).
    pub copy_saves: bool,
    /// The install to import onto, by install id. `None` uses the install at the setup's
    /// gamePath, which must be one Agora discovered.
    pub install: Option<String>,
    /// Separate multi-profile imports: also bring in each profile's disabled mods, turned off.
    /// By default a separate instance gets only the mods its profile enables (MASTER_SPEC §26.10).
    /// A single-profile import always keeps every listed mod, enabled and disabled.
    pub all_mods: bool,
}

/// A mod folder the profile lists, and what reading it found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedMod {
    /// 1-based line of `modlist.txt`.
    pub line: usize,
    pub folder: String,
    pub enabled: bool,
    pub path: PathBuf,
    pub files: usize,
    pub bytes: u64,
    pub provenance: Mo2Provenance,
    /// Plugins at the mod's root, which the game loads from `Data`.
    pub plugin_files: Vec<String>,
    /// Whether the mod's top-level `meta.ini` was left out of the stored files (it is MO2's
    /// metadata; its claims are still read as provenance).
    pub meta_ini_excluded: bool,
    /// Files below a `fomod` folder, left out of the stored files: the installer's paperwork, which
    /// the game never reads.
    pub installer_files: usize,
}

/// A mod folder's files, and what reading it left out of them.
struct ModFiles {
    files: Vec<(RelPath, PathBuf)>,
    /// A top-level `meta.ini` was left out (it is MO2's metadata, read as provenance instead).
    meta_ini_excluded: bool,
    /// Files below a `fomod` folder, which is an installer's paperwork rather than content.
    installer_files: usize,
}

/// The files of a mod folder that are stored as its content.
///
/// An imported mod folder is already installed output: MO2 ran its installer when the player
/// installed it, and many mods ship that installer's `fomod/` folder inside the installed files
/// (BodySlide, which is in almost every Skyrim modlist, does). The game never reads that folder, so
/// it is left out rather than stored and deployed: keeping it would put installer paperwork in the
/// game's data folder, and one `fomod/ModuleConfig.xml` per mod would look like a conflict between
/// every pair of them. This is the one rule for both import sources; [`leave_out_installer_folders`]
/// is the Vortex half of it.
///
/// A `meta.ini` at the top of the folder is MO2's own metadata, so it is left out too (the caller
/// reads it as provenance). A `meta.ini` deeper in the folder is the mod's content and stays.
fn collect_mod_files(path: &Path) -> Result<ModFiles, ContentError> {
    let all = content_store::collect_folder_files(path)?;
    let mut files = Vec::with_capacity(all.len());
    let mut meta_ini_excluded = false;
    for (rel, abs) in all {
        let text = rel.as_str();
        if !text.contains('/') && text.eq_ignore_ascii_case("meta.ini") {
            meta_ini_excluded = true;
            continue;
        }
        files.push((rel, abs));
    }
    let (files, installer_files) = leave_out_installer_folders(files);
    Ok(ModFiles {
        files,
        meta_ini_excluded,
        installer_files,
    })
}

/// An imported mod folder without its FOMOD installer folders, and how many files that left out.
/// A `fomod` folder is the installer's paperwork: the tool that owns the mod folder already ran it,
/// and the game never reads it. Any letter case, at any depth, but never a file's own name.
pub(super) fn leave_out_installer_folders(
    files: Vec<(RelPath, PathBuf)>,
) -> (Vec<(RelPath, PathBuf)>, usize) {
    // Every component but the last names a folder; a file called `fomod` is content.
    let is_installer = |rel: &RelPath| {
        let mut parts = rel.as_str().split('/');
        let mut current = parts.next();
        for next in parts {
            if current.is_some_and(|part| fold_path_case(part) == fold_path_case(INSTALLER_FOLDER))
            {
                return true;
            }
            current = Some(next);
        }
        false
    };
    let before = files.len();
    let kept: Vec<(RelPath, PathBuf)> = files
        .into_iter()
        .filter(|(rel, _)| !is_installer(rel))
        .collect();
    let left_out = before - kept.len();
    (kept, left_out)
}

/// The folder an installer archive keeps its options in.
const INSTALLER_FOLDER: &str = "fomod";

/// The note both importers show for installer folders left out of the stored content, in the
/// player's words: what was left out, how much, and why it costs nothing.
pub(super) fn installer_files_note(mods: usize, files: usize) -> String {
    format!(
        "the installer folder (`fomod/`) in {mods} mod(s) is not stored ({files} file(s)): the mod is already installed, and the game never reads that folder"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// The `modlist.txt` line, or `None` for a problem with another file.
    pub line: Option<usize>,
    pub entry: String,
    pub reason: String,
}

/// The files a tool claims in `overwrite`, as one generated layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedPlan {
    pub tool: String,
    pub name: String,
    pub files: usize,
    pub bytes: u64,
    /// A sample of the game-relative paths (the whole list is in the copy made at import).
    pub sample: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverwritePlan {
    /// The setup's `overwrite` folder, as the setup's settings name it.
    pub folder: PathBuf,
    pub present: bool,
    pub files: usize,
    pub bytes: u64,
    pub generated: Vec<GeneratedPlan>,
    pub rest_files: usize,
    pub rest_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLinePlan {
    pub name: String,
    pub active: bool,
    pub managed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPlan {
    /// Whether the game keeps a plugin list at all.
    pub kept: bool,
    pub lines: Vec<PluginLinePlan>,
    pub active: usize,
    pub locked: Vec<String>,
    /// Plugins the game always loads, which MO2 lists but Agora does not write.
    pub implicit_skipped: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IniPlan {
    pub name: String,
    pub instance_path: String,
    pub from: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavesPlan {
    /// The profile keeps its own saves (`LocalSaves=true`).
    pub local: bool,
    pub files: usize,
    pub bytes: u64,
    pub from: Option<PathBuf>,
    /// Where the saves go: the instance's own save folder. Known once the instance exists.
    pub to: Option<PathBuf>,
    pub note: String,
}

/// Everything an import would do, read from the setup and checked. Nothing is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mo2Plan {
    pub setup: PathBuf,
    pub profile: String,
    pub mo2_game_name: String,
    pub game: GameId,
    pub install_id: String,
    pub install_location: PathBuf,
    /// The game folder the setup itself names (its gamePath). Differs from `install_location`
    /// when the import was pointed at another install.
    pub setup_game_path: PathBuf,
    pub store: String,
    pub instance_name: String,
    /// Enabled and disabled mods, highest priority first (the order of `modlist.txt`).
    pub mods: Vec<PlannedMod>,
    pub mods_enabled: usize,
    pub mods_disabled: usize,
    pub files: usize,
    pub bytes: u64,
    /// Top-level `meta.ini` files left out of the stored content, across all mods.
    pub meta_ini_excluded: usize,
    pub separators: usize,
    pub unmanaged: Vec<String>,
    pub problems: Vec<Problem>,
    pub overwrite: OverwritePlan,
    pub plugins: PluginPlan,
    pub local_settings: bool,
    pub inis: Vec<IniPlan>,
    pub saves: SavesPlan,
    pub warnings: Vec<String>,
}

/// The `Data` folder the game's content mounts at, from its content layout.
fn mount_point(def: &GameDefinition) -> String {
    def.content_layout
        .as_ref()
        .map(|l| l.data_path.as_str().to_string())
        .unwrap_or_else(|| "Data".to_string())
}

fn add_imported_mod(
    ctx: &Ctx,
    instance: &str,
    definition: &GameDefinition,
    item: &str,
) -> Result<(), ImportError> {
    add_imported_mod_at(ctx, instance, definition, item, None)
}

/// [`add_imported_mod`] with a mount the import source already knows (Vortex's `root` mod type,
/// for example). The game's content rules still decide the source path and reject a mod they
/// cannot place at all; only the destination mount is overridden.
pub(super) fn add_imported_mod_at(
    ctx: &Ctx,
    instance: &str,
    definition: &GameDefinition,
    item: &str,
    mount_override: Option<&str>,
) -> Result<(), ImportError> {
    let layout = definition.content_layout.clone().unwrap_or_default();
    let content = content_store::get_item(ctx, item)?;
    let placement_error = |reason| {
        ImportError::Other(format!(
            "could not place imported mod '{}': {reason}",
            content.name
        ))
    };
    let decision =
        game_deploy::placement_for_instance_item(ctx, instance, definition, &layout, &content)
            .map_err(|error| placement_error(error.to_string()))?;
    let (mut mount, source) =
        imported_mod_destination(definition, decision).map_err(placement_error)?;
    if let Some(override_mount) = mount_override {
        mount = override_mount.to_string();
    }
    game_deploy::add_content(
        ctx,
        instance,
        item,
        (!mount.is_empty()).then_some(&mount),
        (!source.is_empty()).then_some(&source),
    )?;
    Ok(())
}

fn imported_mod_destination(
    definition: &GameDefinition,
    decision: game_deploy::PlacementDecision,
) -> Result<(String, String), String> {
    use game_deploy::PlacementDecision;
    match decision {
        PlacementDecision::Place {
            mount_path,
            source_path,
            ..
        } => Ok((mount_path, source_path)),
        // An installed mod can contain plain files (such as readmes) that would be
        // insufficient to classify an archive. Keep those under the declared data mount.
        PlacementDecision::Unknown { note: None, .. } if definition.content_layout.is_some() => {
            Ok((mount_point(definition), String::new()))
        }
        PlacementDecision::Installer { reason, .. } => Err(reason),
        PlacementDecision::Unknown { note, .. } => {
            Err(note.unwrap_or_else(|| "the game declares no placement for these files".into()))
        }
    }
}

/// Why an import can refuse a mod folder, with the words the player is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ImportRefusal {
    /// The run would refuse this mod and stop the import.
    Refused(String),
    /// Whether the run refuses it depends on the new instance's own contents, which exist only
    /// during the run, so a dry run cannot say yet.
    Unjudged(String),
}

/// Where an imported mod folder's files go, or why the run would refuse it.
///
/// This is the one placement check an import makes on a mod folder: the dry run runs it for every
/// mod before anything is copied, and it answers with the run's own words, so a folder no rule can
/// place is named before gigabytes are stored rather than after. The run asks
/// [`game_deploy::placement_for_instance_item`], which passes the new instance's facts to the same
/// rules; the only difference is the instance, and [`ImportRefusal::Unjudged`] says when that
/// difference could matter.
pub(super) fn imported_mod_placement(
    definition: &GameDefinition,
    name: &str,
    files: &[(RelPath, PathBuf)],
) -> Result<(String, String), ImportRefusal> {
    let layout = definition.content_layout.clone().unwrap_or_default();
    let paths: Vec<RelPath> = files.iter().map(|(rel, _)| rel.clone()).collect();
    let decision = game_deploy::decide_placement_for_files(
        name,
        &paths,
        &layout,
        &definition.content_rules,
        None,
        None,
    );
    match imported_mod_destination(definition, decision.clone()) {
        Ok(destination) => Ok(destination),
        Err(reason) => {
            // A rule whose `when` asks about the instance cannot be judged before it exists; the
            // run may still place this mod. An installer is refused whatever the instance holds.
            let waits_for_instance =
                matches!(decision, game_deploy::PlacementDecision::Unknown { .. })
                    && definition
                        .content_rules
                        .iter()
                        .any(|rule| rule.when.is_some());
            Err(if waits_for_instance {
                ImportRefusal::Unjudged(format!(
                    "Agora cannot tell yet where the files of '{}' go, because {} decides some placements from the new instance, so the import may stop at it: {reason}",
                    name, definition.name
                ))
            } else {
                ImportRefusal::Refused(reason)
            })
        }
    }
}

fn normalise_path(path: &Path) -> String {
    // Vortex, a game store and a user can all spell one folder differently: an
    // 8.3 short name, another case, a trailing separator, `/` for `\`, or the
    // `\?\` prefix. Resolve the real folder first, so two spellings of one
    // folder compare equal; a folder that is gone keeps its stored spelling.
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let shown = crate::game_discovery::custom_folders::display_path(&resolved);
    fold_path_case(shown.replace('/', "\\").trim_end_matches('\\'))
}

fn read_text_optional(path: &Path) -> Result<Option<String>, ImportError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ImportError::Unreadable {
            path: path.to_path_buf(),
            reason: e.to_string(),
        }),
    }
}

/// Plan an import: read the setup, match its game to an install, and list what would be stored and
/// set up. Reads files only; this is also what `--dry-run` shows.
pub fn plan(
    ctx: &Ctx,
    inventory: &GameInventory,
    request: &Mo2Request,
) -> Result<Mo2Plan, ImportError> {
    let ini_path = &request.ini_path;
    if !ini_path.is_file() {
        return Err(ImportError::NoSetup(ini_path.clone()));
    }
    let ini_text = read_text_optional(ini_path)?.unwrap_or_default();
    let ini_dir = ini_path.parent().map(Path::to_path_buf).unwrap_or_default();
    let ini: Mo2Ini = mo2::parse_ini(&ini_text, ini_dir);
    let mut warnings = ini.warnings.clone();

    // The game: its MO2 name, then the install at the setup's gamePath.
    let mo2_game = ini
        .game_name
        .clone()
        .ok_or_else(|| ImportError::UnknownGame("(none)".to_string()))?;
    let def = ctx
        .games
        .games()
        .find(|g| {
            g.mo2_game_name
                .as_deref()
                .is_some_and(|n| fold_path_case(n) == fold_path_case(&mo2_game))
        })
        .ok_or_else(|| ImportError::UnknownGame(mo2_game.clone()))?;
    let game_path = ini.game_path.clone().ok_or(ImportError::NoGamePath)?;
    let game_path_buf = PathBuf::from(&game_path);
    let install: &IdentifiedInstall = match request.install.as_deref() {
        Some(wanted) => {
            let found = inventory
                .installs
                .iter()
                .find(|i| i.install_id.as_str() == wanted)
                .ok_or_else(|| ImportError::NoSuchInstall(wanted.to_string()))?;
            if found.game != def.id {
                let install_game = ctx
                    .games
                    .game(&found.game)
                    .map(|g| g.name.clone())
                    .unwrap_or_else(|| found.game.as_str().to_string());
                return Err(ImportError::InstallOfAnotherGame {
                    install: wanted.to_string(),
                    install_game,
                    game: def.name.clone(),
                });
            }
            found
        }
        None => inventory
            .installs
            .iter()
            .find(|i| {
                i.game == def.id
                    && normalise_path(&i.discovered.location) == normalise_path(&game_path_buf)
            })
            .ok_or_else(|| ImportError::NoInstall {
                game: def.name.clone(),
                game_id: def.id.clone(),
                path: game_path_buf.clone(),
                candidates: inventory
                    .installs
                    .iter()
                    .filter(|i| i.game == def.id)
                    .map(|i| i.install_id.as_str().to_string())
                    .collect(),
            })?,
    };
    if let RuntimeResolution::Unidentified { reasons } = &install.runtime {
        return Err(ImportError::Unidentified {
            path: install.discovered.location.clone(),
            reasons: reasons.join("; "),
        });
    }

    // The profile.
    RelPath::new(&request.profile).map_err(|_| ImportError::BadProfileName {
        profile: request.profile.clone(),
        reason: "it is not a plain relative folder name".into(),
    })?;
    if let Err(reason) = mo2::check_mod_folder_name(&request.profile) {
        return Err(ImportError::BadProfileName {
            profile: request.profile.clone(),
            reason,
        });
    }
    let profile_dir = ini.profiles.join(&request.profile);
    if !profile_dir.is_dir() {
        return Err(ImportError::NoProfile {
            profile: request.profile.clone(),
            folder: ini.profiles.clone(),
        });
    }
    let modlist = read_text_optional(&profile_dir.join("modlist.txt"))?
        .ok_or_else(|| ImportError::NoModlist(request.profile.clone()))?;
    let settings = read_text_optional(&profile_dir.join("settings.ini"))?
        .map(|t| mo2::parse_profile_settings(&t))
        .unwrap_or_else(|| {
            warnings.push(
                "the profile has no settings.ini: its own INIs and saves are treated as off".into(),
            );
            mo2::ProfileSettings::default()
        });

    // The mods, in priority order.
    let mut mods: Vec<PlannedMod> = Vec::new();
    let mut problems: Vec<Problem> = Vec::new();
    let mut separators = 0usize;
    let mut unmanaged: Vec<String> = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    for line in mo2::parse_modlist(&modlist) {
        if fold_path_case(&line.name).ends_with("_separator") {
            separators += 1;
            continue;
        }
        match line.state {
            ModState::Unmanaged => {
                unmanaged.push(line.name.clone());
                continue;
            }
            ModState::Unknown => {
                problems.push(Problem {
                    line: Some(line.line),
                    entry: line.name.clone(),
                    reason: "not a line MO2 writes (expected a +, - or * prefix); skipped".into(),
                });
                continue;
            }
            ModState::Enabled | ModState::Disabled => {}
        }
        if let Err(reason) = mo2::check_mod_folder_name(&line.name) {
            problems.push(Problem {
                line: Some(line.line),
                entry: line.name.clone(),
                reason: format!("{reason}; not read"),
            });
            continue;
        }
        if !seen_names.insert(fold_path_case(&line.name)) {
            problems.push(Problem {
                line: Some(line.line),
                entry: line.name.clone(),
                reason: "listed twice in modlist.txt; the second line is skipped".into(),
            });
            continue;
        }
        let path = ini.mods.join(&line.name);
        match std::fs::symlink_metadata(&path) {
            Err(_) => {
                problems.push(Problem {
                    line: Some(line.line),
                    entry: line.name.clone(),
                    reason: "the mod's folder is missing from the mods folder; skipped".into(),
                });
                continue;
            }
            Ok(meta) => {
                if !meta.is_dir() || content_store::is_reparse_point_or_symlink(&path) {
                    problems.push(Problem {
                        line: Some(line.line),
                        entry: line.name.clone(),
                        reason: "not a plain folder (a file or a link); skipped".into(),
                    });
                    continue;
                }
            }
        }
        let ModFiles {
            files,
            meta_ini_excluded,
            installer_files,
        } = match collect_mod_files(&path) {
            Ok(found) => found,
            Err(e) => {
                problems.push(Problem {
                    line: Some(line.line),
                    entry: line.name.clone(),
                    reason: format!("cannot be read: {e}; skipped"),
                });
                continue;
            }
        };
        if files.is_empty() {
            problems.push(Problem {
                line: Some(line.line),
                entry: line.name.clone(),
                reason: "the folder holds no files; skipped".into(),
            });
            continue;
        }
        // The same check the run makes after the copy, made now: a folder no rule can place would
        // stop the import once every mod before it had been stored.
        match imported_mod_placement(def, &line.name, &files) {
            Ok(_) => {}
            Err(ImportRefusal::Refused(reason)) => {
                return Err(ImportError::Other(format!(
                    "could not place imported mod '{}': {reason}",
                    line.name
                )))
            }
            Err(ImportRefusal::Unjudged(reason)) => warnings.push(reason),
        }
        let mut bytes = 0u64;
        let mut plugin_files = Vec::new();
        for (rel, abs) in &files {
            bytes += std::fs::metadata(abs).map(|m| m.len()).unwrap_or(0);
            let rel_text = rel.as_str();
            if !rel_text.contains('/') && mo2::is_plugin_file(rel_text) {
                plugin_files.push(rel_text.to_string());
            }
        }
        let provenance = read_provenance(&path);
        mods.push(PlannedMod {
            line: line.line,
            folder: line.name.clone(),
            enabled: line.state == ModState::Enabled,
            path,
            files: files.len(),
            bytes,
            provenance,
            plugin_files,
            meta_ini_excluded,
            installer_files,
        });
    }

    // Refuse a second import of the same setup and profile, unless it has a new name.
    if request.name.is_none() {
        if let Some(instance) = find_import(ctx, ini_path, &request.profile)? {
            return Err(ImportError::AlreadyImported { instance });
        }
    }

    // `overwrite`: the tool outputs, and the rest.
    let overwrite_dir = ini.overwrite.clone();
    let overwrite_present = overwrite_dir.is_dir();
    // The game's own data folder: a plugin the install already has is the game's, never managed.
    let base_data = install.discovered.location.join(mount_point(def));
    let mut overwrite_plugins: Vec<String> = Vec::new();
    let overwrite = if overwrite_present {
        let files = content_store::collect_folder_files(&overwrite_dir)
            .map_err(|e| ImportError::OverwriteUnreadable(e.to_string()))?;
        let split = split_overwrite(ctx, def, files);
        // The rest of overwrite becomes the "MO2 overwrite" content layer, which deploys its
        // root plugins into the plugin folder. Those are managed, as an enabled mod's are. A
        // plugin the install already has is the game's own, so it stays unmanaged. Generated
        // files are not counted: a deploy does not treat their plugins as deployed by a layer.
        overwrite_plugins = split
            .rest
            .iter()
            .map(|(rel, _)| rel.as_str())
            .filter(|rel| !rel.contains('/') && mo2::is_plugin_file(rel))
            .filter(|rel| !base_data.join(rel).is_file())
            .map(str::to_string)
            .collect();
        let mut total_files = 0usize;
        let mut total_bytes = 0u64;
        let mut generated = Vec::new();
        for (tool, claimed) in &split.generated {
            let mut bytes = 0u64;
            for (_, _, abs) in claimed {
                bytes += std::fs::metadata(abs).map(|m| m.len()).unwrap_or(0);
            }
            total_files += claimed.len();
            total_bytes += bytes;
            generated.push(GeneratedPlan {
                tool: tool.to_string(),
                name: ctx
                    .games
                    .tool(&def.id, tool)
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| tool.to_string()),
                files: claimed.len(),
                bytes,
                sample: claimed.iter().take(20).map(|(g, _, _)| g.clone()).collect(),
            });
        }
        let mut rest_bytes = 0u64;
        for (_, abs) in &split.rest {
            rest_bytes += std::fs::metadata(abs).map(|m| m.len()).unwrap_or(0);
        }
        OverwritePlan {
            folder: overwrite_dir.clone(),
            present: true,
            files: total_files + split.rest.len(),
            bytes: total_bytes + rest_bytes,
            generated,
            rest_files: split.rest.len(),
            rest_bytes,
        }
    } else {
        OverwritePlan {
            folder: overwrite_dir.clone(),
            present: false,
            files: 0,
            bytes: 0,
            generated: Vec::new(),
            rest_files: 0,
            rest_bytes: 0,
        }
    };

    let store = install.discovered.store.clone();
    let plugins = plan_plugins(
        def,
        &profile_dir,
        &mods,
        &overwrite_plugins,
        &base_data,
        &mut warnings,
    )?;
    let inis = plan_inis(def, &store, &profile_dir, settings.local_settings);
    let saves = plan_saves(def, &store, &profile_dir, settings.local_saves)?;

    let enabled = mods.iter().filter(|m| m.enabled).count();
    let file_total: usize = mods.iter().map(|m| m.files).sum::<usize>() + overwrite.files;
    let byte_total: u64 = mods.iter().map(|m| m.bytes).sum::<u64>() + overwrite.bytes;
    let meta_ini_excluded = mods.iter().filter(|m| m.meta_ini_excluded).count();
    let installer_files: usize = mods.iter().map(|m| m.installer_files).sum();
    let installer_mods = mods.iter().filter(|m| m.installer_files > 0).count();
    if installer_mods > 0 {
        warnings.push(installer_files_note(installer_mods, installer_files));
    }

    Ok(Mo2Plan {
        setup: ini_path.clone(),
        profile: request.profile.clone(),
        mo2_game_name: mo2_game,
        game: def.id.clone(),
        install_id: install.install_id.as_str().to_string(),
        install_location: install.discovered.location.clone(),
        setup_game_path: game_path_buf,
        store: store.as_str().to_string(),
        instance_name: request
            .name
            .clone()
            .unwrap_or_else(|| format!("{} (MO2 import)", request.profile)),
        mods_enabled: enabled,
        mods_disabled: mods.len() - enabled,
        mods,
        files: file_total,
        bytes: byte_total,
        meta_ini_excluded,
        separators,
        unmanaged,
        problems,
        overwrite,
        plugins,
        local_settings: settings.local_settings,
        inis,
        saves,
        warnings,
    })
}

/// Read a mod's `meta.ini` as its claimed provenance. A missing file is recorded as absent; one
/// that cannot be read as settings is recorded as unreadable. Neither stops the import.
fn read_provenance(mod_dir: &Path) -> Mo2Provenance {
    let path = mod_dir.join("meta.ini");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Mo2Provenance::Absent,
        Err(e) => {
            return Mo2Provenance::Unreadable {
                reason: e.to_string(),
            }
        }
    };
    match mo2::parse_meta_ini(&bytes) {
        Ok(meta) => Mo2Provenance::Claimed {
            modid: meta.modid,
            version: meta.version,
            installation_file: meta.installation_file,
            repository: meta.repository,
            game_name: meta.game_name,
            note: "source claimed, not verified".into(),
        },
        Err(reason) => Mo2Provenance::Unreadable { reason },
    }
}

/// The `overwrite` files split by the tool that claims them. A file belongs to the first tool (in
/// the game's declared order) whose output patterns match its game path, `Data/...`.
struct OverwriteSplit {
    /// Per tool: (game-relative path, its name in overwrite, the file).
    generated: BTreeMap<ToolId, Vec<(String, String, PathBuf)>>,
    rest: Vec<(RelPath, PathBuf)>,
}

fn split_overwrite(
    ctx: &Ctx,
    def: &GameDefinition,
    files: Vec<(RelPath, PathBuf)>,
) -> OverwriteSplit {
    let mount = mount_point(def);
    let patterns: Vec<(ToolId, Vec<String>)> = def
        .tool_ids
        .iter()
        .filter_map(|id| {
            ctx.games.tool(&def.id, id).map(|t| {
                (
                    id.clone(),
                    t.output_patterns
                        .iter()
                        .map(|p| fold_path_case(p))
                        .collect(),
                )
            })
        })
        .collect();
    let mut generated: BTreeMap<ToolId, Vec<(String, String, PathBuf)>> = BTreeMap::new();
    let mut rest = Vec::new();
    for (rel, abs) in files {
        let game_path = if mount.is_empty() {
            rel.as_str().to_string()
        } else {
            format!("{mount}/{}", rel.as_str())
        };
        let lower = fold_path_case(&game_path);
        let owner = patterns
            .iter()
            .find(|(_, pats)| pats.iter().any(|p| !p.is_empty() && glob_match(p, &lower)));
        match owner {
            Some((tool, _)) => generated.entry(tool.clone()).or_default().push((
                game_path,
                rel.as_str().to_string(),
                abs,
            )),
            None => rest.push((rel, abs)),
        }
    }
    OverwriteSplit { generated, rest }
}

fn plan_plugins(
    def: &GameDefinition,
    profile_dir: &Path,
    mods: &[PlannedMod],
    overwrite_plugins: &[String],
    base_data: &Path,
    warnings: &mut Vec<String>,
) -> Result<PluginPlan, ImportError> {
    let Some(rule) = def.load_orders.first() else {
        return Ok(PluginPlan {
            kept: false,
            lines: Vec::new(),
            active: 0,
            locked: Vec::new(),
            implicit_skipped: Vec::new(),
            notes: vec!["the game keeps no plugin list".into()],
        });
    };
    let mut notes = Vec::new();
    let order = match read_text_optional(&profile_dir.join("loadorder.txt"))? {
        Some(text) => mo2::parse_loadorder(&text),
        None => {
            notes.push("the profile has no loadorder.txt; the order comes from plugins.txt".into());
            Vec::new()
        }
    };
    let listed = match read_text_optional(&profile_dir.join("plugins.txt"))? {
        Some(text) => mo2::parse_plugins(&text),
        None => {
            warnings.push("the profile has no plugins.txt; no plugin is active".into());
            Vec::new()
        }
    };
    let active_names: HashSet<String> = listed
        .iter()
        .filter(|p| p.active)
        .map(|p| fold_path_case(&p.name))
        .collect();
    let implicit: HashSet<String> = rule
        .rules
        .implicit
        .iter()
        .map(|n| fold_path_case(n))
        .collect();

    let managed: Vec<String> = {
        let mut seen = HashSet::new();
        mods.iter()
            .filter(|m| m.enabled)
            .flat_map(|m| m.plugin_files.iter().cloned())
            // A plugin the install already has is the game's, so it is never managed.
            .filter(|n| !base_data.join(n).is_file())
            .filter(|n| seen.insert(fold_path_case(n)))
            .collect()
    };
    let managed_keys: HashSet<String> = managed.iter().map(|n| fold_path_case(n)).collect();
    // The overwrite plugins are managed only where MO2 lists them: a line is never added for
    // one, so a plugin MO2 does not list keeps the import's usual handling.
    let overwrite_keys: HashSet<String> = overwrite_plugins
        .iter()
        .map(|n| fold_path_case(n))
        .collect();

    let mut lines: Vec<PluginLinePlan> = Vec::new();
    let mut implicit_skipped = Vec::new();
    let mut have: HashSet<String> = HashSet::new();
    let names = order
        .iter()
        .cloned()
        .chain(listed.iter().map(|p| p.name.clone()));
    for name in names {
        let key = fold_path_case(&name);
        if implicit.contains(&key) {
            if !implicit_skipped
                .iter()
                .any(|n: &String| fold_path_case(n) == fold_path_case(&name))
            {
                implicit_skipped.push(name);
            }
            continue;
        }
        if !have.insert(key.clone()) {
            continue;
        }
        lines.push(PluginLinePlan {
            name,
            active: active_names.contains(&key),
            managed: managed_keys.contains(&key) || overwrite_keys.contains(&key),
        });
    }
    for name in &managed {
        if have.insert(fold_path_case(name)) {
            notes.push(format!(
                "{name} is in an enabled mod but not in the profile's plugin lists; it is kept inactive"
            ));
            lines.push(PluginLinePlan {
                name: name.clone(),
                active: false,
                managed: true,
            });
        }
    }
    let mut locked = Vec::new();
    if let Some(text) = read_text_optional(&profile_dir.join("lockedorder.txt"))? {
        for lock in mo2::parse_lockedorder(&text) {
            match lines
                .iter()
                .find(|l| fold_path_case(&l.name) == fold_path_case(&lock.name))
            {
                Some(line) => locked.push(line.name.clone()),
                None => notes.push(format!(
                    "the lock on {} names no plugin in the profile; it is not kept",
                    lock.name
                )),
            }
            if lock.priority.is_none() {
                notes.push(format!("the lock on {} has no usable priority", lock.name));
            }
        }
    }
    Ok(PluginPlan {
        kept: true,
        active: lines.iter().filter(|l| l.active).count(),
        lines,
        locked,
        implicit_skipped,
        notes,
    })
}

fn plan_inis(
    def: &GameDefinition,
    store: &StoreId,
    profile_dir: &Path,
    local: bool,
) -> Vec<IniPlan> {
    if !local {
        return Vec::new();
    }
    let mut out = Vec::new();
    for mapping in def.user_files.iter().filter(|m| m.applies_to_store(store)) {
        let instance_path = mapping.instance_path.as_str();
        if !instance_path.to_ascii_lowercase().ends_with(".ini") {
            continue;
        }
        let name = instance_path.rsplit('/').next().unwrap_or(instance_path);
        let Ok(entries) = std::fs::read_dir(profile_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if fold_path_case(&entry.file_name().to_string_lossy()) == fold_path_case(name)
                && entry.path().is_file()
            {
                out.push(IniPlan {
                    name: name.to_string(),
                    instance_path: instance_path.to_string(),
                    from: entry.path(),
                });
                break;
            }
        }
    }
    out
}

fn plan_saves(
    def: &GameDefinition,
    store: &StoreId,
    profile_dir: &Path,
    local: bool,
) -> Result<SavesPlan, ImportError> {
    if !local {
        return Ok(SavesPlan {
            local: false,
            files: 0,
            bytes: 0,
            from: None,
            to: None,
            note: "the profile shares the game's saves".into(),
        });
    }
    if game_saves::rule_for(def, store).is_none() {
        return Ok(SavesPlan {
            local: true,
            files: 0,
            bytes: 0,
            from: None,
            to: None,
            note: "the game has no save-folder setting for this store, so the saves stay shared"
                .into(),
        });
    }
    let from = profile_dir.join("saves");
    let mut files = 0usize;
    let mut bytes = 0u64;
    for entry in saves_entries(&from)? {
        let meta = entry
            .metadata()
            .map_err(|e| saves_unreadable(&entry.path(), &e))?;
        if meta.is_file() {
            files += 1;
            bytes += meta.len();
        }
    }
    Ok(SavesPlan {
        local: true,
        files,
        bytes,
        from: Some(from),
        to: None,
        note: String::new(),
    })
}

fn saves_unreadable(path: &Path, error: &std::io::Error) -> ImportError {
    ImportError::Unreadable {
        path: path.to_path_buf(),
        reason: format!("the profile's saves cannot be read: {error}"),
    }
}

/// The entries of a profile's `saves` folder. A profile that has no such folder has no saves; a
/// folder that cannot be read is an error, so saves are never left behind unseen.
fn saves_entries(from: &Path) -> Result<Vec<std::fs::DirEntry>, ImportError> {
    let entries = match std::fs::read_dir(from) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(saves_unreadable(from, &e)),
    };
    entries
        .map(|entry| entry.map_err(|e| saves_unreadable(from, &e)))
        .collect()
}

fn copy_mo2_save_bytes(ctx: &Ctx, source: &Path, target: &Path) -> std::io::Result<u64> {
    if ctx.test_seams.write_fault_fires(source) {
        use std::io::Read;
        let mut source = std::fs::File::open(source)?.take(1);
        let mut target = std::fs::File::create(target)?;
        std::io::copy(&mut source, &mut target)?;
        return Err(std::io::Error::other("injected save write failure"));
    }
    std::fs::copy(source, target)
}

fn copy_mo2_saves(
    ctx: &Ctx,
    from: &Path,
    folder: &Path,
    written: &mut Vec<PathBuf>,
) -> Result<(usize, usize), ImportError> {
    let before = written.len();
    let mut skipped = 0;
    for entry in saves_entries(from)? {
        let path = entry.path();
        let meta = entry
            .metadata()
            .map_err(|error| saves_unreadable(&path, &error))?;
        if !meta.is_file() || content_store::is_reparse_point_or_symlink(&path) {
            continue;
        }
        std::fs::create_dir_all(folder)?;
        let dest = folder.join(entry.file_name());
        match dest.symlink_metadata() {
            Ok(_) => {
                skipped += 1;
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let staged = tempfile::NamedTempFile::new_in(folder)?;
        copy_mo2_save_bytes(ctx, &path, staged.path()).map_err(|error| {
            ImportError::Other(format!(
                "{} could not be copied to {}: {error}",
                path.display(),
                dest.display()
            ))
        })?;
        match staged.persist_noclobber(&dest) {
            Ok(_) => written.push(dest),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => skipped += 1,
            Err(error) => return Err(error.error.into()),
        }
    }
    Ok((written.len() - before, skipped))
}

fn with_external_files(error: ImportError, files: &[PathBuf]) -> ImportError {
    if files.is_empty() {
        return error;
    }
    let paths: Vec<_> = files
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    ImportError::Other(format!(
        "{error}. Save files written outside the instance: {}",
        paths.join(", ")
    ))
}

/// The instance an earlier import of this setup and profile made, if there is one.
fn find_import(ctx: &Ctx, ini_path: &Path, profile: &str) -> Result<Option<String>, ImportError> {
    find_import_of_kind(ctx, "mo2", ini_path, profile)
}

/// The instance an earlier import of this store/setup and profile made, whatever importer made it.
/// `setup` is the file or folder the import read (an MO2 setup's ini, or a Vortex store).
pub(crate) fn find_import_of_kind(
    ctx: &Ctx,
    kind: &str,
    setup: &Path,
    profile: &str,
) -> Result<Option<String>, ImportError> {
    let wanted = normalise_path(setup);
    for record in game_instance::list(ctx)? {
        let manifest = match game_instance::get_manifest(ctx, &record.instance_id) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if let Some(rec) = manifest.imported_from {
            if rec.kind == kind
                && rec.profile == profile
                && normalise_path(Path::new(&rec.setup)) == wanted
            {
                return Ok(Some(record.name.clone()));
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

/// What a run did, after its plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mo2RunReport {
    pub plan: Mo2Plan,
    /// The run stopped before the instance was made (`stop_after_mods`). Run it again to finish.
    pub interrupted: bool,
    pub stored_mods: usize,
    pub instance_id: Option<String>,
    pub base_id: Option<String>,
    pub base_built: Option<bool>,
    pub content_layers: usize,
    pub disabled_layers: usize,
    /// Mods whose bytes are the same as a layer already in the instance.
    pub duplicates: Vec<String>,
    pub generated_layers: Vec<String>,
    pub plugins_written: Option<usize>,
    /// Problems the game's rules find in the imported plugin order (MO2's order is kept as it is).
    pub plugin_findings: Vec<String>,
    pub inis_copied: Vec<String>,
    pub saves_copied: usize,
    pub saves_skipped_existing: usize,
    pub saves_folder: Option<PathBuf>,
    /// Files this import wrote outside the instance folder (copied save files under Documents).
    #[serde(default)]
    pub external_files_written: Vec<PathBuf>,
    /// Programs from MO2's executables list added to the instance's own tools, by name. A tool the
    /// game declares is found in its mod by itself and is not repeated here.
    pub tools_added: Vec<String>,
    /// What still has to be done by hand, if anything.
    pub next_steps: Vec<String>,
}

/// The stage a long import is at. Only [`ImportPhase::Storing`] can be measured, by bytes; the
/// others report that they have started and nothing more, so a screen must not show a percentage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportPhase {
    /// Copying the listed mods into the content store.
    Storing,
    /// Copying the setup's `overwrite` folder.
    Overwrite,
    /// Making the new instance, which may build its base.
    Instance,
    /// Putting the stored mods on the instance, in order.
    Layers,
    /// The plugin list, INI files, saves and tools.
    Finishing,
}

/// Progress for a long import: the stage, the mod being stored, mods stored so far, and bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportProgress {
    pub phase: ImportPhase,
    /// The folder of the mod being stored now. `None` between mods and after them.
    pub current_mod: Option<String>,
    pub mods_done: usize,
    pub mods_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RunOptions {
    /// Test hook: stop after storing this many mods, as an interruption would.
    pub stop_after_mods: Option<usize>,
    /// Proceed with an MO2 import even when a destination reports too little space.
    pub mo2_allow_low_space: bool,
}

/// Remove the instance an import failed to set up, and return the error to report: `cause` itself
/// when the instance is gone, and [`ImportError::CleanupFailed`] when it is not. An instance that
/// stays in the list is renamed to say it is incomplete, so nobody launches it by mistake.
pub fn abandon_half_made_instance(ctx: &Ctx, instance_id: &str, cause: ImportError) -> ImportError {
    let cleanup = match game_instance::delete_permanently(ctx, instance_id) {
        Ok(_) => return cause,
        Err(e) => e.to_string(),
    };
    let (listed, labelled) = match game_instance::get(ctx, instance_id) {
        Ok(Some(record)) => (
            true,
            game_instance::rename(
                ctx,
                instance_id,
                &format!("{} {INCOMPLETE_LABEL}", record.name),
            )
            .map_err(|e| e.to_string()),
        ),
        Ok(None) => (false, Ok(())),
        // Cannot tell whether it is listed: say it is, and that the label was not set.
        Err(e) => (true, Err(e.to_string())),
    };
    ImportError::CleanupFailed {
        cause: cause.to_string(),
        instance_id: instance_id.to_string(),
        cleanup,
        listed,
        labelled,
    }
}

struct RunDetail {
    report: Mo2RunReport,
    overwrite_item: Option<String>,
}

struct RunInnerError {
    error: ImportError,
    external_files_written: Vec<PathBuf>,
}

impl<E: Into<ImportError>> From<E> for Box<RunInnerError> {
    fn from(error: E) -> Self {
        Box::new(RunInnerError {
            error: error.into(),
            external_files_written: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CopySpace {
    folder: PathBuf,
    bytes: u64,
    free: Option<u64>,
}

impl CopySpace {
    fn fits(&self) -> bool {
        self.free.is_some_and(|free| self.bytes <= free)
    }

    fn problem(&self) -> String {
        match self.free {
            Some(free) => format!(
                "the import needs {} on {}, with {} free",
                crate::game_tool_swap::human_bytes(self.bytes),
                self.folder.display(),
                crate::game_tool_swap::human_bytes(free),
            ),
            None => format!(
                "Agora could not tell how much space was free on {}",
                self.folder.display()
            ),
        }
    }
}

fn require_copy_space(space: &[CopySpace], allow_unknown: bool) -> Result<(), ImportError> {
    for (index, volume) in space.iter().enumerate() {
        if !volume.fits() && (!allow_unknown || volume.free.is_some()) {
            if let (0, Some(free)) = (index, volume.free) {
                return Err(ImportError::NotEnoughSpace {
                    needed: volume.bytes,
                    free,
                });
            }
            return Err(ImportError::Other(volume.problem()));
        }
    }
    Ok(())
}

fn add_copy_space(ctx: &Ctx, volumes: &mut Vec<CopySpace>, folder: PathBuf, bytes: u64) {
    if let Some(volume) = volumes.iter_mut().find(|volume| {
        volume.folder == folder || same_copy_volume(&ctx.test_seams, &volume.folder, &folder)
    }) {
        volume.bytes = volume.bytes.saturating_add(bytes);
    } else {
        volumes.push(CopySpace {
            folder,
            bytes,
            free: None,
        });
    }
}

fn read_copy_space(ctx: &Ctx, volumes: &mut [CopySpace]) {
    for volume in volumes {
        volume.free = crate::game_tool_swap::available_bytes(&ctx.test_seams, &volume.folder)
            .or_else(|| {
                let existing = volume.folder.ancestors().find(|path| path.is_dir())?;
                fs2::available_space(existing).ok()
            });
    }
}

#[cfg(unix)]
fn same_copy_volume(_seams: &crate::test_seams::TestSeams, a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let dev = |path: &Path| {
        path.ancestors()
            .find_map(|path| std::fs::metadata(path).ok())
            .map(|meta| meta.dev())
    };
    dev(a).zip(dev(b)).is_some_and(|(a, b)| a == b)
}

#[cfg(not(unix))]
fn same_copy_volume(seams: &crate::test_seams::TestSeams, a: &Path, b: &Path) -> bool {
    crate::game_tool_swap::same_volume(seams, a, b)
}

fn mo2_copy_space(
    ctx: &Ctx,
    plans: &[Mo2Plan],
    content_bytes: u64,
    copy_saves: bool,
) -> Result<Vec<CopySpace>, ImportError> {
    let mut volumes = vec![CopySpace {
        folder: ctx.paths.content_root(),
        bytes: content_bytes,
        free: None,
    }];
    if copy_saves {
        for plan in plans
            .iter()
            .filter(|plan| plan.saves.local && plan.saves.bytes > 0)
        {
            let store =
                StoreId::new(&plan.store).map_err(|error| ImportError::Other(error.to_string()))?;
            let rule = ctx
                .games
                .game(&plan.game)
                .and_then(|def| game_saves::rule_for(def, &store))
                .ok_or_else(|| {
                    ImportError::Other(format!(
                        "could not resolve a save destination for {}",
                        plan.profile
                    ))
                })?;
            let folder = game_saves::own_folder_for_import(
                ctx,
                rule,
                &store,
                &plan.install_location,
                &plan.install_id,
            )?;
            add_copy_space(ctx, &mut volumes, folder, plan.saves.bytes);
        }
    }
    read_copy_space(ctx, &mut volumes);
    Ok(volumes)
}

fn multi_content_bytes(plans: &[Mo2Plan], grouping: profiles::Grouping, all_mods: bool) -> u64 {
    // Both modes store only the chosen profiles' enabled mods (MASTER_SPEC §26.10); a separate
    // import with `all_mods` also stores each profile's disabled ones, turned off.
    let include_disabled = grouping == profiles::Grouping::Separate && all_mods;
    let mut union: BTreeMap<String, u64> = BTreeMap::new();
    for plan in plans {
        for item in &plan.mods {
            if include_disabled || item.enabled {
                union.insert(fold_path_case(&item.folder), item.bytes);
            }
        }
    }
    let mods_bytes = union.values().copied().fold(0u64, u64::saturating_add);
    let overwrite_bytes = match grouping {
        profiles::Grouping::Merged => plans.first().map(|plan| plan.overwrite.bytes).unwrap_or(0),
        profiles::Grouping::Separate => {
            // Unclaimed overwrite rest goes into the deduplicated content store once;
            // tool-claimed generated files are copied into each separate instance.
            let rest_once = plans
                .first()
                .map(|plan| plan.overwrite.rest_bytes)
                .unwrap_or(0);
            let generated_per_instance = plans
                .iter()
                .map(|plan| {
                    plan.overwrite
                        .bytes
                        .saturating_sub(plan.overwrite.rest_bytes)
                })
                .fold(0u64, u64::saturating_add);
            rest_once.saturating_add(generated_per_instance)
        }
    };
    mods_bytes.saturating_add(overwrite_bytes)
}

/// Run an import: store the bytes, make the instance, and set it up from the profile. The plan is
/// made first, so a refusal happens before anything is written.
pub fn run(
    ctx: &Ctx,
    inventory: &GameInventory,
    request: &Mo2Request,
    options: RunOptions,
    progress: &dyn Fn(ImportProgress),
) -> Result<Mo2RunReport, ImportError> {
    run_inner(ctx, inventory, request, options, progress, false, true)
        .map(|detail| detail.report)
        .map_err(|err| with_external_files(err.error, &err.external_files_written))
}

fn run_inner(
    ctx: &Ctx,
    inventory: &GameInventory,
    request: &Mo2Request,
    options: RunOptions,
    progress: &dyn Fn(ImportProgress),
    only_enabled_mods: bool,
    check_space: bool,
) -> Result<RunDetail, Box<RunInnerError>> {
    crate::settings::admit_major_action(ctx)
        .map_err(|error| -> Box<RunInnerError> { ImportError::Other(error.to_string()).into() })?;
    let plan = plan(ctx, inventory, request)?;
    if check_space {
        let space = mo2_copy_space(
            ctx,
            std::slice::from_ref(&plan),
            plan.bytes,
            request.copy_saves,
        )?;
        if !options.mo2_allow_low_space {
            require_copy_space(&space, true)?;
        }
    }
    let install = inventory
        .installs
        .iter()
        .find(|i| {
            i.game == plan.game
                && normalise_path(&i.discovered.location) == normalise_path(&plan.install_location)
        })
        .ok_or_else(|| {
            ImportError::Other("the install vanished between planning and running".into())
        })?
        .clone();
    let def = ctx
        .games
        .game(&plan.game)
        .cloned()
        .ok_or_else(|| ImportError::Other("the game definition is missing".into()))?;
    let mut report = Mo2RunReport {
        plan: plan.clone(),
        interrupted: false,
        stored_mods: 0,
        instance_id: None,
        base_id: None,
        base_built: None,
        content_layers: 0,
        disabled_layers: 0,
        duplicates: Vec::new(),
        generated_layers: Vec::new(),
        plugins_written: None,
        plugin_findings: Vec::new(),
        inis_copied: Vec::new(),
        saves_copied: 0,
        saves_skipped_existing: 0,
        saves_folder: None,
        external_files_written: Vec::new(),
        tools_added: Vec::new(),
        next_steps: Vec::new(),
    };

    // 1. Bytes first: every listed mod (or enabled mods only for a merged base), as it is on disk.
    // The bar measures the mods alone: the overwrite folder is copied later and cannot be measured,
    // so adding its bytes here would stop the bar short of its end.
    let mods_to_store: Vec<(usize, &PlannedMod)> = plan
        .mods
        .iter()
        .enumerate()
        .filter(|(_, m)| !only_enabled_mods || m.enabled)
        .collect();
    let mods_total = mods_to_store.len();
    let mods_bytes: u64 = mods_to_store.iter().map(|(_, m)| m.bytes).sum();
    let mut stored: Vec<(usize, String)> = Vec::new();
    let mut bytes_done = 0u64;
    for (step, (plan_index, planned)) in mods_to_store.into_iter().enumerate() {
        progress(ImportProgress {
            phase: ImportPhase::Storing,
            current_mod: Some(planned.folder.clone()),
            mods_done: step,
            mods_total,
            bytes_done,
            bytes_total: mods_bytes,
        });
        let source = ContentSource::Mo2Import {
            setup: plan.setup.to_string_lossy().to_string(),
            mo2_folder: planned.folder.clone(),
            provenance: planned.provenance.clone(),
            added_at_unix_ms: content_store::now_unix_ms(),
        };
        let store_error = |e: ContentError| ImportError::Store {
            mod_folder: planned.folder.clone(),
            reason: e.to_string(),
        };
        let files = collect_mod_files(&planned.path).map_err(store_error)?.files;
        let outcome = content_store::add_collected(ctx, &planned.folder, files, source)
            .map_err(store_error)?;
        stored.push((plan_index, outcome.item().item_id.clone()));
        bytes_done += planned.bytes;
        report.stored_mods += 1;
        progress(ImportProgress {
            phase: ImportPhase::Storing,
            current_mod: None,
            mods_done: step + 1,
            mods_total,
            bytes_done,
            bytes_total: mods_bytes,
        });
        if options
            .stop_after_mods
            .is_some_and(|n| report.stored_mods >= n)
            && step + 1 < mods_total
        {
            report.interrupted = true;
            return Ok(RunDetail {
                report,
                overwrite_item: None,
            });
        }
    }

    let phase = |phase: ImportPhase| {
        progress(ImportProgress {
            phase,
            current_mod: None,
            mods_done: mods_total,
            mods_total,
            bytes_done,
            bytes_total: mods_bytes,
        })
    };

    // `overwrite`: the rest becomes one content layer; the tools' files were split off below.
    if plan.overwrite.present {
        phase(ImportPhase::Overwrite);
    }
    let overwrite_split = if plan.overwrite.present {
        let files = content_store::collect_folder_files(&plan.overwrite.folder)
            .map_err(|e| ImportError::OverwriteUnreadable(e.to_string()))?;
        Some(split_overwrite(ctx, &def, files))
    } else {
        None
    };
    let overwrite_item = match &overwrite_split {
        Some(split) if !split.rest.is_empty() => {
            let source = ContentSource::Mo2Import {
                setup: plan.setup.to_string_lossy().to_string(),
                mo2_folder: "overwrite".into(),
                provenance: Mo2Provenance::Absent,
                added_at_unix_ms: content_store::now_unix_ms(),
            };
            let files = split.rest.clone();
            let outcome = content_store::add_collected(ctx, OVERWRITE_LAYER_NAME, files, source)?;
            Some(outcome.item().item_id.clone())
        }
        _ => None,
    };

    // 2. The instance, made only now that everything is stored.
    phase(ImportPhase::Instance);
    let outcome = game_instance::create_with_options(
        ctx,
        &install,
        &def,
        &plan.instance_name,
        None,
        BaseMode::Linked,
        BuildOptions::default(),
        &|_| {},
    )?;
    let instance_id = outcome.instance_id.clone();
    report.instance_id = Some(instance_id.clone());
    report.base_id = match &outcome.base {
        BaseReference::Pinned { id, .. } => Some(id.clone()),
        BaseReference::Unpinned { .. } => None,
    };
    report.base_built = outcome
        .build_outcome
        .as_ref()
        .map(|b| matches!(b, BuildOutcome::Built { .. }));

    // Everything from here sets the new instance up. If any of it fails, the half-made instance is
    // removed, so a second run starts clean rather than being refused as already imported.
    let mut external_files_written: Vec<PathBuf> = Vec::new();
    let populated: Result<(), ImportError> = (|| {
        let mut manifest: GameInstanceManifest = game_instance::get_manifest(ctx, &instance_id)?;
        manifest.imported_from = Some(ImportRecord {
            kind: "mo2".into(),
            setup: plan.setup.to_string_lossy().to_string(),
            profile: plan.profile.clone(),
            imported_at_unix_ms: content_store::now_unix_ms(),
        });
        game_deploy::write_instance_manifest_atomic(ctx, &instance_id, &manifest)?;

        // 3. Content layers, lowest priority first: the last line of modlist.txt is the lowest layer.
        phase(ImportPhase::Layers);
        let mount = mount_point(&def);
        let mount_arg = if mount.is_empty() {
            None
        } else {
            Some(mount.as_str())
        };
        for (index, item_id) in stored.iter().rev() {
            let planned = &plan.mods[*index];
            let existing = game_instance::get_manifest(ctx, &instance_id)?
            .layers
            .layers()
            .iter()
            .any(|l| matches!(&l.source, agora_game_api::LayerSource::Content { content } if content == item_id));
            if existing {
                report.duplicates.push(format!(
                    "{} (same bytes as a layer already here)",
                    planned.folder
                ));
                if planned.enabled {
                    game_deploy::set_content_enabled(ctx, &instance_id, item_id, true)?;
                }
                continue;
            }
            add_imported_mod(ctx, &instance_id, &def, item_id)?;
            report.content_layers += 1;
            if !planned.enabled {
                game_deploy::set_content_enabled(ctx, &instance_id, item_id, false)?;
                report.disabled_layers += 1;
            }
        }
        if let Some(item_id) = &overwrite_item {
            let existing = game_instance::get_manifest(ctx, &instance_id)?
                .layers
                .layers()
                .iter()
                .any(|l| matches!(&l.source, agora_game_api::LayerSource::Content { content } if content == item_id));
            if existing {
                game_deploy::set_content_enabled(ctx, &instance_id, item_id, true)?;
            } else {
                game_deploy::add_content(ctx, &instance_id, item_id, mount_arg, None)?;
                report.content_layers += 1;
            }
        }

        // 4. Generated layers, one per tool, from the files the tools claim.
        if let Some(split) = &overwrite_split {
            for (tool, claimed) in &split.generated {
                let files: Vec<(String, PathBuf)> = claimed
                    .iter()
                    .map(|(game, _, abs)| (game.clone(), abs.clone()))
                    .collect();
                game_tools::import_output(ctx, &instance_id, &def, tool, &files)?;
                report
                    .generated_layers
                    .push(format!("{tool} ({} files, inputs unknown)", files.len()));
            }
        }

        // 5. The plugin list: MO2's order and activation, and its locks.
        phase(ImportPhase::Finishing);
        if plan.plugins.kept {
            let lines: Vec<(String, bool)> = plan
                .plugins
                .lines
                .iter()
                .map(|l| (l.name.clone(), l.active))
                .collect();
            let managed: Vec<String> = plan
                .plugins
                .lines
                .iter()
                .filter(|l| l.managed)
                .map(|l| l.name.clone())
                .collect();
            let guard = crate::instance_runtime::InstanceGuard::for_mutation(
                ctx,
                &instance_id,
                "mo2-import-plugins",
            )
            .map_err(|error| ImportError::Other(error.to_string()))?;
            game_plugins::import_list_in_locked(
                ctx,
                &guard,
                &def,
                None,
                &lines,
                &managed,
                &plan.plugins.locked,
            )?;
            report.plugins_written = Some(lines.len());
            // The order MO2 kept is checked against the game's rules; a finding is reported, not fixed.
            let findings = game_load_order::check(ctx, &instance_id, &def)?;
            if !findings.is_empty() {
                report.plugin_findings = game_load_order::describe_findings(&findings)
                    .split("; ")
                    .map(str::to_string)
                    .collect();
            }
        }

        // 6. Local INIs: the profile's copies become the instance's copies.
        for ini in &plan.inis {
            let bytes = std::fs::read(&ini.from)?;
            let dest = game_ini::join_rel(
                &ctx.paths
                    .instance_dir(&instance_id)
                    .map_err(|e| ImportError::Other(e.to_string()))?,
                &ini.instance_path,
            );
            game_ini::write_atomic(&dest, &bytes)?;
            report.inis_copied.push(ini.name.clone());
        }

        // 7. Saves: the choice is `own`. Copying into Documents needs the flag.
        if plan.saves.local {
            let folder = game_saves::set_choice_inner(
                ctx,
                &instance_id,
                &def,
                SavesChoice::Own,
                request.copy_saves,
                None,
            )?
            .in_use
            .path;
            report.saves_folder = Some(folder.clone());
            if request.copy_saves {
                if let Some(from) = &plan.saves.from {
                    (report.saves_copied, report.saves_skipped_existing) =
                        copy_mo2_saves(ctx, from, &folder, &mut external_files_written)?;
                }
            } else if plan.saves.files > 0 {
                report.next_steps.push(format!(
                    "Agora did not copy {} save file(s) (saves go under Documents, which needs --copy-saves). To copy them by hand, copy the files in {} into {}",
                    plan.saves.files,
                    plan.saves.from.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                    folder.display()
                ));
            }
        }

        Ok(())
    })();
    if let Err(error) = populated {
        return Err(Box::new(RunInnerError {
            error: abandon_half_made_instance(ctx, &instance_id, error),
            external_files_written,
        }));
    }
    report.external_files_written = external_files_written;

    // 8. MO2's executables become the instance's own tools. A tool that cannot be added is a note,
    // never a failed import: the instance is complete without it.
    import_executables(ctx, &def, &plan, &instance_id, &mut report);

    report.next_steps.extend(plan.problems.iter().map(|p| {
        format!(
            "line {}: {} was not imported: {}",
            p.line.map(|l| l.to_string()).unwrap_or_default(),
            p.entry,
            p.reason
        )
    }));
    Ok(RunDetail {
        report,
        overwrite_item,
    })
}

/// The folders of `path` below `folder`, compared without case and without caring whether the
/// separators are `/` or `\`. `None` when `path` is not inside `folder`.
fn components_below(path: &str, folder: &Path) -> Option<Vec<String>> {
    let split = |text: &str| -> Vec<String> {
        text.split(['/', '\\'])
            .filter(|segment| !segment.is_empty())
            .map(str::to_string)
            .collect()
    };
    let path = split(path);
    let folder = split(&folder.to_string_lossy());
    if folder.is_empty() || path.len() <= folder.len() {
        return None;
    }
    let inside = folder
        .iter()
        .zip(&path)
        .all(|(a, b)| fold_path_case(a) == fold_path_case(b));
    inside.then(|| path[folder.len()..].to_vec())
}

/// What one of MO2's executables becomes: a tool for the instance, a note saying why it is not
/// one, or nothing for the programs Agora runs itself (the game and its launchers, MO2's own
/// helpers) and the ones hidden in MO2.
fn executable_to_tool(
    exe: &mo2::Mo2Executable,
    ini: &Mo2Ini,
    ini_dir: &Path,
    plan: &Mo2Plan,
    mount: &str,
) -> Option<Result<game_user_tools::NewUserTool, String>> {
    if exe.hide {
        return None;
    }
    let binary = exe.binary.trim();
    let title = if exe.title.trim().is_empty() {
        binary.to_string()
    } else {
        exe.title.trim().to_string()
    };
    let tool = |path: String| game_user_tools::NewUserTool {
        name: exe.title.trim().to_string(),
        exe: path,
        args: mo2::split_arguments(&exe.arguments),
        output_is_mod: false,
        output_folder: None,
        keeps_output: false,
    };
    if let Some(rest) = components_below(binary, &ini.mods) {
        let (folder, inner) = rest.split_first()?;
        let planned = plan
            .mods
            .iter()
            .find(|m| fold_path_case(&m.folder) == fold_path_case(folder));
        if planned.is_none() || inner.is_empty() {
            return Some(Err(format!(
                "{title} is in the mod folder '{folder}', which this import did not bring over"
            )));
        }
        let inner = inner.join("/");
        let path = if mount.is_empty() {
            inner
        } else {
            format!("{}/{inner}", mount.trim_end_matches('/'))
        };
        return Some(Ok(tool(path)));
    }
    if components_below(binary, &ini.overwrite).is_some() {
        return Some(Err(format!(
            "{title} is in MO2's overwrite folder; add it by hand from the Tools tab if you need it"
        )));
    }
    if components_below(binary, &plan.install_location).is_some()
        || components_below(binary, &ini.base).is_some()
        || components_below(binary, ini_dir).is_some()
    {
        return None;
    }
    if !Path::new(binary).is_absolute() {
        return Some(Err(format!(
            "{title} names '{binary}', which is not a full path"
        )));
    }
    Some(Ok(tool(binary.to_string())))
}

/// Step 8 of an import: add the setup's executables to the instance's own tools, and say in the
/// report what was added and what was not.
fn import_executables(
    ctx: &Ctx,
    def: &GameDefinition,
    plan: &Mo2Plan,
    instance_id: &str,
    report: &mut Mo2RunReport,
) {
    let text = match read_text_optional(&plan.setup) {
        Ok(Some(text)) => text,
        Ok(None) => return,
        Err(error) => {
            report.next_steps.push(format!(
                "MO2's executables were not read, so none were added as tools: {error}"
            ));
            return;
        }
    };
    let ini_dir = plan
        .setup
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let ini = mo2::parse_ini(&text, ini_dir.clone());
    let mount = mount_point(def);
    let mut entries = Vec::new();
    for exe in mo2::parse_executables(&text) {
        match executable_to_tool(&exe, &ini, &ini_dir, plan, &mount) {
            Some(Ok(entry)) => entries.push(entry),
            Some(Err(note)) => report.next_steps.push(format!("tool not added: {note}")),
            None => {}
        }
    }
    match game_user_tools::import_tools(ctx, instance_id, entries) {
        Ok(answers) => {
            for answer in answers {
                match answer {
                    game_user_tools::ImportedTool::Added(tool) => {
                        report.tools_added.push(tool.name)
                    }
                    game_user_tools::ImportedTool::Skipped { name, reason } => report
                        .next_steps
                        .push(format!("tool not added: {name}: {reason}")),
                    game_user_tools::ImportedTool::AlreadyDetected { .. }
                    | game_user_tools::ImportedTool::AlreadyListed { .. } => {}
                }
            }
        }
        Err(error) => report.next_steps.push(format!(
            "MO2's executables were not added as tools: {error}"
        )),
    }
}

// ---------------------------------------------------------------------------
// Several MO2 profiles
// ---------------------------------------------------------------------------

/// Read a setup's profiles and the mods each enables, for a grouping. Reads the
/// setup only.
pub fn mo2_profile_sets(ini_path: &Path) -> Result<Vec<profiles::ProfileSet>, ImportError> {
    let setup = inspect_setup(ini_path)?;
    let ini_text = read_text_optional(ini_path)?.unwrap_or_default();
    let ini_dir = ini_path.parent().map(Path::to_path_buf).unwrap_or_default();
    let ini = mo2::parse_ini(&ini_text, ini_dir);
    let mut profiles = Vec::new();
    for name in setup.profiles {
        let modlist =
            read_text_optional(&ini.profiles.join(&name).join("modlist.txt"))?.unwrap_or_default();
        let enabled = mo2::parse_modlist(&modlist)
            .into_iter()
            .filter(|line| line.state == mo2::ModState::Enabled)
            .map(|line| line.name)
            .collect();
        profiles.push(profiles::ProfileSet { name, enabled });
    }
    Ok(profiles)
}

/// What importing several MO2 profiles would do, read and checked.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Mo2MultiPlan {
    pub grouping: profiles::Grouping,
    pub profiles: Vec<String>,
    pub plans: Vec<Mo2Plan>,
    pub bytes: u64,
    pub free_bytes: Option<u64>,
    pub fits: bool,
    pub suggestion: profiles::Suggestion,
    pub warnings: Vec<String>,
    #[serde(skip)]
    copy_space: Vec<CopySpace>,
}

pub fn mo2_plan_profiles(
    ctx: &Ctx,
    inventory: &GameInventory,
    base: &Mo2Request,
    profiles: &[String],
    grouping: profiles::Grouping,
) -> Result<Mo2MultiPlan, ImportError> {
    if profiles.is_empty() {
        return Err(ImportError::NoProfiles);
    }
    let sets = mo2_profile_sets(&base.ini_path)?;
    let mut plans = Vec::with_capacity(profiles.len());
    for profile in profiles {
        let request = Mo2Request {
            profile: profile.clone(),
            ..base.clone()
        };
        plans.push(plan(ctx, inventory, &request)?);
    }
    let copy_space = mo2_copy_space(
        ctx,
        &plans,
        multi_content_bytes(&plans, grouping, base.all_mods),
        base.copy_saves,
    )?;
    let bytes = copy_space
        .iter()
        .map(|volume| volume.bytes)
        .fold(0, u64::saturating_add);
    let free_bytes = copy_space[0].free;
    let space_check = require_copy_space(&copy_space, true);
    let fits = space_check.is_ok();
    let suggestion = profiles::suggest_grouping(&sets);
    let mut warnings = Vec::new();
    if let Err(error) = space_check {
        warnings.push(error.to_string());
    }
    if suggestion.groups.len() > 1 {
        warnings.push(suggestion.note.clone());
    }
    Ok(Mo2MultiPlan {
        grouping,
        profiles: profiles.to_vec(),
        plans,
        bytes,
        free_bytes,
        fits,
        suggestion,
        warnings,
        copy_space,
    })
}

/// Outcome of one profile in a multi-profile MO2 import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mo2ProfileOutcome {
    pub profile: String,
    /// The created instance id (or the shared instance id in merged mode), or `None` if this
    /// profile failed to import.
    pub instance_id: Option<String>,
    /// Error message when importing this profile failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Files the import wrote outside the instance folder (such as copied saves under Documents),
    /// kept even when a later step failed so nothing is silently forgotten.
    #[serde(default)]
    pub external_files_written: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saves_folder: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_saves_from: Option<PathBuf>,
}

impl Mo2ProfileOutcome {
    fn manual_saves_source(plan: &SavesPlan, copy_saves: bool) -> Option<PathBuf> {
        plan.from
            .clone()
            .filter(|_| !copy_saves && plan.local && plan.files > 0)
    }
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Mo2MultiReport {
    pub plan: Mo2MultiPlan,
    pub instances: Vec<String>,
    pub loadouts: Vec<String>,
    /// Per-profile result (instance id or error) and any files written outside the instance.
    #[serde(default)]
    pub profiles: Vec<Mo2ProfileOutcome>,
}

fn add_mo2_mod_to_merged(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    plan: &Mo2Plan,
    item: &PlannedMod,
) -> Result<String, ImportError> {
    let source = ContentSource::Mo2Import {
        setup: plan.setup.to_string_lossy().to_string(),
        mo2_folder: item.folder.clone(),
        provenance: item.provenance.clone(),
        added_at_unix_ms: content_store::now_unix_ms(),
    };
    let files = collect_mod_files(&item.path)
        .map_err(|e| ImportError::Store {
            mod_folder: item.folder.clone(),
            reason: e.to_string(),
        })?
        .files;
    let outcome = content_store::add_collected(ctx, &item.folder, files, source).map_err(|e| {
        ImportError::Store {
            mod_folder: item.folder.clone(),
            reason: e.to_string(),
        }
    })?;
    let item_id = outcome.item().item_id.clone();
    let manifest = game_instance::get_manifest(ctx, instance_id)?;
    let present = manifest.layers.layers().iter().any(|layer| {
        matches!(&layer.source, agora_game_api::LayerSource::Content { content } if content == &item_id)
    });
    if !present {
        add_imported_mod(ctx, instance_id, definition, &item_id).map_err(|e| {
            ImportError::Other(format!(
                "'{}' could not be put on the merged instance: {e}",
                item.folder
            ))
        })?;
    }
    Ok(item_id)
}

struct MergedLayers {
    layer_mods: HashMap<String, Vec<String>>,
    folder_to_layer: HashMap<String, String>,
    overwrite_layer_id: Option<String>,
}

fn mo2_state_for_merge(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    plan: &Mo2Plan,
    profile_dir: &Path,
    merged: &MergedLayers,
) -> Result<crate::loadout::game::GameLoadout, ImportError> {
    let manifest = game_instance::get_manifest(ctx, instance_id)?;
    let store = game_ini::store_of(ctx, instance_id)?;
    let overwrite_layer_id = merged.overwrite_layer_id.as_deref();

    let enabled: HashSet<String> = plan
        .mods
        .iter()
        .filter(|m| m.enabled)
        .map(|m| fold_path_case(&m.folder))
        .collect();
    let mut content = Vec::new();
    for layer in manifest.layers.layers() {
        if matches!(
            layer.source,
            agora_game_api::LayerSource::Content { .. }
                | agora_game_api::LayerSource::InstanceContent { .. }
        ) {
            let id = layer.id.as_str().to_string();
            let is_overwrite = overwrite_layer_id == Some(id.as_str());
            let is_enabled = is_overwrite
                || merged
                    .layer_mods
                    .get(id.as_str())
                    .is_some_and(|folders| folders.iter().any(|folder| enabled.contains(folder)));
            content.push(crate::loadout::game::GameLoadoutContent {
                item: id,
                enabled: is_enabled,
            });
        }
    }

    // Order content layers lowest-priority first (matching LayerStack): `plan.mods` is highest
    // priority first. Enabled entries take precedence over disabled aliases of the same layer.
    // MO2's shared overwrite layer always sits on top of every mod.
    let mut layer_rank: HashMap<String, usize> = HashMap::new();
    for (idx, m) in plan.mods.iter().enumerate() {
        if m.enabled {
            if let Some(layer_id) = merged.folder_to_layer.get(&fold_path_case(&m.folder)) {
                if overwrite_layer_id != Some(layer_id.as_str()) {
                    layer_rank.entry(layer_id.clone()).or_insert(idx);
                }
            }
        }
    }
    for (idx, m) in plan.mods.iter().enumerate() {
        if !m.enabled {
            if let Some(layer_id) = merged.folder_to_layer.get(&fold_path_case(&m.folder)) {
                if overwrite_layer_id != Some(layer_id.as_str()) {
                    layer_rank.entry(layer_id.clone()).or_insert(idx);
                }
            }
        }
    }
    let mut ranked: Vec<(usize, String)> = layer_rank
        .into_iter()
        .map(|(layer_id, idx)| (idx, layer_id))
        .collect();
    // Higher modlist index = lower priority = earlier in LayerStack.
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut layer_order: Vec<String> = ranked.into_iter().map(|(_, id)| id).collect();
    let placed: HashSet<&str> = layer_order.iter().map(String::as_str).collect();
    let mut rest: Vec<String> = content
        .iter()
        .filter(|item| {
            !placed.contains(item.item.as_str()) && overwrite_layer_id != Some(item.item.as_str())
        })
        .map(|item| item.item.clone())
        .collect();
    layer_order.append(&mut rest);
    if let Some(ow) = overwrite_layer_id {
        if content.iter().any(|item| item.item == ow) {
            layer_order.push(ow.to_string());
        }
    }

    // Start from the shared base (every list and INI absent = None) rather than capturing
    // profile 1's state, so later profiles never inherit profile 1's private settings.
    let own_plugins = profile_dir.join("plugins.txt").is_file();
    let first_rule = definition.load_orders.first();
    let plugin_contents = if own_plugins && plan.plugins.kept {
        first_rule.map(|rule| {
            let lines: Vec<(String, bool)> = plan
                .plugins
                .lines
                .iter()
                .map(|line| (line.name.clone(), line.active))
                .collect();
            crate::game_plugins::list_bytes(rule, &lines)
        })
    } else {
        None
    };
    let mut plugin_lists: Vec<crate::loadout::game::GameLoadoutPluginList> = definition
        .load_orders
        .iter()
        .map(|rule| crate::loadout::game::GameLoadoutPluginList {
            list: rule.id.clone(),
            contents: None,
        })
        .collect();
    if let Some(rule) = first_rule {
        if let Some(list) = plugin_lists.iter_mut().find(|l| l.list == rule.id) {
            list.contents = plugin_contents.clone();
        }
    }

    let mut inis: Vec<crate::loadout::game::GameLoadoutIni> = definition
        .user_files
        .iter()
        .filter(|m| m.applies_to_store(&store))
        .map(|mapping| crate::loadout::game::GameLoadoutIni {
            file: mapping.instance_path.as_str().to_string(),
            contents: None,
        })
        .collect();
    for ini in &plan.inis {
        let contents = match std::fs::read(&ini.from) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                return Err(ImportError::Other(format!(
                    "the profile's INI {} could not be read: {e}",
                    ini.from.display()
                )))
            }
        };
        if let Some(existing) = inis.iter_mut().find(|i| i.file == ini.instance_path) {
            existing.contents = contents;
        } else {
            inis.push(crate::loadout::game::GameLoadoutIni {
                file: ini.instance_path.clone(),
                contents,
            });
        }
    }
    // The game's plugin list is also a user file, so keep its INI-shaped entry in step with
    // `plugin_lists` rather than deleting it after writing the plugin list.
    if let Some(rule) = first_rule {
        if let Some(ini) = inis.iter_mut().find(|ini| ini.file == rule.file.as_str()) {
            ini.contents = plugin_contents;
        }
    }

    let rules = definition
        .load_orders
        .iter()
        .map(|rule| crate::loadout::game::GameLoadoutRules {
            list: rule.id.clone(),
            rules: Vec::new(),
        })
        .collect();

    Ok(crate::loadout::game::GameLoadout {
        content,
        layer_order,
        plugin_lists,
        inis,
        rules,
        saves: if plan.saves.local {
            SavesChoice::Own
        } else {
            SavesChoice::Shared
        },
        // Each merged profile with local saves gets its own scoped folder under the instance.
        save_folder: plan.saves.local.then(|| plan.profile.clone()),
    })
}

pub fn mo2_run_profiles(
    ctx: &Ctx,
    inventory: &GameInventory,
    base: &Mo2Request,
    profiles: &[String],
    grouping: profiles::Grouping,
    options: RunOptions,
    progress: &dyn Fn(ImportProgress),
) -> Result<Mo2MultiReport, ImportError> {
    let multi = mo2_plan_profiles(ctx, inventory, base, profiles, grouping)?;
    if !options.mo2_allow_low_space {
        require_copy_space(&multi.copy_space, true)?;
    }
    match grouping {
        profiles::Grouping::Separate => {
            let mut instances = Vec::new();
            let mut outcomes = Vec::with_capacity(profiles.len());
            for profile in profiles {
                let request = Mo2Request {
                    profile: profile.clone(),
                    name: Some(
                        base.name
                            .clone()
                            .map(|name| format!("{name} ({profile})"))
                            .unwrap_or_else(|| profile.clone()),
                    ),
                    ..base.clone()
                };
                match run_inner(
                    ctx,
                    inventory,
                    &request,
                    options,
                    progress,
                    !base.all_mods,
                    false,
                ) {
                    Ok(detail) => {
                        let report = detail.report;
                        if let Some(instance) = &report.instance_id {
                            instances.push(instance.clone());
                        }
                        outcomes.push(Mo2ProfileOutcome {
                            profile: profile.clone(),
                            instance_id: report.instance_id,
                            error: None,
                            external_files_written: report.external_files_written,
                            saves_folder: report.saves_folder,
                            manual_saves_from: Mo2ProfileOutcome::manual_saves_source(
                                &report.plan.saves,
                                request.copy_saves,
                            ),
                        });
                    }
                    Err(err) => {
                        outcomes.push(Mo2ProfileOutcome {
                            profile: profile.clone(),
                            instance_id: None,
                            error: Some(err.error.to_string()),
                            external_files_written: err.external_files_written,
                            saves_folder: None,
                            manual_saves_from: None,
                        });
                    }
                }
            }
            Ok(Mo2MultiReport {
                plan: multi,
                instances,
                loadouts: Vec::new(),
                profiles: outcomes,
            })
        }
        profiles::Grouping::Merged => {
            let request = Mo2Request {
                profile: profiles[0].clone(),
                // The merged branch copies each local-save profile into its own scoped folder.
                copy_saves: false,
                ..base.clone()
            };
            let detail = run_inner(ctx, inventory, &request, options, progress, true, false)
                .map_err(|err| err.error)?;
            let report = detail.report;
            let overwrite_item = detail.overwrite_item;
            let instance_id = report
                .instance_id
                .clone()
                .ok_or_else(|| ImportError::Other("the base import made no instance".into()))?;

            // Everything after the first profile's instance exists is one recoverable unit:
            // any failure removes the half-made instance so a normal retry succeeds cleanly
            // instead of hitting AlreadyImported.
            let mut copied_saves_all: Vec<PathBuf> = Vec::new();
            let merged = (|| -> Result<(Vec<String>, Vec<Mo2ProfileOutcome>), ImportError> {
                let definition = ctx
                    .games
                    .game(&multi.plans[0].game)
                    .cloned()
                    .ok_or_else(|| ImportError::Other("the game definition is missing".into()))?;

                let mut folder_to_item: HashMap<String, String> = HashMap::new();
                for profile_plan in &multi.plans {
                    for item in profile_plan.mods.iter().filter(|m| m.enabled) {
                        let key = fold_path_case(&item.folder);
                        if folder_to_item.contains_key(&key) {
                            continue;
                        }
                        let item_id = add_mo2_mod_to_merged(
                            ctx,
                            &instance_id,
                            &definition,
                            profile_plan,
                            item,
                        )?;
                        folder_to_item.insert(key, item_id);
                    }
                }
                let mut item_folders: HashMap<String, Vec<String>> = HashMap::new();
                for (folder_key, item_id) in &folder_to_item {
                    item_folders
                        .entry(item_id.clone())
                        .or_default()
                        .push(folder_key.clone());
                }
                let manifest = game_instance::get_manifest(ctx, &instance_id)?;
                let mut layer_mods: HashMap<String, Vec<String>> = HashMap::new();
                let mut item_to_layer: HashMap<String, String> = HashMap::new();
                for layer in manifest.layers.layers() {
                    if let agora_game_api::LayerSource::Content { content } = &layer.source {
                        layer_mods.insert(
                            layer.id.as_str().to_string(),
                            item_folders.get(content).cloned().unwrap_or_default(),
                        );
                        item_to_layer.insert(content.clone(), layer.id.as_str().to_string());
                    }
                }
                let folder_to_layer: HashMap<String, String> = folder_to_item
                    .iter()
                    .filter_map(|(folder_key, item_id)| {
                        item_to_layer
                            .get(item_id)
                            .map(|layer_id| (folder_key.clone(), layer_id.clone()))
                    })
                    .collect();

                let overwrite_layer_id = overwrite_item
                    .as_ref()
                    .and_then(|item_id| item_to_layer.get(item_id).cloned());

                let merged_layers = MergedLayers {
                    layer_mods,
                    folder_to_layer,
                    overwrite_layer_id,
                };

                let ini_text = read_text_optional(&base.ini_path)?.unwrap_or_default();
                let ini_dir = base
                    .ini_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                let mo2_ini = mo2::parse_ini(&ini_text, ini_dir);

                let mut loadouts = Vec::new();
                for (profile, profile_plan) in profiles.iter().zip(multi.plans.iter()) {
                    let profile_dir = mo2_ini.profiles.join(profile);
                    let state = mo2_state_for_merge(
                        ctx,
                        &instance_id,
                        &definition,
                        profile_plan,
                        &profile_dir,
                        &merged_layers,
                    )?;
                    crate::loadout::game::save_game_profile(ctx, &instance_id, profile, state)
                        .map_err(ImportError::Other)?;
                    loadouts.push(profile.clone());
                }
                crate::loadout::game::apply_game_profile_with_undo(
                    ctx,
                    &instance_id,
                    &definition,
                    &profiles[0],
                    false,
                )
                .map_err(|e| ImportError::Other(e.to_string()))?;

                // Each local-save profile's loadout folder, Proton prefix included, is reported
                // whether or not the saves are copied, as the separate path reports it: without
                // `--copy-saves` the player needs it to copy them by hand. Only a copy may fail
                // the import; finding the folder just for the report is best effort.
                let mut per_profile_external: HashMap<String, Vec<PathBuf>> = HashMap::new();
                let mut per_profile_folder: HashMap<String, PathBuf> = HashMap::new();
                let store = if base.copy_saves {
                    Some(game_ini::store_of(ctx, &instance_id)?)
                } else {
                    game_ini::store_of(ctx, &instance_id).ok()
                };
                if let Some(store) = &store {
                    if let Some(rule) = game_saves::rule_for(&definition, store) {
                        for (profile, profile_plan) in profiles.iter().zip(multi.plans.iter()) {
                            if !profile_plan.saves.local {
                                continue;
                            }
                            let folder = game_saves::own_folder_for_instance(
                                ctx,
                                &instance_id,
                                rule,
                                store,
                                Some(profile),
                            );
                            let folder = match folder {
                                Ok(folder) => folder,
                                Err(error) if base.copy_saves => return Err(error.into()),
                                Err(_) => continue,
                            };
                            per_profile_folder.insert(profile.clone(), folder.clone());
                            if !base.copy_saves {
                                continue;
                            }
                            let Some(from) = &profile_plan.saves.from else {
                                continue;
                            };
                            let before = copied_saves_all.len();
                            copy_mo2_saves(ctx, from, &folder, &mut copied_saves_all)?;
                            per_profile_external
                                .insert(profile.clone(), copied_saves_all[before..].to_vec());
                        }
                    }
                }

                let outcomes = profiles
                    .iter()
                    .zip(multi.plans.iter())
                    .map(|(profile, profile_plan)| Mo2ProfileOutcome {
                        profile: profile.clone(),
                        instance_id: Some(instance_id.clone()),
                        error: None,
                        external_files_written: per_profile_external
                            .remove(profile)
                            .unwrap_or_default(),
                        saves_folder: per_profile_folder.remove(profile),
                        manual_saves_from: Mo2ProfileOutcome::manual_saves_source(
                            &profile_plan.saves,
                            base.copy_saves,
                        ),
                    })
                    .collect();

                Ok((loadouts, outcomes))
            })();

            match merged {
                Ok((loadouts, outcomes)) => Ok(Mo2MultiReport {
                    plan: multi,
                    instances: vec![instance_id],
                    loadouts,
                    profiles: outcomes,
                }),
                Err(error) => {
                    let error = with_external_files(error, &copied_saves_all);
                    Err(abandon_half_made_instance(ctx, &instance_id, error))
                }
            }
        }
    }
}

#[cfg(test)]
mod case_fold_review_tests {
    use super::*;

    #[test]
    fn drive_scan_skips_windows_recycle_bin_and_program_files_whatever_their_case() {
        // SKIPPED_DIRS is lower-case and `name` is now upper-cased by fold_path_case, so the skip
        // never matches: the scan walks into WINDOWS, $RECYCLE.BIN and PROGRAM FILES.
        let root =
            std::env::temp_dir().join(format!("agora-review-drive-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in [
            "Windows",
            "Program Files (x86)/Mod Organizer 2",
            "$Recycle.Bin",
            "Games/MO2",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("ModOrganizer.ini"), b"[General]\n").unwrap();
        }

        let mut found = Vec::new();
        scan_dir(&root, 0, &mut found);
        let _ = std::fs::remove_dir_all(&root);

        let paths: Vec<PathBuf> = found.into_iter().map(|(path, _)| path).collect();
        assert_eq!(
            paths,
            vec![root.join("Games").join("MO2").join("ModOrganizer.ini")]
        );
    }
}
