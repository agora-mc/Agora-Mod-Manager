//! Pinned bases for game instances (MASTER_SPEC §26.4).
//!
//! A pinned base is a private copy of one game version that every instance
//! pinned to that version runs from, so a store update cannot break an instance.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use agora_game_api::{
    fold_path_case, FrameworkDefinition, GameDefinition, InstallId, RuntimeIdentity, VolumeInfo,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app_paths::AppPaths;
use crate::game_discovery::volume::VolumeDetector;
use crate::game_registry::{IdentifiedInstall, RuntimeResolution, PLAYER_VERSION_SOURCE};

pub use agora_game_api::BaseMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileIdentity {
    pub volume: u64,
    pub index: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseFile {
    pub path: String, // relative, '/'-separated, as RelPath normalises it
    pub size: u64,
    pub sha256: String, // lowercase hex
    pub linked: bool,
    pub identity: Option<FileIdentity>, // of the base file, recorded after it is created
    pub modified_unix_ms: i64,          // of the base file
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseManifest {
    pub manifest_version: u32, // 1
    pub base_id: String,
    pub runtime: RuntimeIdentity,
    /// Recorded for a base built with a player-stated version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_source: Option<String>,
    pub mode: BaseMode,
    pub source_install: InstallId,
    #[serde(default)]
    pub source_product: Option<String>,
    pub source_location: PathBuf,
    pub location: PathBuf, // the base's own folder
    pub created_unix_ms: i64,
    pub files: Vec<BaseFile>, // sorted by path
    pub skipped: Vec<String>, // source entries not copied (symlinks, junctions), with reasons
    /// Frameworks whose marker the source install had but whose declared required files were not
    /// all there. Recorded at pin time so an incomplete pin is visible even before a check.
    #[serde(default)]
    pub incomplete_frameworks: Vec<IncompleteFramework>,
}

/// A framework installed in a source install with files it declares missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncompleteFramework {
    pub framework: String,
    pub name: String,
    /// The declared game paths the source install did not have.
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BuildOutcome {
    Built {
        manifest: BaseManifest,
        linked_bytes: u64,
        copied_bytes: u64,
    },
    Existing(BaseManifest),
}

impl BuildOutcome {
    pub fn manifest(&self) -> &BaseManifest {
        match self {
            BuildOutcome::Built { manifest, .. } => manifest,
            BuildOutcome::Existing(manifest) => manifest,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildProgress {
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_hashed: u64,
    pub bytes_total: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildOptions {
    pub include_excluded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyDepth {
    Quick,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProblemKind {
    Missing,
    SizeChanged { expected: u64, actual: u64 },
    ContentChanged,
    Unexpected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseProblem {
    pub path: String,
    pub kind: ProblemKind,
    /// The file is hardlinked to the store install, so a change to it is a
    /// change to the store install too. Until the write layer of Phase 3
    /// exists, an undeclared write to a linked file reaches the store.
    #[serde(default)]
    pub linked_to_store: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseVerification {
    pub checked: usize,
    pub hashed: usize,
    #[serde(default)]
    pub game_writes: Vec<String>,
    pub problems: Vec<BaseProblem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaseListing {
    pub manifest: BaseManifest,
    pub present: bool,
}

/// A readable, offline, or damaged base record. Each remains visible until the user removes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BaseEntry {
    Readable(Box<BaseListing>),
    Offline(Box<OfflineBase>),
    Damaged(DamagedBase),
}

impl BaseEntry {
    /// The base's id: from the manifest when it reads, otherwise from the file name.
    pub fn base_id(&self) -> &str {
        match self {
            BaseEntry::Readable(listing) => &listing.manifest.base_id,
            BaseEntry::Offline(base) => &base.manifest.base_id,
            BaseEntry::Damaged(damaged) => &damaged.base_id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineBase {
    pub manifest: BaseManifest,
    pub root: OfflineBaseRoot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineBaseRoot {
    pub path: PathBuf,
    pub unverified: bool,
}

impl std::fmt::Display for OfflineBaseRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.unverified {
            write!(
                f,
                "on an unverified drive at {} (the registration has no complete device identity)",
                self.path.display()
            )
        } else {
            write!(
                f,
                "on a drive that is not connected at {}",
                self.path.display()
            )
        }
    }
}

/// A manifest file in the bases folder that cannot be read as a base record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DamagedBase {
    /// The file name without `.json`. Not checked here; removal checks it.
    pub base_id: String,
    pub manifest_path: PathBuf,
    /// Why the record cannot be used, naming the file and the cause.
    pub error: String,
}

#[derive(Debug, thiserror::Error)]
pub enum BaseError {
    #[error("install runtime is unknown or unidentified")]
    RuntimeUnknown,
    #[error("hardlinks unavailable: {reason}. Use copied mode to build a full copy ({copied_bytes} bytes)")]
    LinkUnavailable { reason: String, copied_bytes: u64 },
    #[error("base not found: {0}")]
    NotFound(String),
    #[error("framework '{0}' is not installed in this base")]
    FrameworkNotInstalled(String),
    #[error("base is in use by instance(s): {}", instances.join(", "))]
    InUse { instances: Vec<String> },
    #[error(
        "the base is {0}. To forget only its record, run games base remove with --forget-offline"
    )]
    Offline(OfflineBaseRoot),
    #[error("declared write matches linked file: {path}")]
    DeclaredWriteLinked { path: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

// ---------------------------------------------------------------------------
// Base ID calculation
// ---------------------------------------------------------------------------

pub fn sanitize_base_id_part(original: &str) -> String {
    let mut kept = String::new();
    for c in original.chars() {
        let lc = c.to_ascii_lowercase();
        if lc.is_ascii_lowercase() || lc.is_ascii_digit() || lc == '.' || lc == '-' {
            kept.push(lc);
        }
    }
    let changed = kept != original;
    let is_empty = kept.is_empty();
    // Windows strips a trailing dot from a folder name, and a leading one hides
    // it on Unix; either would make the recorded location wrong.
    let edge_dot = kept.starts_with('.') || kept.ends_with('.');

    if changed || is_empty || edge_dot {
        let hash = format!("{:08x}", crate::game_registry::fnv1a_32(original));
        let kept = kept.trim_matches('.');
        if kept.is_empty() {
            format!("h{hash}")
        } else {
            format!("{kept}-{hash}")
        }
    } else {
        kept
    }
}

pub fn make_base_id(runtime: &RuntimeIdentity) -> String {
    let game = sanitize_base_id_part(runtime.game.as_str());
    let store = sanitize_base_id_part(runtime.store.as_str());
    let version = sanitize_base_id_part(&runtime.version);
    let build = match runtime.build.as_deref() {
        Some(b) if !b.is_empty() => sanitize_base_id_part(b),
        _ => "nobuild".to_string(),
    };
    format!("{game}_{store}_{version}_{build}")
}

// ---------------------------------------------------------------------------
// Volume and file identity helpers
// ---------------------------------------------------------------------------

pub fn get_file_identity(path: &Path) -> Option<FileIdentity> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let file = std::fs::File::open(path).ok()?;
        let handle = file.as_raw_handle();
        let mut info: windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION =
            unsafe { std::mem::zeroed() };
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle(
                handle as _,
                &mut info,
            )
        };
        if ok != 0 {
            let volume = info.dwVolumeSerialNumber as u64;
            let index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
            Some(FileIdentity { volume, index })
        } else {
            None
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some(FileIdentity {
            volume: meta.dev(),
            index: meta.ino(),
        })
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        None
    }
}

pub fn get_file_identity_from_file(file: &std::fs::File) -> Option<FileIdentity> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let handle = file.as_raw_handle();
        let mut info: windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION =
            unsafe { std::mem::zeroed() };
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle(
                handle as _,
                &mut info,
            )
        };
        if ok != 0 {
            let volume = info.dwVolumeSerialNumber as u64;
            let index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
            Some(FileIdentity { volume, index })
        } else {
            None
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata().ok()?;
        Some(FileIdentity {
            volume: meta.dev(),
            index: meta.ino(),
        })
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = file;
        None
    }
}

pub fn get_modified_unix_ms(metadata: &std::fs::Metadata) -> i64 {
    match metadata.modified() {
        Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_millis() as i64,
            Err(e) => -(e.duration().as_millis() as i64),
        },
        Err(_) => 0,
    }
}

fn is_reparse_point_or_symlink(path: &Path) -> bool {
    agora_game_api::redirects_a_name(path)
}

/// Pure volume decision function for checking whether hardlinking is supported.
pub fn evaluate_link_support(
    base_volume: Option<&VolumeInfo>,
    install_volume: Option<&VolumeInfo>,
) -> Result<(), String> {
    let (Some(bv), Some(iv)) = (base_volume, install_volume) else {
        return Err("volume information unavailable".to_string());
    };
    if let Some(volume) = [iv, bv].into_iter().find(|v| !v.supports_hardlinks) {
        return Err(format!(
            "volume filesystem '{}' does not support hard links",
            volume.filesystem
        ));
    }
    if !bv.id.eq_ignore_ascii_case(&iv.id) {
        return Err(format!(
            "base location is on volume {}, but game install is on volume {}",
            bv.id, iv.id
        ));
    }
    Ok(())
}

pub fn bases_root_for(
    paths: &AppPaths,
    install_location: &Path,
    install_volume_id: Option<&str>,
) -> PathBuf {
    let data_root = paths.bases_dir();
    #[cfg(windows)]
    {
        let detector = VolumeDetector::new();
        let data_vol = detector.get_volume_info(&data_root);
        let install_vol_id = install_volume_id
            .map(|s| s.to_string())
            .or_else(|| detector.get_volume_info(install_location).map(|v| v.id));

        if let (Some(d), Some(i)) = (data_vol.map(|v| v.id), install_vol_id) {
            if d.eq_ignore_ascii_case(&i) {
                return data_root;
            }
        }

        if let Some(mount_root) =
            crate::game_discovery::volume::get_volume_mount_root(install_location)
        {
            return mount_root.join("AgoraBases");
        }
    }
    #[cfg(unix)]
    if let Some(install) = crate::game_discovery::volume::resolved(install_location) {
        return unix_bases_root(
            data_root,
            &install,
            crate::game_discovery::volume::unix_device_id,
            writable_unix_bases_root,
        );
    }
    let _ = install_location;
    let _ = install_volume_id;
    data_root
}

#[cfg(any(unix, test))]
fn unix_bases_root(
    data_root: PathBuf,
    install: &Path,
    device_id: impl Fn(&Path) -> Option<u64>,
    writable: impl Fn(&Path) -> bool,
) -> PathBuf {
    let (Some(data_device), Some(install_device)) = (device_id(&data_root), device_id(install))
    else {
        return data_root;
    };
    if data_device == install_device {
        return data_root;
    }
    let Some(mount_root) =
        crate::game_discovery::volume::unix_mount_root(install, install_device, &device_id)
    else {
        return data_root;
    };
    let external = mount_root.join("AgoraBases");
    // A game installed at the mount root must never include its own base.
    if external.starts_with(install)
        || install.starts_with(&external)
        || device_id(&external) != Some(install_device)
        || !writable(&external)
    {
        return data_root;
    }
    external
}

#[cfg(unix)]
fn writable_unix_bases_root(root: &Path) -> bool {
    use nix::unistd::{access, AccessFlags};
    use std::io::ErrorKind::NotFound;

    let folder = match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => root,
        Err(error) if error.kind() == NotFound => {
            let Some(parent) = root.parent() else {
                return false;
            };
            parent
        }
        _ => return false,
    };
    access(folder, AccessFlags::W_OK | AccessFlags::X_OK).is_ok()
}

#[cfg(test)]
mod unix_base_root_tests {
    use super::*;

    #[test]
    fn unix_base_root_uses_the_game_mount_only_when_needed_and_writable() {
        let data_root = PathBuf::from("root/live/data/bases");
        let mount = Path::new("root/run/media/portable drive");
        let install = mount.join("ngvo/Stock Game");
        let external = mount.join("AgoraBases");
        let device_id = |path: &Path| Some(if path.starts_with(mount) { 2 } else { 1 });

        assert_eq!(
            unix_bases_root(data_root.clone(), &install, device_id, |path| path
                == external),
            external,
        );
        assert_eq!(
            unix_bases_root(data_root.clone(), &install, device_id, |_| false),
            data_root,
        );
        assert_eq!(
            unix_bases_root(data_root.clone(), &install, |_| Some(1), |_| true),
            data_root,
        );
        assert_eq!(
            unix_bases_root(data_root.clone(), &install, |_| None, |_| true),
            data_root,
        );
        assert_eq!(
            unix_bases_root(data_root.clone(), mount, device_id, |_| true),
            data_root,
        );
        let external_mount = |path: &Path| {
            if path.starts_with(&external) {
                Some(3)
            } else {
                device_id(path)
            }
        };
        assert_eq!(
            unix_bases_root(data_root.clone(), &install, external_mount, |_| true),
            data_root,
        );
    }
}

// ---------------------------------------------------------------------------
// Source walking and staging
// ---------------------------------------------------------------------------

struct SourceEntry {
    rel_path: String,
    abs_src_path: PathBuf,
    size: u64,
    is_archive: bool,
}

fn walk_source_dir(
    source_root: &Path,
    rel_dir: &Path,
    definition: &GameDefinition,
    options: BuildOptions,
    entries: &mut Vec<SourceEntry>,
    skipped: &mut Vec<String>,
) -> Result<(), std::io::Error> {
    let cur_dir = if rel_dir.as_os_str().is_empty() {
        source_root.to_path_buf()
    } else {
        source_root.join(rel_dir)
    };

    let read_dir = std::fs::read_dir(&cur_dir)?;
    for entry in read_dir {
        let entry = entry?;
        let file_name = entry.file_name();
        let rel_path = rel_dir.join(&file_name);
        let abs_path = entry.path();
        let rel_str = rel_path.to_string_lossy().replace('\\', "/");

        let meta = match std::fs::symlink_metadata(&abs_path) {
            Ok(m) => m,
            Err(e) => {
                skipped.push(format!("{rel_str}: failed to read metadata ({e})"));
                continue;
            }
        };

        if is_reparse_point_or_symlink(&abs_path) {
            skipped.push(format!("{rel_str}: a link that points elsewhere"));
            continue;
        }

        if meta.is_dir() {
            walk_source_dir(
                source_root,
                &rel_path,
                definition,
                options,
                entries,
                skipped,
            )?;
        } else if meta.is_file() {
            if !options.include_excluded && definition.is_excluded(&rel_str) {
                skipped.push(format!("{rel_str}: excluded by the game definition"));
                continue;
            }
            let is_archive = definition.is_linked_archive(&rel_str);
            entries.push(SourceEntry {
                rel_path: rel_str,
                abs_src_path: abs_path,
                size: meta.len(),
                is_archive,
            });
        } else {
            skipped.push(format!("{rel_str}: non-regular file skipped"));
        }
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<String, std::io::Error> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

struct StagingGuard<'a> {
    path: &'a Path,
    active: bool,
}

impl<'a> Drop for StagingGuard<'a> {
    fn drop(&mut self) {
        if self.active && self.path.exists() {
            let _ = std::fs::remove_dir_all(self.path);
        }
    }
}

// ---------------------------------------------------------------------------
// Build base
// ---------------------------------------------------------------------------

/// How many bytes a base built from the install at `location` would hold: the sizes of the files
/// a build copies or links, left out the game's excluded paths unless `options` say otherwise.
/// This is the cost of a Copied base, which the user is told before building. Metadata only; no
/// file is read. `Err` when the folder cannot be walked, so a caller never shows 0 for "unknown".
pub fn install_size(
    location: &Path,
    definition: &GameDefinition,
    options: BuildOptions,
) -> Result<u64, BaseError> {
    let mut entries = Vec::new();
    let mut skipped = Vec::new();
    walk_source_dir(
        location,
        Path::new(""),
        definition,
        options,
        &mut entries,
        &mut skipped,
    )
    .map_err(|e| BaseError::Other(format!("cannot read '{}': {e}", location.display())))?;
    Ok(entries.iter().map(|e| e.size).sum())
}

/// The marker Agora writes into a base folder it built, so a rebuild only removes a folder it can
/// prove is its own.
const BASE_MARKER_FILE: &str = ".agora-base.json";

fn base_marker_path(dir: &Path) -> PathBuf {
    dir.join(BASE_MARKER_FILE)
}

fn write_base_marker(dir: &Path, base_id: &str) -> Result<(), std::io::Error> {
    let marker = serde_json::json!({ "base_id": base_id });
    std::fs::write(base_marker_path(dir), serde_json::to_vec(&marker)?)
}

fn base_marker_matches(dir: &Path, base_id: &str) -> bool {
    std::fs::read_to_string(base_marker_path(dir))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| {
            value
                .get("base_id")
                .and_then(|id| id.as_str())
                .map(|id| id == base_id)
        })
        .unwrap_or(false)
}

/// What the record for a base says, decided by attempting the real read. `Path::exists` is never
/// the judge here: on Linux it answers "there" for a record nobody may read, and "gone" for a
/// broken symlink, and either answer invites replacing or rewriting a base this build could not
/// understand. Only a clean `NotFound` on the read is absence.
#[derive(Debug)]
enum BaseRecord {
    /// Nothing is at the record's path.
    Missing,
    /// A record is there but is not a readable base record.
    Damaged,
    /// A healthy manifest.
    Healthy(Box<BaseManifest>),
}

fn read_base_record(
    paths: &AppPaths,
    base_id: &str,
    manifest_path: &Path,
) -> Result<BaseRecord, BaseError> {
    let text = match std::fs::read_to_string(manifest_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BaseRecord::Missing)
        }
        Err(error) => {
            return Err(BaseError::Other(format!(
                "the record of base {base_id} ({}) cannot be read: {error}",
                manifest_path.display()
            )))
        }
    };
    match serde_json::from_str::<BaseManifest>(&text) {
        Ok(manifest) => {
            require_online_base(paths, &manifest)?;
            Ok(BaseRecord::Healthy(Box::new(manifest)))
        }
        Err(_) => Ok(BaseRecord::Damaged),
    }
}

/// Whether something occupies the base folder's name. Only a clean `NotFound` means the folder is
/// gone; a stat that fails any other way is "could not tell", which must not invite the staging
/// rename over it — the rename then fails and reports instead.
fn base_folder_present(dir: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(dir),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// Whether a readable record's base folder is really there, and is the one this build made.
///
/// A removal deletes the folder and then the record; if the record cannot be deleted, what is
/// left is a healthy record pointing at nothing. Adopting it would publish a pin to a base whose
/// files are gone, so the build only reuses a record whose marker-carrying folder is present.
fn base_folder_is_intact(manifest: &BaseManifest) -> bool {
    let folder = &manifest.location;
    base_folder_present(folder) && base_marker_matches(folder, &manifest.base_id)
}

/// Whether `folder` is a plain directory: something is there, the stat did not fail, it is not a
/// link, and it is a folder. A pin names a folder an instance runs from, so a plain file at the
/// recorded path — or a stat that could not tell — is not that folder.
fn folder_is_plain_directory(folder: &Path) -> bool {
    !is_reparse_point_or_symlink(folder)
        && matches!(std::fs::symlink_metadata(folder), Ok(metadata) if metadata.is_dir())
}

/// What the record of a base says about whether a pin may name it, read under the base's own lock
/// (MASTER_SPEC §32.8).
#[derive(Debug)]
pub(crate) enum PinnableBase {
    /// A healthy record whose folder is really there: a pin may name it.
    Ready(Box<BaseManifest>),
    /// Nothing is at the record's own path, so this machine has never had that base.
    Absent,
    /// A record is there and is not one a pin may name: it is damaged, it names another base, the
    /// folder it names is gone, or that folder is a link somewhere else.
    Unusable,
}

/// The record of `base_id` as a pin publisher may use it, read under the base's own lock.
///
/// A removal deletes a base's folder and then its record, so a record left behind is the remains
/// of a removal that could not finish, and a record whose folder is gone names no files. A pin to
/// either would leave a live instance pointing at a base that is not there. The folder is judged
/// without the build marker: a pin is only about whether the files are there, and whether a build
/// may *replace* a folder is the marker's own question.
///
/// A record that cannot be read at all is an error rather than `Absent` or `Unusable`: "could not
/// tell" is not "gone", and a caller about to pin must not be told the base is absent when the
/// disk refused to answer.
pub(crate) fn pinnable_base(paths: &AppPaths, base_id: &str) -> Result<PinnableBase, BaseError> {
    let manifest_path = paths.base_manifest_path(base_id);
    match read_base_record(paths, base_id, &manifest_path)? {
        BaseRecord::Missing => Ok(PinnableBase::Absent),
        BaseRecord::Damaged => Ok(PinnableBase::Unusable),
        BaseRecord::Healthy(manifest) => {
            let folder = &manifest.location;
            if manifest.base_id == base_id && folder_is_plain_directory(folder) {
                Ok(PinnableBase::Ready(manifest))
            } else {
                Ok(PinnableBase::Unusable)
            }
        }
    }
}

/// Build a base for `install`: the folder every instance of it shares.
#[allow(clippy::too_many_arguments)]
pub fn build_base(
    paths: &AppPaths,
    install: &IdentifiedInstall,
    definition: &GameDefinition,
    mode: BaseMode,
    root_override: Option<&Path>,
    options: BuildOptions,
    seams: &crate::test_seams::TestSeams,
    progress: &(dyn Fn(BuildProgress) + Send + Sync),
) -> Result<BuildOutcome, BaseError> {
    build_base_with_frameworks(
        paths,
        install,
        definition,
        &[],
        mode,
        root_override,
        options,
        seams,
        progress,
    )
}

/// Build a base, also applying the game's framework declarations.
///
/// A framework whose marker is in the source install has its declared required files copied even
/// when the game's excluded paths would leave them out. Files it declares but the install does not
/// have are recorded in the manifest as an incomplete framework.
#[allow(clippy::too_many_arguments)]
pub fn build_base_with_frameworks(
    paths: &AppPaths,
    install: &IdentifiedInstall,
    definition: &GameDefinition,
    frameworks: &[&FrameworkDefinition],
    mode: BaseMode,
    root_override: Option<&Path>,
    options: BuildOptions,
    seams: &crate::test_seams::TestSeams,
    progress: &(dyn Fn(BuildProgress) + Send + Sync),
) -> Result<BuildOutcome, BaseError> {
    // The pauses are debug-only test seams.
    #[cfg(not(debug_assertions))]
    let _ = seams;
    // 1. Runtime must be Identified
    let (runtime, source) = match &install.runtime {
        RuntimeResolution::Identified { runtime, source } => (runtime, source),
        RuntimeResolution::Unidentified { .. } => {
            return Err(BaseError::RuntimeUnknown);
        }
    };

    // A Copied base stores the same files differently from a Linked one (no
    // hardlinks into the store install), and an unfiltered base holds different
    // files from the default one, so each gets its own id rather than being
    // answered by whichever was built first.
    let mut base_id = make_base_id(runtime);
    let runtime_source = if source == PLAYER_VERSION_SOURCE {
        // A player assertion applies to this install. It must never supply the base for a
        // detected runtime or for another install that happens to claim the same version.
        let install_hash = Sha256::digest(install.install_id.as_str().as_bytes());
        base_id.push_str("_player_");
        base_id.push_str(&hex::encode(&install_hash[..8]));
        Some(source.clone())
    } else {
        None
    };
    if mode == BaseMode::Copied {
        base_id.push_str("_copied");
    }
    if options.include_excluded {
        base_id.push_str("_unfiltered");
    }
    let manifest_path = paths.base_manifest_path(&base_id);

    // 2. Existing record -> return without touching anything. A record that is there but is not
    // a base record is damaged: the build replaces it (and the folder it left) once it is known
    // that no instance is pinned to it. A record that exists but cannot be read is an error,
    // because a failed read of a healthy record must not be taken as permission to replace its
    // base. Whether the record is damaged is judged again under the base lock below; the state
    // here only decides whether hashing is worth it. Nothing here asks `exists()`, which on Linux
    // says "there" for a file nobody may read: only a `NotFound` on the real read is absence.
    match read_base_record(paths, &base_id, &manifest_path)? {
        BaseRecord::Healthy(manifest) if base_folder_is_intact(&manifest) => {
            return Ok(BuildOutcome::Existing(*manifest));
        }
        // A record whose folder is gone is a removal that could not delete the record. It is
        // not a base anything may be pinned to, so the build treats it like a damaged record:
        // usable only once nothing is pinned to it — when there is a folder to replace. With no
        // folder there, the pin is waiting for this base and the build fulfils it.
        BaseRecord::Healthy(manifest) => {
            if base_folder_present(&manifest.location) {
                let pinning = instances_pinning_base(paths, &base_id)?;
                if !pinning.is_empty() {
                    return Err(BaseError::Other(format!(
                        "a damaged base with this id exists ({base_id}) and instance(s) {} are pinned to it, so it was not replaced. Remove those instances first.",
                        pinning.join(", ")
                    )));
                }
            }
        }
        BaseRecord::Damaged => {
            let pinning = instances_pinning_base(paths, &base_id)?;
            if !pinning.is_empty() {
                return Err(BaseError::Other(format!(
                    "a damaged base with this id exists ({base_id}) and instance(s) {} are pinned to it, so it was not replaced. Remove those instances first.",
                    pinning.join(", ")
                )));
            }
        }
        BaseRecord::Missing => {}
    }

    let source_dir = &install.discovered.location;
    if !source_dir.exists() {
        return Err(BaseError::Other(format!(
            "source install location does not exist: {}",
            source_dir.display()
        )));
    }

    // Walk source without following symlinks/junctions
    let mut entries = Vec::new();
    let mut skipped = Vec::new();
    walk_source_dir(
        source_dir,
        Path::new(""),
        definition,
        options,
        &mut entries,
        &mut skipped,
    )?;

    // A framework the install has is part of the base even when its files sit on an excluded
    // path. A declared file the install does not have is recorded so the pin is not a silent
    // half-install.
    let mut incomplete_frameworks = Vec::new();
    let mut present: HashSet<String> = entries
        .iter()
        .map(|entry| fold_path_case(&entry.rel_path))
        .collect();
    for framework in frameworks {
        let Some(detection) = &framework.detection else {
            continue;
        };
        if detection.required.is_empty() {
            continue;
        }
        let marker = fold_path_case(detection.marker.as_str());
        let marker_present = entries.iter().any(|entry| {
            let path = fold_path_case(&entry.rel_path);
            if marker.contains('*') {
                agora_game_api::glob_match(&marker, &path)
            } else {
                path == marker
            }
        });
        if !marker_present {
            continue;
        }
        let mut missing = Vec::new();
        for required in &detection.required {
            let required = required.as_str();
            if present.contains(&fold_path_case(required)) {
                continue;
            }
            let candidate = source_dir.join(required);
            match candidate.metadata() {
                Ok(metadata) if metadata.is_file() => {
                    present.insert(fold_path_case(required));
                    entries.push(SourceEntry {
                        rel_path: required.to_string(),
                        abs_src_path: candidate,
                        size: metadata.len(),
                        is_archive: definition.is_linked_archive(required),
                    });
                }
                _ => missing.push(required.to_string()),
            }
        }
        if !missing.is_empty() {
            incomplete_frameworks.push(IncompleteFramework {
                framework: framework.id.as_str().to_string(),
                name: framework.name.clone(),
                missing,
            });
        }
    }

    let total_source_bytes: u64 = entries.iter().map(|e| e.size).sum();

    // Determine root
    let base_root = root_override.map(|p| p.to_path_buf()).unwrap_or_else(|| {
        bases_root_for(
            paths,
            source_dir,
            install.discovered.volume.as_ref().map(|v| v.id.as_str()),
        )
    });

    #[cfg(debug_assertions)]
    seams.base_build_pause_point(
        crate::test_seams::BaseBuildPauseKind::BeforePinRecheck,
        &base_root,
    );

    // 3. Linked mode checks
    if mode == BaseMode::Linked {
        let detector = VolumeDetector::new();
        let base_volume = detector.get_volume_info(&base_root);
        #[cfg(unix)]
        let current_install_volume = detector.get_volume_info(source_dir);
        #[cfg(unix)]
        let install_volume = current_install_volume.as_ref();
        #[cfg(not(unix))]
        let install_volume = install.discovered.volume.as_ref();
        if let Err(reason) = evaluate_link_support(base_volume.as_ref(), install_volume) {
            return Err(BaseError::LinkUnavailable {
                reason,
                copied_bytes: total_source_bytes,
            });
        }
    }

    // Refuse definition where any file it would link also matches declared_writes
    if mode == BaseMode::Linked {
        for entry in &entries {
            if entry.is_archive && definition.is_declared_write(&entry.rel_path) {
                return Err(BaseError::DeclaredWriteLinked {
                    path: entry.rel_path.clone(),
                });
            }
        }
    }

    register_base_root(paths, &base_root)?;

    // 4. Staging folder <root>/<base_id>.partial-<unique>
    let unique = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
    let staging_dir = base_root.join(format!("{base_id}.partial-{unique}"));
    std::fs::create_dir_all(&staging_dir)?;

    let mut guard = StagingGuard {
        path: &staging_dir,
        active: true,
    };

    let mut linked_bytes = 0u64;
    let mut copied_bytes = 0u64;
    let mut staged_entries = Vec::with_capacity(entries.len());

    for entry in entries {
        let dest = staging_dir.join(&entry.rel_path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let link_it = mode == BaseMode::Linked && entry.is_archive;
        if link_it {
            std::fs::hard_link(&entry.abs_src_path, &dest).map_err(|error| {
                BaseError::LinkUnavailable {
                    reason: format!("could not link {}: {error}", entry.abs_src_path.display()),
                    copied_bytes: total_source_bytes,
                }
            })?;
            linked_bytes += entry.size;
        } else {
            std::fs::copy(&entry.abs_src_path, &dest)?;
            copied_bytes += entry.size;
        }
        staged_entries.push((entry, link_it));
    }

    // 5. Hash every base file with scoped threads
    let pool_size = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);

    let total_files = staged_entries.len() as u64;
    let current_idx = AtomicUsize::new(0);
    let files_done_counter = AtomicU64::new(0);
    let bytes_hashed_counter = AtomicU64::new(0);
    let hashed_files = Mutex::new(Vec::with_capacity(staged_entries.len()));

    let hash_ctx = HashProgressContext {
        bytes_hashed_counter: &bytes_hashed_counter,
        files_done_counter: &files_done_counter,
        total_files,
        total_bytes: total_source_bytes,
        progress,
    };

    std::thread::scope(|s| {
        for _ in 0..pool_size {
            s.spawn(|| loop {
                let idx = current_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= staged_entries.len() {
                    break;
                }
                let (entry, linked) = &staged_entries[idx];
                let dest = staging_dir.join(&entry.rel_path);
                let res = hash_and_record(&dest, &entry.rel_path, *linked, &hash_ctx);
                hashed_files.lock().unwrap().push(res);
            });
        }
    });

    let results = hashed_files.into_inner().unwrap();
    let mut base_files = Vec::with_capacity(results.len());
    for r in results {
        base_files.push(r?);
    }
    base_files.sort_by(|a, b| a.path.cmp(&b.path));
    skipped.sort();

    // From here the base folder is put in place and its record written. Another build of the same
    // id must not see the folder without its record and take it for an interrupted build: that
    // would delete the base this one is finishing. The lock covers the rename and the record, and
    // the re-check under it answers a build that finished while this one was hashing.
    let locks_root = paths.locks_root();
    std::fs::create_dir_all(&locks_root)?;
    let locks = crate::lock_manager::LockManager::new(locks_root);
    let _base_lock = locks
        .acquire(
            crate::lock_manager::LockResource::Base(base_id.clone()),
            "build-base",
        )
        .map_err(|e| BaseError::Other(e.to_string()))?;
    // Re-check the record under the lock, by reading it: a record that exists but cannot be
    // read (permissions, a foreign object on the name) is an error that keeps the folder —
    // `exists()` would call it present but the old suppressed read treated it as damaged, a
    // flag computed before the lock. Healthy returns Existing; still-damaged is judged from
    // the record as it is right now.
    let mut damaged_record = false;
    let mut record_missing = false;
    match read_base_record(paths, &base_id, &manifest_path)? {
        BaseRecord::Healthy(manifest) if base_folder_is_intact(&manifest) => {
            // The staging folder goes with the guards when this returns.
            return Ok(BuildOutcome::Existing(*manifest));
        }
        // A record left behind by a removal that could not delete it: the build replaces the
        // record and the folder, which is what the stale-folder branch below is for.
        BaseRecord::Healthy(_) | BaseRecord::Damaged => damaged_record = true,
        BaseRecord::Missing => record_missing = true,
    }

    // Only the path that replaces a base folder needs the locations lock: take it after Base, and
    // acquire nothing while holding it. The early check above can be stale by now — an instance
    // may have moved into Recently deleted while the source was hashed. Under both locks the
    // answer cannot change, so a base that is still pinned is kept.
    //
    // With no folder of this base here, nothing is being replaced: a pin that names it is an
    // instance *waiting* for the base (an imported backup's pin, or one recorded for a base
    // somebody deleted), and the build fulfils that pin instead of refusing it. The check exists
    // to stop a build taking a folder an instance is using, not to stop it making one.
    let final_base_dir = base_root.join(&base_id);
    let replacing = base_folder_present(&final_base_dir);
    // A folder whose own marker says this build made it, with no record beside it, is a build cut
    // short between placing the folder and publishing the record (MASTER_SPEC §32.8). Its pin is
    // waiting for it, so the pinning check below would leave the base unbuildable and unremovable
    // at once. The folder is this build's own output for this source, so the retry finishes the
    // build: it verifies the folder the way a launch verifies a base, and publishes the record for
    // it. A folder without the marker, or one holding files this source did not give, is somebody
    // else's and is refused rather than adopted; a record that is there and damaged is its own
    // case, and is still judged by the pinning check below.
    let interrupted =
        if replacing && record_missing && base_marker_matches(&final_base_dir, &base_id) {
            let candidate = BaseManifest {
                manifest_version: 1,
                base_id: base_id.clone(),
                runtime: runtime.clone(),
                runtime_source: runtime_source.clone(),
                mode,
                source_install: install.install_id.clone(),
                source_product: Some(install.discovered.product.clone()),
                source_location: source_dir.clone(),
                location: final_base_dir.clone(),
                created_unix_ms: now_unix_ms(),
                files: base_files.clone(),
                skipped: skipped.clone(),
                incomplete_frameworks: incomplete_frameworks.clone(),
            };
            let verification = verify_base(
                &candidate,
                VerifyDepth::Full,
                &|path| definition.is_declared_write(path),
                &|path| definition.is_excluded(path),
            );
            verification.problems.is_empty().then_some(candidate)
        } else {
            None
        };
    let _locations = if replacing {
        Some(locks.try_instance_locations("build-base").map_err(|error| {
            BaseError::Other(format!(
                "base {base_id} was kept because instance locations are busy: {error}. Retry once the instance move or scan finishes."
            ))
        })?)
    } else {
        None
    };
    if replacing && interrupted.is_none() {
        let pinning = instances_pinning_base(paths, &base_id)?;
        if !pinning.is_empty() {
            return Err(BaseError::Other(format!(
                "instance(s) {} still use base {base_id} (including Recently deleted), so it was not replaced. Remove or purge those instances first.",
                pinning.join(", ")
            )));
        }
    }
    if let Some(manifest) = interrupted {
        // The folder is already what this build would have placed; the staging copy of the same
        // files goes with the guard. The record is what was missing.
        write_base_record(paths, &base_id, &unique, &manifest)?;
        return Ok(BuildOutcome::Built {
            linked_bytes: manifest
                .files
                .iter()
                .filter(|file| file.linked)
                .map(|file| file.size)
                .sum(),
            copied_bytes: manifest
                .files
                .iter()
                .filter(|file| !file.linked)
                .map(|file| file.size)
                .sum(),
            manifest,
        });
    }

    // The marker travels with the staging folder, so the folder this build puts in place can be
    // told apart from one Agora did not build.
    write_base_marker(&staging_dir, &base_id)?;

    // A folder under our own name with no readable manifest is what an
    // interrupted build leaves (renamed into place, manifest never written).
    // Move it aside, or this base id could never be built again. It is deleted
    // only when its own marker says this build made it; anything else survives
    // under the stale name for the person to inspect.
    // A damaged record is no readable manifest either (the new manifest replaces it below).
    // The folder is judged by `symlink_metadata`: only a clean `NotFound` says gone.
    if base_folder_present(&final_base_dir) && (damaged_record || record_missing) {
        let stale = base_root.join(format!("{base_id}.stale-{unique}"));
        std::fs::rename(&final_base_dir, &stale)?;
        if base_marker_matches(&stale, &base_id) {
            std::fs::remove_dir_all(&stale)?;
        }
    }

    // 6. Rename staging folder to <root>/<base_id>/
    if let Err(e) = std::fs::rename(&staging_dir, &final_base_dir) {
        // If rename failed because another build won the race, its record is readable under
        // the base lock this build holds: adopt it, drop the staging folder, return Existing.
        // A record that cannot be read, or reads damaged, is not adopted — that is not
        // proof the winner finished, and losing the race must not rebuild over anything.
        let adoption = if base_folder_present(&final_base_dir) {
            read_base_record(paths, &base_id, &manifest_path)
                .ok()
                .and_then(|record| match record {
                    BaseRecord::Healthy(manifest) => Some(*manifest),
                    BaseRecord::Damaged | BaseRecord::Missing => None,
                })
        } else {
            None
        };
        if let Some(manifest) = adoption {
            let _ = std::fs::remove_dir_all(&staging_dir);
            guard.active = false;
            return Ok(BuildOutcome::Existing(manifest));
        }
        return Err(BaseError::Io(e));
    }

    guard.active = false;
    #[cfg(debug_assertions)]
    seams.base_build_pause_point(
        crate::test_seams::BaseBuildPauseKind::AfterRename,
        &base_root,
    );

    let created_unix_ms = now_unix_ms();

    let manifest = BaseManifest {
        manifest_version: 1,
        base_id: base_id.clone(),
        runtime: runtime.clone(),
        runtime_source,
        mode,
        source_install: install.install_id.clone(),
        source_product: Some(install.discovered.product.clone()),
        source_location: source_dir.clone(),
        location: final_base_dir,
        created_unix_ms,
        files: base_files,
        skipped,
        incomplete_frameworks,
    };

    // Write manifest (temp file + rename)
    write_base_record(paths, &base_id, &unique, &manifest)?;

    Ok(BuildOutcome::Built {
        manifest,
        linked_bytes,
        copied_bytes,
    })
}

/// This moment, as the millisecond stamp a base record carries.
fn now_unix_ms() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

/// Publish a base's record: written beside it and renamed into place, so a reader sees either the
/// previous record or this one and never half of either.
fn write_base_record(
    paths: &AppPaths,
    base_id: &str,
    unique: &str,
    manifest: &BaseManifest,
) -> Result<(), BaseError> {
    let manifests_dir = paths.base_manifests_dir();
    std::fs::create_dir_all(&manifests_dir)?;
    let tmp_manifest = manifests_dir.join(format!("{base_id}.json.tmp-{unique}"));
    std::fs::write(&tmp_manifest, serde_json::to_string_pretty(manifest)?)?;
    std::fs::rename(&tmp_manifest, paths.base_manifest_path(base_id))?;
    Ok(())
}

struct HashProgressContext<'a> {
    bytes_hashed_counter: &'a AtomicU64,
    files_done_counter: &'a AtomicU64,
    total_files: u64,
    total_bytes: u64,
    progress: &'a (dyn Fn(BuildProgress) + Send + Sync),
}

fn hash_and_record(
    dest_path: &Path,
    rel_path: &str,
    linked: bool,
    ctx: &HashProgressContext<'_>,
) -> Result<BaseFile, std::io::Error> {
    use std::io::Read;

    let mut file = std::fs::File::open(dest_path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    let mut file_size: u64 = 0;

    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        file_size += n as u64;
        let hashed = ctx
            .bytes_hashed_counter
            .fetch_add(n as u64, Ordering::Relaxed)
            + (n as u64);
        let done = ctx.files_done_counter.load(Ordering::Relaxed);
        (ctx.progress)(BuildProgress {
            files_done: done,
            files_total: ctx.total_files,
            bytes_hashed: hashed,
            bytes_total: ctx.total_bytes,
        });
    }

    let sha256 = format!("{:x}", hasher.finalize());
    let metadata = file.metadata()?;
    let identity = get_file_identity_from_file(&file);
    let modified_unix_ms = get_modified_unix_ms(&metadata);

    let done = ctx.files_done_counter.fetch_add(1, Ordering::Relaxed) + 1;
    let hashed = ctx.bytes_hashed_counter.load(Ordering::Relaxed);
    (ctx.progress)(BuildProgress {
        files_done: done,
        files_total: ctx.total_files,
        bytes_hashed: hashed,
        bytes_total: ctx.total_bytes,
    });

    Ok(BaseFile {
        path: rel_path.to_string(),
        size: file_size,
        sha256,
        linked,
        identity,
        modified_unix_ms,
    })
}

// ---------------------------------------------------------------------------
// Verify base
// ---------------------------------------------------------------------------

fn walk_base_dir(base_root: &Path, rel_dir: &Path, out: &mut Vec<String>) {
    let cur_dir = if rel_dir.as_os_str().is_empty() {
        base_root.to_path_buf()
    } else {
        base_root.join(rel_dir)
    };
    let Ok(read_dir) = std::fs::read_dir(&cur_dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let file_name = entry.file_name();
        let rel_path = rel_dir.join(&file_name);
        let abs_path = entry.path();
        let rel_str = rel_path.to_string_lossy().replace('\\', "/");

        let Ok(meta) = std::fs::symlink_metadata(&abs_path) else {
            continue;
        };

        if is_reparse_point_or_symlink(&abs_path) {
            out.push(rel_str);
            continue;
        }

        if meta.is_dir() {
            walk_base_dir(base_root, &rel_path, out);
        } else if meta.is_file() {
            out.push(rel_str);
        }
    }
}

pub fn verify_base(
    manifest: &BaseManifest,
    depth: VerifyDepth,
    is_declared_write: &dyn Fn(&str) -> bool,
    is_excluded: &dyn Fn(&str) -> bool,
) -> BaseVerification {
    let mut problems = Vec::new();
    let mut game_writes = Vec::new();
    let mut checked = 0;
    let mut hashed = 0;

    if !manifest.location.exists() || !manifest.location.is_dir() {
        for file in &manifest.files {
            if is_declared_write(&file.path) && !file.linked {
                game_writes.push(file.path.clone());
            } else {
                problems.push(BaseProblem {
                    path: file.path.clone(),
                    linked_to_store: file.linked,
                    kind: ProblemKind::Missing,
                });
            }
        }
        game_writes.sort();
        game_writes.dedup();
        problems.sort_by(|a, b| a.path.cmp(&b.path));
        return BaseVerification {
            checked: manifest.files.len(),
            hashed: 0,
            game_writes,
            problems,
        };
    }

    for file in &manifest.files {
        checked += 1;
        let file_path = manifest.location.join(&file.path);
        let meta = match std::fs::symlink_metadata(&file_path) {
            Ok(m) => m,
            Err(_) => {
                if is_declared_write(&file.path) && !file.linked {
                    game_writes.push(file.path.clone());
                } else {
                    problems.push(BaseProblem {
                        path: file.path.clone(),
                        linked_to_store: file.linked,
                        kind: ProblemKind::Missing,
                    });
                }
                continue;
            }
        };

        if !meta.is_file() {
            if is_declared_write(&file.path) && !file.linked {
                game_writes.push(file.path.clone());
            } else {
                problems.push(BaseProblem {
                    path: file.path.clone(),
                    linked_to_store: file.linked,
                    kind: ProblemKind::Missing,
                });
            }
            continue;
        }

        let actual_size = meta.len();
        if actual_size != file.size {
            if is_declared_write(&file.path) && !file.linked {
                game_writes.push(file.path.clone());
            } else {
                problems.push(BaseProblem {
                    path: file.path.clone(),
                    linked_to_store: file.linked,
                    kind: ProblemKind::SizeChanged {
                        expected: file.size,
                        actual: actual_size,
                    },
                });
            }
            continue;
        }

        match depth {
            VerifyDepth::Quick => {
                let cur_identity = get_file_identity(&file_path);
                let cur_modified = get_modified_unix_ms(&meta);
                let identity_differs = file.identity.is_some() && cur_identity != file.identity;
                let modified_differs = cur_modified != file.modified_unix_ms;

                if identity_differs || modified_differs {
                    hashed += 1;
                    if let Ok(actual_hash) = hash_file(&file_path) {
                        if actual_hash != file.sha256 {
                            if is_declared_write(&file.path) && !file.linked {
                                game_writes.push(file.path.clone());
                            } else {
                                problems.push(BaseProblem {
                                    path: file.path.clone(),
                                    linked_to_store: file.linked,
                                    kind: ProblemKind::ContentChanged,
                                });
                            }
                        }
                    } else if is_declared_write(&file.path) && !file.linked {
                        game_writes.push(file.path.clone());
                    } else {
                        problems.push(BaseProblem {
                            path: file.path.clone(),
                            linked_to_store: file.linked,
                            kind: ProblemKind::ContentChanged,
                        });
                    }
                }
            }
            VerifyDepth::Full => {
                hashed += 1;
                if let Ok(actual_hash) = hash_file(&file_path) {
                    if actual_hash != file.sha256 {
                        if is_declared_write(&file.path) && !file.linked {
                            game_writes.push(file.path.clone());
                        } else {
                            problems.push(BaseProblem {
                                path: file.path.clone(),
                                linked_to_store: file.linked,
                                kind: ProblemKind::ContentChanged,
                            });
                        }
                    }
                } else if is_declared_write(&file.path) && !file.linked {
                    game_writes.push(file.path.clone());
                } else {
                    problems.push(BaseProblem {
                        path: file.path.clone(),
                        linked_to_store: file.linked,
                        kind: ProblemKind::ContentChanged,
                    });
                }
            }
        }
    }

    let manifest_file_set: HashSet<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();

    let mut actual_files = Vec::new();
    walk_base_dir(&manifest.location, Path::new(""), &mut actual_files);
    for actual_rel in actual_files {
        if !manifest_file_set.contains(actual_rel.as_str()) {
            if actual_rel == BASE_MARKER_FILE {
                // Agora's own "I built this folder" marker, not a game file.
            } else if is_declared_write(&actual_rel) {
                game_writes.push(actual_rel);
            } else if is_excluded(&actual_rel) {
                // Stray excluded files appearing in the base later are ignored, not Unexpected.
            } else {
                problems.push(BaseProblem {
                    path: actual_rel,
                    linked_to_store: false,
                    kind: ProblemKind::Unexpected,
                });
            }
        }
    }

    game_writes.sort();
    game_writes.dedup();
    problems.sort_by(|a, b| a.path.cmp(&b.path));

    BaseVerification {
        checked,
        hashed,
        game_writes,
        problems,
    }
}

// ---------------------------------------------------------------------------
// Listing and removing
// ---------------------------------------------------------------------------

/// Every base record in the bases folder. A record that cannot be read is returned as
/// `BaseEntry::Damaged` with its path and the reason, never dropped. A folder that does not exist
/// yet has no bases. Any other failure to read the folder is an error: a list that skipped
/// records silently would hide bases the user needs to repair or remove.
pub fn list_bases(paths: &AppPaths) -> Result<Vec<BaseEntry>, BaseError> {
    list_bases_with_device(paths, &base_root_device)
}

fn list_bases_with_device(
    paths: &AppPaths,
    device_id: &dyn Fn(&Path) -> Option<String>,
) -> Result<Vec<BaseEntry>, BaseError> {
    let manifests_dir = paths.base_manifests_dir();
    let entries = match std::fs::read_dir(&manifests_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(BaseError::Io(error)),
    };
    let roots = read_base_roots(paths)?;
    let mut found = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension() != Some(std::ffi::OsStr::new("json")) {
            continue;
        }
        let base_id = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        match read_manifest_file(&path) {
            Ok(manifest) => {
                found.push(
                    if let Some(root) = offline_base_root(&roots, &manifest.location, device_id) {
                        BaseEntry::Offline(Box::new(OfflineBase { manifest, root }))
                    } else {
                        let present = manifest.location.is_dir();
                        BaseEntry::Readable(Box::new(BaseListing { manifest, present }))
                    },
                );
            }
            Err(error) => found.push(BaseEntry::Damaged(DamagedBase {
                base_id,
                manifest_path: path,
                error,
            })),
        }
    }
    found.sort_by(|a, b| a.base_id().cmp(b.base_id()));
    Ok(found)
}

/// Read a manifest file. The error names the file and whether it could not be read or is not a
/// base record.
fn read_manifest_file(path: &Path) -> Result<BaseManifest, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("{} cannot be read: {error}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|error| format!("{} is not a valid base record: {error}", path.display()))
}

/// Whether `base_id` can name a manifest file and a folder directly inside a bases root. Core's
/// ids are lowercase letters, digits, `.`, `-` and `_`, and start with the game id. `.` and `..`
/// pass the character test, so the first and last characters are checked too: a leading dot is a
/// relative path, and Windows drops a trailing dot from a folder name. Windows device names
/// (`nul`, `con.txt`) are not folders at all: the rule for them is the game contract's
/// [`agora_game_api::is_windows_device_name`], so a base folder and an entry Agora writes are held
/// to one rule.
pub fn is_plain_base_id(base_id: &str) -> bool {
    let chars_ok = base_id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'));
    let starts_ok = base_id
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let ends_ok = base_id.chars().last().is_some_and(|c| c != '.');
    let stem = base_id.split('.').next().unwrap_or_default();
    base_id.len() <= 200
        && chars_ok
        && starts_ok
        && ends_ok
        && !agora_game_api::is_windows_device_name(stem)
}

/// The data folder's bases root and registered roots on their original devices.
pub fn known_base_roots(paths: &AppPaths) -> Result<Vec<PathBuf>, BaseError> {
    let mut roots = vec![paths.bases_dir()];
    roots.extend(
        read_base_roots(paths)?
            .into_iter()
            .filter(|root| root.offline(&base_root_device).is_none())
            .map(|root| root.path),
    );
    roots.sort();
    roots.dedup();
    Ok(roots)
}

#[derive(Deserialize, Serialize)]
struct RegisteredBaseRoot {
    path: PathBuf,
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    marker: Option<uuid::Uuid>,
}

impl RegisteredBaseRoot {
    fn offline(&self, device_id: &dyn Fn(&Path) -> Option<String>) -> Option<OfflineBaseRoot> {
        let unverified = self.device_id.is_none() || self.marker.is_none();
        (unverified
            || device_id(&self.path) != self.device_id
            || read_base_root_marker(&self.path.join(BASE_ROOT_MARKER)) != self.marker)
            .then(|| OfflineBaseRoot {
                path: self.path.clone(),
                unverified,
            })
    }
}

// Device numbers can be reused after a drive is unplugged. Require the marker
// written on the original root as well as the OS's identity for its device.
const BASE_ROOT_MARKER: &str = ".agora-root-id";

/// The marker on a bases root, or `None` when it cannot be confirmed: missing, unreadable, not a
/// plain file, or not a marker. A caller reads `None` as "this root is not the one registered"
/// (offline), never as "nothing is there", so nothing under it is removed.
fn read_base_root_marker(path: &Path) -> Option<uuid::Uuid> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return None,
    };
    if !metadata.is_file() || metadata.len() != 36 || is_reparse_point_or_symlink(path) {
        return None;
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return None,
    };
    let Ok(marker) = uuid::Uuid::parse_str(&text) else {
        return None;
    };
    Some(marker)
}

fn create_base_root_marker(root: &Path) -> Result<uuid::Uuid, BaseError> {
    use std::io::{ErrorKind, Write};

    let path = root.join(BASE_ROOT_MARKER);
    match std::fs::File::create_new(&path) {
        Ok(mut file) => {
            let marker = uuid::Uuid::new_v4();
            if let Err(error) = file.write_all(marker.to_string().as_bytes()) {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err(error.into());
            }
            Ok(marker)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => read_base_root_marker(&path)
            .ok_or_else(|| {
                BaseError::Other(format!(
                    "could not read the bases root marker {}",
                    path.display()
                ))
            }),
        Err(error) => Err(error.into()),
    }
}

fn base_root_device(path: &Path) -> Option<String> {
    if !path.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        crate::game_discovery::volume::unix_device_id(path).map(|id| format!("{id:x}"))
    }
    #[cfg(not(unix))]
    {
        let resolved = crate::game_discovery::volume::resolved(path)?;
        VolumeDetector::new()
            .get_volume_info(&resolved)
            .map(|volume| volume.id)
    }
}

fn registered_base_root<'a>(
    roots: &'a [RegisteredBaseRoot],
    path: &Path,
) -> Option<&'a RegisteredBaseRoot> {
    roots.iter().find(|root| root.path == path).or_else(|| {
        roots
            .iter()
            .find(|root| proven_one_folder(&root.path, path))
    })
}

fn offline_base_root(
    roots: &[RegisteredBaseRoot],
    location: &Path,
    device_id: &dyn Fn(&Path) -> Option<String>,
) -> Option<OfflineBaseRoot> {
    registered_base_root(roots, location.parent()?)?.offline(device_id)
}

/// Check recorded external roots before reading or modifying a base's files.
pub fn require_online_base(paths: &AppPaths, manifest: &BaseManifest) -> Result<(), BaseError> {
    if let Some(root) = offline_base_root(
        &read_base_roots(paths)?,
        &manifest.location,
        &base_root_device,
    ) {
        return Err(BaseError::Offline(root));
    }
    Ok(())
}

fn read_base_roots(paths: &AppPaths) -> Result<Vec<RegisteredBaseRoot>, BaseError> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RootRecord {
        Legacy(PathBuf),
        Registered(RegisteredBaseRoot),
    }

    let file = paths.base_roots_file();
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(BaseError::Other(format!(
                "{} cannot be read, so Agora cannot tell which folders its bases live in: {error}",
                file.display()
            )))
        }
    };
    let roots: Vec<RootRecord> = serde_json::from_str(&text).map_err(|error| {
        BaseError::Other(format!(
            "{} is not a list of folders, so Agora cannot tell which folders its bases live in: {error}",
            file.display()
        ))
    })?;
    Ok(roots
        .into_iter()
        .map(|record| match record {
            RootRecord::Legacy(path) => RegisteredBaseRoot {
                path,
                device_id: None,
                marker: None,
            },
            RootRecord::Registered(root) => root,
        })
        .collect())
}

/// Serialises the read-modify-write of `roots.json` between builds in this process.
static BASE_ROOTS_LOCK: Mutex<()> = Mutex::new(());

/// Remember a bases root a build is about to use, so removal can later tell a folder Agora made
/// from one a hand-edited record names. The data folder's own `bases` folder needs no entry.
fn register_base_root(paths: &AppPaths, root: &Path) -> Result<(), BaseError> {
    if proven_one_folder(root, &paths.bases_dir()) {
        std::fs::create_dir_all(root)?;
        return Ok(());
    }
    let _guard = BASE_ROOTS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut roots = read_base_roots(paths)?;
    if let Some(known) = registered_base_root(&roots, root) {
        if let Some(offline) = known.offline(&base_root_device) {
            return Err(BaseError::Offline(offline));
        }
        return Ok(());
    }
    std::fs::create_dir_all(root)?;
    let device_id = base_root_device(root).ok_or_else(|| {
        BaseError::Other(format!(
            "could not identify the device for bases root {}",
            root.display()
        ))
    })?;
    let marker = create_base_root_marker(root)?;
    roots.push(RegisteredBaseRoot {
        path: root.to_path_buf(),
        device_id: Some(device_id),
        marker: Some(marker),
    });
    let file = paths.base_roots_file();
    std::fs::create_dir_all(paths.bases_dir())?;
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&roots)?)?;
    std::fs::rename(&tmp, &file)?;
    Ok(())
}

/// Remove staging folders a build or deploy left behind, when the process that made them is no
/// longer running. A folder whose owner cannot be parsed, or whose process is alive, is left alone:
/// a live operation must never lose its staging. Called at startup.
pub fn sweep_stale_staging(paths: &AppPaths) -> Result<usize, BaseError> {
    let live = live_process_ids();
    sweep_stale_staging_with_device(paths, &base_root_device, &live)
}

fn sweep_stale_staging_with_device(
    paths: &AppPaths,
    device_id: &dyn Fn(&Path) -> Option<String>,
    live: &HashSet<u32>,
) -> Result<usize, BaseError> {
    let local = paths.bases_dir();
    let registered = read_base_roots(paths)?;
    let mut removed = 0usize;
    let roots = std::iter::once((local.as_path(), None)).chain(
        registered
            .iter()
            .map(|root| (root.path.as_path(), Some(root))),
    );
    for (root, registered) in roots {
        let online = || registered.is_none_or(|root| root.offline(device_id).is_none());
        if !online() {
            continue;
        }
        removed += sweep_staging_in(root, ".partial-", false, live, &online)?;
        // A `.stale-` folder is one a build moved aside. It is removed only when its own marker
        // says Agora built it: an unmarked one was kept on purpose, for the person to inspect.
        removed += sweep_staging_in(root, ".stale-", true, live, &online)?;
        if !online() {
            continue;
        }
        let deployments = root.join("deployments");
        let read = match std::fs::read_dir(&deployments) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(BaseError::Other(format!(
                    "cannot read {} to sweep stale staging: {error}",
                    deployments.display()
                )))
            }
        };
        for entry in read.flatten() {
            let instance_dir = entry.path();
            if !instance_dir.is_dir() {
                continue;
            }
            removed += sweep_staging_in(&instance_dir, "game.partial-", false, live, &online)?;
        }
    }
    Ok(removed)
}

fn sweep_staging_in(
    folder: &Path,
    marker: &str,
    require_base_marker: bool,
    live: &std::collections::HashSet<u32>,
    online: &impl Fn() -> bool,
) -> Result<usize, BaseError> {
    if !online() {
        return Ok(0);
    }
    let read = match std::fs::read_dir(folder) {
        Ok(read) => read,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(BaseError::Other(format!(
                "cannot read {} to sweep stale staging: {error}",
                folder.display()
            )))
        }
    };
    let mut removed = 0usize;
    for entry in read.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // Names are `<prefix><marker><pid>-<uuid>`, as the builders write them.
        let Some((prefix, rest)) = name.rsplit_once(marker) else {
            continue;
        };
        let Some(owner) = rest
            .split('-')
            .next()
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if require_base_marker && !base_marker_matches(&path, prefix) {
            continue;
        }
        if live.contains(&owner) {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        if !online() {
            break;
        }
        std::fs::remove_dir_all(&path)?;
        removed += 1;
    }
    Ok(removed)
}

fn live_process_ids() -> std::collections::HashSet<u32> {
    let mut system = sysinfo::System::new();
    system.refresh_processes();
    system.processes().keys().map(|pid| pid.as_u32()).collect()
}

/// Whether two paths are provably one folder. A pair that cannot be resolved is **not** the same:
/// a caller that would otherwise copy a file onto itself, or delete a folder it cannot identify,
/// refuses instead.
fn proven_one_folder(one: &Path, other: &Path) -> bool {
    matches!(
        agora_game_api::compare_folder(one, other),
        agora_game_api::PathRelation::Same
    )
}

/// Whether two paths are provably two different folders. "Could not tell" is not one of them, so a
/// caller about to copy one onto the other refuses.
fn proven_two_folders(one: &Path, other: &Path) -> bool {
    matches!(
        agora_game_api::compare_folder(one, other),
        agora_game_api::PathRelation::Different
    )
}

/// The folder a record names, or a refusal: it has to be a base folder Agora made, and it may not
/// be the install it was built from.
///
/// Ownership is **resolved identity**, not spelling: a record whose `location` is an alias of one
/// of Agora's base folders — the same folder through a link or a junction — names that folder,
/// because the folder is what a caller acts on. Two answers, and one concrete one: the folder as
/// spelled, and that same folder resolved once, which is the value a caller about to delete must
/// use. A location that only differs in spelling from a base folder Agora never made, or a pair
/// that cannot be resolved at all, is refused.
pub(crate) fn trusted_base_folder(
    paths: &AppPaths,
    manifest: &BaseManifest,
    base_id: &str,
) -> Result<(PathBuf, PathBuf), BaseError> {
    require_online_base(paths, manifest)?;
    trusted_base_folder_in(known_base_roots(paths)?, manifest, base_id)
}

fn trusted_base_folder_in(
    roots: Vec<PathBuf>,
    manifest: &BaseManifest,
    base_id: &str,
) -> Result<(PathBuf, PathBuf), BaseError> {
    let refuse = |why: &str| {
        BaseError::Other(format!(
            "refusing to remove {}: the record for base {base_id} {why}",
            manifest.location.display()
        ))
    };
    if manifest.base_id != base_id {
        return Err(refuse("names a different base id"));
    }
    let folder = roots
        .iter()
        .map(|root| root.join(base_id))
        .find(|candidate| {
            matches!(
                agora_game_api::compare_folder(candidate, &manifest.location),
                agora_game_api::PathRelation::Same
            )
        })
        .ok_or_else(|| refuse("does not point at a base folder Agora made"))?;
    let folder_real = resolved_for_removal(&folder).map_err(|why| {
        refuse(&format!(
            "names a base folder that could not be resolved ({why}), so it was not removed"
        ))
    })?;
    let source_real = resolved_for_removal(&manifest.source_location).map_err(|why| {
        refuse(&format!(
            "names a source install that could not be resolved ({why}), so whether the base is \
             inside it could not be told"
        ))
    })?;
    let overlaps_source =
        folder_real.starts_with(&source_real) || source_real.starts_with(&folder_real);
    if overlaps_source {
        return Err(refuse("points at the install it was built from"));
    }
    Ok((folder, folder_real))
}

/// A path resolved once, for a decision about deleting it: the part that exists is canonicalized and
/// the part that does not is appended as written. An error means it cannot be done, which a caller
/// about to delete must treat as "do not", and the reason is reported rather than dropped.
fn resolved_for_removal(path: &Path) -> Result<PathBuf, String> {
    agora_game_api::resolve_destination(path).map_err(|error| error.to_string())
}

/// The game instances pinned to `base_id`. Fails closed: if the instance table
/// cannot be read, or a row's base reference cannot be parsed, the answer is an
/// error rather than "none", because the caller may be about to delete the base.
pub fn instances_pinning_base(paths: &AppPaths, base_id: &str) -> Result<Vec<String>, BaseError> {
    instances_pinning_base_with(paths, base_id, |path| std::fs::metadata(path), || {})
}

/// The same read with its state-database metadata lookup and its between-reads hook injected, so
/// an unreadable database and a move between the two reads can be exercised without depending on
/// the OS or the thread scheduler. Production passes the real filesystem and a no-op.
fn instances_pinning_base_with(
    paths: &AppPaths,
    base_id: &str,
    metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
    between_reads: impl Fn(),
) -> Result<Vec<String>, BaseError> {
    let unreadable = |e: &dyn std::fmt::Display| {
        BaseError::Other(format!(
            "cannot tell which instances use base {base_id}, so it is kept: {e}"
        ))
    };
    // No live database means no live pins ever were created here, but that is not
    // "nothing pins this base": a Recently-deleted entry is an independent source
    // and is scanned below either way.
    let db_path = paths.local_state_db();
    let mut instances = Vec::new();
    match metadata(&db_path) {
        Ok(_) => {
            let conn = rusqlite::Connection::open(&db_path).map_err(|e| unreadable(&e))?;
            let mut stmt = conn
                .prepare("SELECT instance_id, base_json FROM game_instance_bases")
                .map_err(|e| unreadable(&e))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| unreadable(&e))?;
            for row in rows {
                let (instance_id, base_json) = row.map_err(|e| unreadable(&e))?;
                let base_ref: agora_game_api::BaseReference = serde_json::from_str(&base_json)
                    .map_err(|e| unreadable(&format!("instance {instance_id}: {e}")))?;
                if matches!(&base_ref, agora_game_api::BaseReference::Pinned { id, .. } if id == base_id)
                {
                    instances.push(instance_id);
                }
            }
        }
        // A failed lookup other than absence is not an empty database. Without this,
        // an error would be read as "no instances", the base would be deleted, and a
        // later restore would lose its files.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(unreadable(&format!(
                "cannot inspect {}: {error}",
                db_path.display()
            )));
        }
    }
    // The caller holds InstanceLocations across both reads through the deletion: an instance
    // cannot move between live and Recently deleted while these two answers disagree.
    between_reads();
    // An instance in Recently deleted is still restorable, so its base must stay.
    for instance_id in trash_instances_pinning_base(paths, base_id)? {
        if !instances.contains(&instance_id) {
            instances.push(instance_id);
        }
    }
    // A manifest is an owner record even when no row agrees with it: a create or an import writes
    // its manifest before its row, so a crash in between leaves a pin nothing else records.
    for instance_id in instance_manifests_pinning_base(paths, base_id)? {
        if !instances.contains(&instance_id) {
            instances.push(instance_id);
        }
    }
    instances.sort();
    Ok(instances)
}

/// Every instance manifest, in the live instances folder and in both Recently deleted areas, whose
/// `base` is pinned to `base_id` (MASTER_SPEC §32.8).
///
/// The scan is deliberately wider than the database: a create or a general registration writes the
/// instance's manifest first and its row afterwards, so a crash in between — or a row the schema
/// refuses, as it does for a base on a Minecraft instance — leaves a manifest that pins a base and
/// no row that does. A folder that is a link is not followed, an entry that cannot be listed is
/// not skipped, and a manifest that cannot be read is not passed over: the caller is about to
/// delete a base, so "I could not tell" is never "nothing pins it". An entry with no manifest pins
/// nothing (a Minecraft instance keeps none), which is the one absence this reads as absence.
/// Read a record the pin scan needs: an instance manifest, or a Recently deleted entry record.
///
/// A record that is a link is refused by name. A link whose target is offline or on a drive that is
/// not mounted reads as "not found", and reading it that way would pass over the one record that
/// says an instance pins the base — and then the removal deletes the base (MASTER_SPEC §32.8).
/// Only a clean `NotFound` on a path that is not a link means there is no record here.
fn read_pin_record(path: &Path, base_id: &str) -> Result<Option<Vec<u8>>, BaseError> {
    let cannot_tell = |why: &dyn std::fmt::Display| {
        BaseError::Other(format!(
            "cannot read {}{why}, so Agora cannot tell whether the record there uses base {base_id}; \
             the base is kept",
            path.display()
        ))
    };
    match std::fs::symlink_metadata(path) {
        Ok(_) if is_reparse_point_or_symlink(path) => Err(BaseError::Other(format!(
            "{} is a link, so Agora cannot tell whether the record there uses base {base_id}; the \
             base is kept",
            path.display()
        ))),
        // Something that is not a file (a folder on the name) is not a record either, and what it
        // holds cannot be read as one.
        Ok(metadata) if !metadata.is_file() => Err(cannot_tell(&" is not a file")),
        Ok(_) => match std::fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) => Err(cannot_tell(&format!(" ({error})"))),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(cannot_tell(&format!(" ({error})"))),
    }
}

fn instance_manifests_pinning_base(
    paths: &AppPaths,
    base_id: &str,
) -> Result<Vec<String>, BaseError> {
    let unreadable = |path: &Path, error: &dyn std::fmt::Display| {
        BaseError::Other(format!(
            "cannot read {} while checking which instances use base {base_id}, so the base is \
             kept: {error}",
            path.display()
        ))
    };
    let mut instances = Vec::new();
    for (root, in_trash) in [
        (paths.instances_root(), false),
        (paths.recently_deleted_games_root(), true),
        (paths.recently_deleted_root(), true),
    ] {
        let read = match std::fs::read_dir(&root) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(BaseError::Other(format!(
                "cannot read {}, so Agora cannot tell which instances use base {base_id}: {error}",
                root.display()
            )))
            }
        };
        for entry in read {
            let entry = entry.map_err(|error| {
                BaseError::Other(format!(
                    "cannot read {}, so Agora cannot tell which instances use base {base_id}: {error}",
                    root.display()
                ))
            })?;
            let entry_path = entry.path();
            match std::fs::symlink_metadata(&entry_path) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) if is_reparse_point_or_symlink(&entry_path) => {
                    return Err(BaseError::Other(format!(
                        "{} is a link, so Agora cannot tell whether the instance in it uses base {base_id}; the base is kept",
                        entry_path.display()
                    )))
                }
                // A file beside the instance folders holds no instance.
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(unreadable(&entry_path, &error)),
            }
            let folder = if in_trash {
                entry_path.join("instance")
            } else {
                entry_path.clone()
            };
            if in_trash {
                match std::fs::symlink_metadata(&folder) {
                    Ok(metadata) if metadata.is_dir() => {}
                    Ok(_) => {
                        return Err(BaseError::Other(format!(
                            "{} is a link, so Agora cannot tell whether the instance in it uses base {base_id}; the base is kept",
                            folder.display()
                        )))
                    }
                    // A purged entry has no folder, and an entry of another shape pins nothing.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(unreadable(&folder, &error)),
                }
            }
            let manifest_path = folder.join("instance_manifest.json");
            let Some(bytes) = read_pin_record(&manifest_path, base_id)? else {
                continue;
            };
            let stored: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|error| unreadable(&manifest_path, &error))?;
            let Some(base) = stored.get("base") else {
                continue;
            };
            let base_ref: agora_game_api::BaseReference = serde_json::from_value(base.clone())
                .map_err(|error| unreadable(&manifest_path, &error))?;
            if !matches!(&base_ref, agora_game_api::BaseReference::Pinned { id, .. } if id == base_id)
            {
                continue;
            }
            let instance_id = stored
                .get("instance_id")
                .and_then(|id| id.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| entry.file_name().to_string_lossy().into_owned());
            instances.push(instance_id);
        }
    }
    Ok(instances)
}

/// The instances in Recently deleted whose entry is still restorable and whose base record names
/// `base_id`. An entry that cannot be read is an error: a caller about to delete a base must not
/// take "I could not tell" as "nothing pins it".
fn trash_instances_pinning_base(paths: &AppPaths, base_id: &str) -> Result<Vec<String>, BaseError> {
    let root = paths.recently_deleted_games_root();
    let read = match std::fs::read_dir(&root) {
        Ok(read) => read,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(BaseError::Other(format!(
                "cannot read {}, so Agora cannot tell which deleted instances use base {base_id}: {error}",
                root.display()
            )))
        }
    };
    let mut instances = Vec::new();
    for entry in read {
        let entry = entry.map_err(|error| {
            BaseError::Other(format!(
                "cannot read {}, so Agora cannot tell which deleted instances use base {base_id}: {error}",
                root.display()
            ))
        })?;
        let entry_path = entry.path();
        let record = entry_path.join("entry.json");
        let Some(text) = read_pin_record(&record, base_id)? else {
            continue;
        };
        let stored: serde_json::Value = serde_json::from_slice(&text).map_err(|error| {
            BaseError::Other(format!(
                "cannot read the deleted entry {}, so Agora cannot tell whether base {base_id} is in use: {error}",
                record.display()
            ))
        })?;
        let instance_id = stored
            .get("row")
            .and_then(|row| row.get("instance_id"))
            .and_then(|id| id.as_str())
            .ok_or_else(|| {
                BaseError::Other(format!(
                    "the deleted entry {} names no instance, so Agora cannot tell whether base {base_id} is in use",
                    record.display()
                ))
            })?;
        let base_json = stored
            .get("row")
            .and_then(|row| row.get("base_json"))
            .and_then(|value| value.as_str())
            .ok_or_else(|| {
                BaseError::Other(format!(
                    "the deleted entry {} names no base, so Agora cannot tell whether base {base_id} is in use",
                    record.display()
                ))
            })?;
        let base_ref: agora_game_api::BaseReference =
            serde_json::from_str(base_json).map_err(|error| {
                BaseError::Other(format!(
                    "the deleted entry {} has an unreadable base record, so Agora cannot tell whether base {base_id} is in use: {error}",
                    record.display()
                ))
            })?;
        if !matches!(&base_ref, agora_game_api::BaseReference::Pinned { id, .. } if id == base_id) {
            continue;
        }
        // Every entry counts, expired or not: an entry can be restored until it is purged, and
        // recovery can publish its row at any time, so its base has to stay until it is gone.
        instances.push(instance_id.to_string());
    }
    Ok(instances)
}

/// The damaged record the list shows under `base_id`, found by its real file name. The list names
/// a record by its file name without `.json`, which for a damaged file can be anything (`..`,
/// `x.`), so those ids can only be matched against the folder, never joined into a path.
fn damaged_record_listed_as(paths: &AppPaths, base_id: &str) -> Result<Option<PathBuf>, BaseError> {
    let entries = match std::fs::read_dir(paths.base_manifests_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(BaseError::Io(error)),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension() != Some(std::ffi::OsStr::new("json")) {
            continue;
        }
        let listed_as = path.file_stem().map(|stem| stem.to_string_lossy());
        if listed_as.as_deref() == Some(base_id) && read_manifest_file(&path).is_err() {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// What a base removal did.
///
/// A damaged record names no folder, so its folder may be on a drive Agora has no root for. The
/// record is still removed — it is what the person asked to delete — and the removal says which
/// roots it searched so nobody counts the space as freed on a folder it never found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BaseRemoval {
    /// What the person has to know. The base is gone from the list either way; these say what
    /// could not be checked.
    pub warnings: Vec<String>,
}

pub fn remove_base(paths: &AppPaths, base_id: &str) -> Result<BaseRemoval, BaseError> {
    remove_base_with_options(paths, base_id, false)
}

pub fn remove_base_with_options(
    paths: &AppPaths,
    base_id: &str,
    forget_offline: bool,
) -> Result<BaseRemoval, BaseError> {
    remove_base_using(
        paths,
        base_id,
        forget_offline,
        &base_root_device,
        || {},
        |path| std::fs::metadata(path),
        |path| std::fs::remove_file(path),
    )
}

/// Whether anything is at `path`, as `stat` reports it. Only a clean `NotFound` means nothing is
/// there; a stat that fails any other way is "could not tell" and an error, because a removal that
/// reads that as "gone" leaves the folder behind and deletes the record that named it.
fn path_present_with(
    stat: &dyn Fn(&Path) -> std::io::Result<std::fs::Metadata>,
    path: &Path,
) -> Result<bool, BaseError> {
    match stat(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(BaseError::Other(format!(
            "Agora cannot tell whether {} is still there, so nothing was removed: {error}",
            path.display()
        ))),
    }
}

/// Removal with the pinning read's hooks, every stat it makes and the record's deletion injected.
/// See [`instances_pinning_base_with`]. Production calls this through [`remove_base`]; the first
/// closure runs inside the removal's locks, and the last one deletes the record, so a record that
/// cannot be deleted can be exercised without depending on what the operating system lets a
/// file's permissions do. The stat is injected for the same reason: a stat that fails with
/// anything but `NotFound` must not be read as "that folder is gone".
#[doc(hidden)]
pub fn remove_base_with(
    paths: &AppPaths,
    base_id: &str,
    between_reads: impl Fn(),
    metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
    remove_record: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<BaseRemoval, BaseError> {
    remove_base_using(
        paths,
        base_id,
        false,
        &base_root_device,
        between_reads,
        metadata,
        remove_record,
    )
}

fn remove_base_using(
    paths: &AppPaths,
    base_id: &str,
    forget_offline: bool,
    device_id: &dyn Fn(&Path) -> Option<String>,
    between_reads: impl Fn(),
    metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
    remove_record: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<BaseRemoval, BaseError> {
    let forget_only_offline = || {
        BaseError::Other(format!(
            "base {base_id} has no identifiable offline drive. --forget-offline only forgets records on offline drives."
        ))
    };
    let locks = crate::lock_manager::LockManager::new(paths.locks_root());
    // A plain id can also be named by a build or a framework repair, so take its lock first. A
    // damaged record is listed under a file name that need not be a valid lock component; it only
    // removes that one record, but still takes the locations lock below.
    let plain_id = is_plain_base_id(base_id);
    let _base_lock = plain_id
        .then(|| {
            locks.acquire(
                crate::lock_manager::LockResource::Base(base_id.to_string()),
                "remove-base",
            )
        })
        .transpose()
        .map_err(|error| BaseError::Other(error.to_string()))?;
    // Hold InstanceLocations from the first pinning read through the deletion. A move between live
    // and Recently deleted can otherwise hide an instance from both reads, letting us delete a
    // base it still pins. Nothing else is locked while this guard is alive; on a busy lock, keep
    // the base and tell the caller to retry.
    let _locations = locks.try_instance_locations("remove-base").map_err(|error| {
        BaseError::Other(format!(
            "base {base_id} was kept because instance locations are busy: {error}. Retry once the instance move or scan finishes."
        ))
    })?;
    if !plain_id {
        if forget_offline {
            return Err(forget_only_offline());
        }
        // Not a name that can reach a folder or a manifest path, but the list can still show a
        // damaged record under it. That record file (and nothing else) is removed.
        let Some(record) = damaged_record_listed_as(paths, base_id)? else {
            return Err(BaseError::Other(format!(
                "'{base_id}' is not a base id, so nothing was removed."
            )));
        };
        let pinning = instances_pinning_base_with(paths, base_id, &metadata, &between_reads)?;
        if !pinning.is_empty() {
            return Err(BaseError::InUse { instances: pinning });
        }
        let record_metadata = std::fs::symlink_metadata(&record)?;
        if !record_metadata.is_file()
            || record.parent() != Some(paths.base_manifests_dir().as_path())
        {
            return Err(BaseError::Other(format!(
                "refusing to remove {}: it is not a plain record file",
                record.display()
            )));
        }
        std::fs::remove_file(&record)?;
        return Ok(BaseRemoval::default());
    }
    let pinning = instances_pinning_base_with(paths, base_id, &metadata, &between_reads)?;
    if !pinning.is_empty() {
        return Err(BaseError::InUse { instances: pinning });
    }

    let manifest_path = paths.base_manifest_path(base_id);
    if !path_present_with(&metadata, &manifest_path)? {
        return Err(BaseError::NotFound(base_id.to_string()));
    }
    // A record that cannot be read at all is an error, not a damaged record: a failed read of a
    // healthy record must never be taken as permission to delete a folder elsewhere.
    let text = std::fs::read_to_string(&manifest_path)?;
    let roots = read_base_roots(paths)?;
    match serde_json::from_str::<BaseManifest>(&text) {
        Ok(manifest) => {
            if manifest.base_id == base_id {
                if let Some(root) = offline_base_root(&roots, &manifest.location, device_id) {
                    if !forget_offline {
                        return Err(BaseError::Offline(root));
                    }
                    remove_record(&manifest_path)?;
                    return Ok(BaseRemoval {
                        warnings: vec![format!(
                            "Only the record was forgotten. The base is {root}."
                        )],
                    });
                }
            }
            if forget_offline {
                return Err(forget_only_offline());
            }
            // Delete the value that was checked: the folder resolved once, not the spelling the
            // record happened to use.
            let online_roots = std::iter::once(paths.bases_dir())
                .chain(
                    roots
                        .iter()
                        .filter(|root| root.offline(device_id).is_none())
                        .map(|root| root.path.clone()),
                )
                .collect();
            let (folder, resolved) = trusted_base_folder_in(online_roots, &manifest, base_id)?;
            let check_drive = || match offline_base_root(&roots, &folder, device_id) {
                Some(root) => Err(BaseError::Offline(root)),
                None => Ok(()),
            };
            if path_present_with(&metadata, &resolved)? {
                check_drive()?;
                std::fs::remove_dir_all(&resolved)?;
                // A folder that outlived its own removal is still there. Deleting the record now
                // would leave it unbilled and unremovable, so the record stays and the removal
                // says what is left.
                if path_present_with(&metadata, &resolved)? {
                    return Err(BaseError::Other(format!(
                        "base {base_id}'s folder at {} is still there after it was removed, so its \
                         record was kept: the base keeps being listed until that folder is deleted \
                         by hand, or the removal is run again.",
                        resolved.display()
                    )));
                }
            }
            check_drive()?;
            // The folder is gone; a record that stays behind is the base still listed, so the
            // removal did not finish and must not say it did.
            if let Err(error) = remove_record(&manifest_path) {
                return Err(BaseError::Other(format!(
                    "base {base_id}'s folder was removed, but its record at {} could not be \
                     deleted ({error}). The record is left where it was: the base keeps being \
                     listed as damaged until that file is deleted by hand, or the removal is run \
                     again once nothing holds it.",
                    manifest_path.display()
                )));
            }
            Ok(BaseRemoval::default())
        }
        // The record reads but is not a base record, so there is no recorded location to check.
        // Only the folder the id names in the data folder's bases folder is removed, and only if
        // it is a plain folder.
        Err(_) if forget_offline => {
            let Some(root) = roots.iter().find_map(|root| root.offline(device_id)) else {
                return Err(forget_only_offline());
            };
            remove_record(&manifest_path)?;
            Ok(BaseRemoval {
                warnings: vec![format!(
                    "Only the damaged record was forgotten. Agora could not check the drive at {}.",
                    root.path.display()
                )],
            })
        }
        Err(_) => remove_damaged_base(paths, base_id, &manifest_path, &metadata, &roots, device_id),
    }
}

/// What repairing one framework in a pinned base copied and what it could not find.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameworkRepair {
    pub framework: String,
    pub name: String,
    /// How many files the framework declares as required.
    pub required_total: usize,
    /// Required files copied from the source install into the base in this repair.
    pub copied: Vec<String>,
    /// Required files the base already had (any case).
    pub already_present: Vec<String>,
    /// Required files the source install does not have either.
    pub missing_from_source: Vec<String>,
}

impl FrameworkRepair {
    /// Whether the base now has every required file.
    pub fn is_complete(&self) -> bool {
        self.missing_from_source.is_empty()
    }
}

/// Re-capture a framework's declared required files from the source install into an existing
/// base. This repairs a base pinned before the framework's `required` list existed, or one whose
/// source install lacked the scripts. Files the source lacks are reported, not invented; the
/// caller can then tell the user to install the framework as content.
pub fn repair_framework(
    paths: &AppPaths,
    base_id: &str,
    framework: &FrameworkDefinition,
) -> Result<FrameworkRepair, BaseError> {
    // Repairing a base copies files into it, so it is a major action (§32.9): a settings store
    // nobody can read refuses before anything is written, and the base is left as it was.
    crate::settings::admit_action_at(&paths.local_state_db())
        .map_err(|error| BaseError::Other(error.to_string()))?;
    if !is_plain_base_id(base_id) {
        return Err(BaseError::NotFound(base_id.to_string()));
    }
    let manifest_path = paths.base_manifest_path(base_id);
    if !manifest_path.exists() {
        return Err(BaseError::NotFound(base_id.to_string()));
    }
    let read_manifest = || -> Result<BaseManifest, BaseError> {
        let manifest = serde_json::from_str(&std::fs::read_to_string(&manifest_path)?)?;
        require_online_base(paths, &manifest)?;
        Ok(manifest)
    };
    let mut manifest = read_manifest()?;
    let Some(detection) = &framework.detection else {
        return Err(BaseError::Other(format!(
            "{} declares no detection, so there is nothing to repair",
            framework.name
        )));
    };
    if detection.required.is_empty() {
        return Err(BaseError::Other(format!(
            "{} declares no required files, so there is nothing to repair",
            framework.name
        )));
    }
    let marker_matches = |path: &str| {
        let marker = fold_path_case(detection.marker.as_str());
        let path = fold_path_case(path);
        if marker.contains('*') {
            agora_game_api::glob_match(&marker, &path)
        } else {
            marker == path
        }
    };
    if !manifest.files.iter().any(|file| marker_matches(&file.path)) {
        return Err(BaseError::FrameworkNotInstalled(framework.name.clone()));
    }
    if !manifest.location.is_dir() {
        return Err(BaseError::Other(format!(
            "the base folder {} is missing",
            manifest.location.display()
        )));
    }
    if !manifest.source_location.is_dir() {
        return Err(BaseError::Other(format!(
            "the source install {} is missing",
            manifest.source_location.display()
        )));
    }
    // Copying a file onto itself zeroes it. A base whose source install is its own folder cannot
    // be repaired by copying, so nothing is written — and a pair that cannot be resolved is refused
    // for the same reason: it might be one folder.
    if !proven_two_folders(&manifest.location, &manifest.source_location) {
        return Err(BaseError::Other(format!(
            "refusing to repair {}: the base folder and its source install are the same folder, or \
             could not be told apart ({})",
            framework.name,
            manifest.location.display()
        )));
    }

    let _lock = crate::lock_manager::LockManager::new(paths.locks_root())
        .acquire(
            crate::lock_manager::LockResource::Base(base_id.to_string()),
            "repair-framework",
        )
        .map_err(|e| BaseError::Other(e.to_string()))?;
    // A build may have finished while this waited; repair the record that is on disk now.
    manifest = read_manifest()?;

    let mut copied = Vec::new();
    let mut already_present = Vec::new();
    let mut missing_from_source = Vec::new();
    for required in &detection.required {
        let required = required.as_str();
        let recorded = manifest
            .files
            .iter()
            .position(|file| fold_path_case(&file.path) == fold_path_case(required));
        let destination = match recorded {
            Some(index) => manifest.location.join(&manifest.files[index].path),
            None => manifest.location.join(required),
        };
        let source = manifest.source_location.join(required);
        if !proven_two_folders(&source, &destination) {
            return Err(BaseError::Other(format!(
                "refusing to repair {required}: its source and destination are the same file or \
                 could not be told apart ({})",
                source.display()
            )));
        }
        // The manifest's word is not enough: the file has to be on disk with the size and digest
        // the record states, or it is replaced.
        let present_and_correct = recorded.is_some_and(|index| {
            let file = &manifest.files[index];
            std::fs::metadata(&destination).is_ok_and(|metadata| {
                metadata.is_file()
                    && metadata.len() == file.size
                    && hash_file(&destination).is_ok_and(|sha256| sha256 == file.sha256)
            })
        });
        if present_and_correct {
            already_present.push(required.to_string());
            continue;
        }
        if !source.is_file() {
            missing_from_source.push(required.to_string());
            continue;
        }
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&source, &destination)?;
        let sha256 = hash_file(&destination)?;
        let metadata = std::fs::metadata(&destination)?;
        let source_sha256 = hash_file(&source)?;
        let source_size = std::fs::metadata(&source)?.len();
        if sha256 != source_sha256 || metadata.len() != source_size {
            return Err(BaseError::Other(format!(
                "the copy of {required} into {} does not match its source {}",
                destination.display(),
                source.display()
            )));
        }
        let identity = get_file_identity(&destination);
        let modified_unix_ms = get_modified_unix_ms(&metadata);
        match recorded {
            Some(index) => {
                let file = &mut manifest.files[index];
                file.size = metadata.len();
                file.sha256 = sha256;
                file.linked = false;
                file.identity = identity;
                file.modified_unix_ms = modified_unix_ms;
            }
            None => manifest.files.push(BaseFile {
                path: required.to_string(),
                size: metadata.len(),
                sha256,
                linked: false,
                identity,
                modified_unix_ms,
            }),
        }
        copied.push(required.to_string());
    }
    manifest
        .files
        .sort_by(|left, right| left.path.cmp(&right.path));
    manifest
        .incomplete_frameworks
        .retain(|entry| entry.framework != framework.id.as_str());
    if !missing_from_source.is_empty() {
        manifest.incomplete_frameworks.push(IncompleteFramework {
            framework: framework.id.as_str().to_string(),
            name: framework.name.clone(),
            missing: missing_from_source.clone(),
        });
    }

    let unique = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
    let manifests_dir = paths.base_manifests_dir();
    std::fs::create_dir_all(&manifests_dir)?;
    let tmp_manifest = manifests_dir.join(format!("{base_id}.json.tmp-{unique}"));
    std::fs::write(&tmp_manifest, serde_json::to_string_pretty(&manifest)?)?;
    std::fs::rename(&tmp_manifest, &manifest_path)?;

    Ok(FrameworkRepair {
        framework: framework.id.as_str().to_string(),
        name: framework.name.clone(),
        required_total: detection.required.len(),
        copied,
        already_present,
        missing_from_source,
    })
}

/// Remove a base whose record cannot be read: the folder the id names in the data folder's bases
/// folder (if there is one), then the record. A base on another drive keeps its folder under that
/// drive's root, because a damaged record does not say where that is.
///
/// So the answer is not "removed" unless the folder is known to be gone. A folder with the base's
/// name under another registered root is named and left alone (a folder's name is not proof that
/// it is this base), and a folder found nowhere is named as missing from every root that was
/// looked in, rather than passed off as a removal that finished.
fn remove_damaged_base(
    paths: &AppPaths,
    base_id: &str,
    manifest_path: &Path,
    stat: &dyn Fn(&Path) -> std::io::Result<std::fs::Metadata>,
    roots: &[RegisteredBaseRoot],
    device_id: &dyn Fn(&Path) -> Option<String>,
) -> Result<BaseRemoval, BaseError> {
    let mut elsewhere = Vec::new();
    for root in roots {
        let candidate = root.path.join(base_id);
        if let Some(offline) = root.offline(device_id) {
            return Err(BaseError::Other(format!(
                "the damaged record was kept because Agora cannot check a base {}. Its potential folder is {}. Use --forget-offline to forget only the record.",
                offline, candidate.display()
            )));
        }
        if path_present_with(stat, &candidate)? {
            elsewhere.push(candidate);
        }
    }
    if !elsewhere.is_empty() {
        return Err(BaseError::Other(format!(
            "base {base_id}'s record is damaged, so it cannot say where its folder is. A folder \
             with that name is under {}, and nothing there was deleted: a damaged record is not \
             proof that a folder is this base. Check it, and delete it by hand if it is — the \
             record stays until its folder is resolved.",
            elsewhere
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let folder = paths.bases_dir().join(base_id);
    let mut removed_here = false;
    match stat(&folder) {
        Ok(metadata) => {
            if is_reparse_point_or_symlink(&folder) || !metadata.is_dir() {
                return Err(BaseError::Other(format!(
                    "refusing to remove {}: it is not a plain folder",
                    folder.display()
                )));
            }
            std::fs::remove_dir_all(&folder)?;
            if path_present_with(stat, &folder)? {
                return Err(BaseError::Other(format!(
                    "base {base_id}'s folder at {} is still there after it was removed, so its \
                     record was kept.",
                    folder.display()
                )));
            }
            removed_here = true;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(BaseError::Io(error)),
    }
    std::fs::remove_file(manifest_path)?;
    if removed_here {
        return Ok(BaseRemoval::default());
    }
    // The record is gone, which is what the person asked to have removed; the folder it named was
    // never found. The base leaves the list, and the warning says where Agora looked, so nobody
    // counts the space as freed for a folder on a drive it has no root for.
    Ok(BaseRemoval {
        warnings: vec![format!(
            "base {base_id}'s record was damaged and has been removed, but no folder for it was \
             found in {}. A base on another drive keeps its folder under that drive's own bases \
             folder; check there before the space counts as freed.",
            std::iter::once(paths.bases_dir())
                .chain(roots.iter().map(|root| root.path.clone()))
                .map(|root| root.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )],
    })
}

#[cfg(test)]
mod external_root_tests {
    use super::*;

    #[test]
    fn offline_external_root_uses_the_registered_device() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_root(tmp.path().join("data"));
        let root = tmp.path().join("external");
        let base_id = "skyrim-se_steam_1.0.0_nobuild";
        std::fs::create_dir_all(paths.base_manifests_dir()).unwrap();
        register_base_root(&paths, &root).unwrap();
        let registered = read_base_roots(&paths).unwrap();
        let original_device = registered[0].device_id.clone().unwrap();
        let base = root.join(base_id);
        std::fs::create_dir(&base).unwrap();
        let manifest = paths.base_manifest_path(base_id);
        std::fs::write(
            &manifest,
            serde_json::json!({
                "manifest_version": 1,
                "base_id": base_id,
                "runtime": { "game": "skyrim-se", "store": "steam", "version": "1.0.0", "build": null },
                "mode": "copied",
                "source_install": "steam:489830",
                "source_location": tmp.path().join("game"),
                "location": base,
                "created_unix_ms": 0,
                "files": [],
                "skipped": [],
            }).to_string(),
        ).unwrap();
        let staging = root.join(format!("{base_id}.partial-1234-dead"));
        std::fs::create_dir(&staging).unwrap();
        let live = HashSet::new();
        let original = |_: &Path| Some(original_device.clone());
        let replacement = |_: &Path| Some(format!("{original_device}-replacement"));
        let remove = |forget_offline, device_id: &dyn Fn(&Path) -> Option<String>| {
            remove_base_using(
                &paths,
                base_id,
                forget_offline,
                device_id,
                || {},
                |path| std::fs::metadata(path),
                |path| std::fs::remove_file(path),
            )
        };

        assert!(matches!(
            &list_bases_with_device(&paths, &original).unwrap()[..],
            [BaseEntry::Readable(listing)] if listing.present
        ));
        assert!(remove(true, &original).is_err());
        assert_eq!(
            sweep_stale_staging_with_device(&paths, &original, &live).unwrap(),
            1
        );
        std::fs::create_dir(&staging).unwrap();

        let marker = root.join(BASE_ROOT_MARKER);
        let saved_marker = tmp.path().join(BASE_ROOT_MARKER);
        std::fs::rename(&marker, &saved_marker).unwrap();
        assert!(matches!(
            &list_bases_with_device(&paths, &original).unwrap()[..],
            [BaseEntry::Offline(base)] if !base.root.unverified
        ));
        assert!(matches!(
            remove(false, &original),
            Err(BaseError::Offline(_))
        ));
        assert_eq!(
            sweep_stale_staging_with_device(&paths, &original, &live).unwrap(),
            0
        );
        assert!(staging.is_dir());
        std::fs::rename(&saved_marker, &marker).unwrap();

        for (device_id, unverified) in [
            (&replacement as &dyn Fn(&Path) -> Option<String>, false),
            (&original, true),
        ] {
            if unverified {
                std::fs::write(
                    paths.base_roots_file(),
                    serde_json::to_vec(&[&root]).unwrap(),
                )
                .unwrap();
            }
            assert!(matches!(
                &list_bases_with_device(&paths, device_id).unwrap()[..],
                [BaseEntry::Offline(base)] if base.root.path == root && base.root.unverified == unverified
            ));
            assert!(matches!(
                remove(false, device_id),
                Err(BaseError::Offline(_))
            ));
            assert!(manifest.is_file());
            assert_eq!(
                sweep_stale_staging_with_device(&paths, device_id, &live).unwrap(),
                0
            );
            assert!(staging.is_dir());
        }

        // Restore the original registration before forgetting the mismatched volume.
        std::fs::write(
            paths.base_roots_file(),
            serde_json::to_vec(&registered).unwrap(),
        )
        .unwrap();
        remove(true, &replacement).unwrap();
        assert!(!manifest.exists());
        assert!(base.is_dir());
        assert!(staging.is_dir());
        assert_eq!(
            read_base_roots(&paths).unwrap()[0].device_id,
            Some(original_device)
        );
    }
}
