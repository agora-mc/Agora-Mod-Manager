//! The swap: a tool that works on the real install's `Data` folder runs on a real, writable copy of
//! it (MASTER_SPEC §26.9, slice 4e).
//!
//! Skyrim's tools read the install path from the registry or their own config (the real Nemesis
//! logged `Data Directory: D:\...\data\`), and some open files for writing that a link cannot take.
//! So for the length of one run the real `Data` is renamed aside (`Data.agora-aside-<run>`), the
//! copy is renamed into its place, and the tool runs. When it ends the copy is renamed back and the
//! real `Data` is renamed back. The real `Data` is never written into, only renamed. The copy itself
//! and where it lives are in `game_tool_copy`.
//!
//! The discipline follows `game_user_files`: a journal is written, and made durable, before anything
//! is renamed or copied. The run holds the game/store user-files lock (`LockResource::GameUserFiles`)
//! for the whole operation — from before the journal is written, through the copy, the spawned
//! tool's run and the post-exit capture, until the journal is cleared — and every recovery takes
//! that same lock with no wait, so a run that is still going can never be recovered underneath it.
//! A journal left by a crash is put back by the next check, which runs before any
//! launch, deploy, tool run or user-files session for that game, and by the one startup recovery pass
//! every adapter runs (`startup_recovery::run_at_startup`). Recovery discards the run's writes rather
//! than capturing them: the copy is deleted, or moved home and deleted. It never
//! merges folders and never overwrites. It deletes a folder only when that folder's marker matches the
//! journal and its path is one the swap derives from trusted inputs (the instance's base and install,
//! never the journal's own paths).
//!
//! The journal lives at `<data>/tool-swaps/<game>_<store>.json`.

use std::path::{Path, PathBuf};

use agora_game_api::fold_path_case;
use agora_game_api::{BaseReference, GameDefinition, GameId, StoreId};
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;
use crate::game_base::BaseManifest;
use crate::game_launch::{processes_running_from, RunningGameProcess};
use crate::game_tool_copy::{self, CopyKind};
use crate::lock_manager::LockResource;

/// The name prefix of the folder the real `Data` is renamed to during a run.
pub const ASIDE_PREFIX: &str = "Data.agora-aside-";
/// The name prefix of a per-run copy on the install's volume (`<install>\Data.agora-copy-<run>`).
pub const COPY_PREFIX: &str = "Data.agora-copy-";
/// The last journal version before the envelope (junction swaps were version 1). Both are read only to
/// be refused by name: recovery never improvises on a journal it cannot prove.
pub const LEGACY_JOURNAL_VERSION: u32 = 2;

/// Where a tool swap had got to, the swap journal's state on the envelope (MASTER_SPEC §32.11).
///
/// Recovery still checks the disk positions before every move (`restore_and_discard`); the state
/// says which positions the run can have left, and when a tool may be running unseen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SwapState {
    /// The journal is written; the real `Data` and the copy may be anywhere between untouched and
    /// swapped (engage may have been cut off).
    Prepared,
    /// About to spawn the tool: until a process is recorded, a tool may be running that no record
    /// can see, so recovery needs a hand unless a recorded process is provably gone.
    Spawning,
    /// The tool's process is recorded.
    Running,
    /// The tool has exited; the copy is going home and the real `Data` coming back.
    Restoring,
}

impl crate::recovery::JournalState for SwapState {
    const KIND: crate::recovery::OperationKind = crate::recovery::OperationKind::ToolSwap;
}

/// A new swap journal's envelope, under the game's user-files lock the run holds from before the
/// journal is written until it is cleared.
pub fn new_envelope(
    lock: &crate::lock_manager::LockResource,
) -> Result<crate::recovery::Envelope<SwapState>, SwapError> {
    Ok(crate::recovery::Envelope::new(
        lock,
        SwapState::Prepared,
        Vec::new(),
    )?)
}

#[derive(Debug, thiserror::Error)]
pub enum SwapError {
    /// A run was refused before anything changed, or recovery must wait for a run that is still going.
    #[error("{0}")]
    Refused(String),
    /// Recovery found something it will not change, and says exactly what is where.
    #[error("{0}")]
    Stuck(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("lock error: {0}")]
    Lock(#[from] crate::error::LauncherError),
    /// Something the swap needed could not be read or made, with the reason.
    #[error("{0}")]
    Other(String),
}

/// What a swap changed, written before the first change and removed only after the real `Data` is
/// back (version 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwapJournal {
    /// The envelope every crash journal shares: operation id, kind, the lock, the writer, the state.
    #[serde(flatten)]
    pub envelope: crate::recovery::Envelope<SwapState>,
    pub game: String,
    pub store: String,
    pub instance_id: String,
    pub tool: String,
    pub run: String,
    pub started_unix_ms: i64,
    /// The real install folder, whose `Data` is swapped.
    pub install_dir: PathBuf,
    /// The real `Data` folder.
    pub real_data: PathBuf,
    /// Where the real `Data` is renamed to for the run.
    pub aside: PathBuf,
    /// Whether the copy is kept between runs or made for this run only.
    pub copy_kind: CopyKind,
    /// The copy's folder: `<swap>\Data` when kept, `<install>\Data.agora-copy-<run>` when per run.
    pub copy_dir: PathBuf,
    /// The instance's swap folder under its base's deployments folder.
    pub swap_dir: PathBuf,
    /// The processes this swap started, recorded so recovery can see a run that is still going
    /// even when the tool runs from outside the install folder.
    #[serde(default)]
    pub processes: Vec<crate::process_identity::ProcessIdentity>,
}

impl SwapJournal {
    /// Whether the run had recorded that it was about to spawn the tool, and not yet the tool's
    /// process: while that holds and no recorded process is provably dead, recovery cannot tell
    /// whether a tool is running, so the journal needs a hand, never an automatic restore.
    pub fn spawning(&self) -> bool {
        self.envelope.state == SwapState::Spawning
    }
}

/// A journal found on disk, for `games tools-swap status`.
#[derive(Debug, Clone)]
pub struct PendingSwap {
    pub game: String,
    pub store: String,
    pub path: PathBuf,
    pub journal: Option<SwapJournal>,
    pub read_error: Option<String>,
    /// A process runs from the install folder: the run is still going.
    pub running: bool,
}

/// What a startup or explicit recovery did for one journal.
#[derive(Debug, Clone)]
pub enum Recovery {
    Restored(Box<SwapJournal>),
    Stuck(String),
}

/// Where a swap of one instance goes. Built from trusted inputs only: the install folder and the
/// deployments folder come from the instance's pinned base manifest, never from a journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapLocation {
    pub install: PathBuf,
    /// `<bases>\deployments\<instance>\swap`.
    pub swap_dir: PathBuf,
    pub base_id: String,
    pub store: String,
}

/// A test seam: stands in for the volume check and the free space of the context it is installed
/// on, until it is set back to `None`. Production never sets it.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VolumeSeam {
    pub same_volume: Option<bool>,
    pub free_bytes: Option<u64>,
}

/// Where in a swap run the test hook fires.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunHookPoint {
    /// The real `Data` is renamed aside and the copy is in place; the tool has not spawned yet.
    BeforeSpawn,
    /// The tool has exited; the copy is being put back and its writes captured.
    PostExitCapture,
    /// The tool was spawned but its identity is not yet recorded in the journal (the window in
    /// which a dead Agora leaves a live tool unrecorded).
    AfterSpawnBeforeRecord,
    /// The links-captured tool has exited; its writes are being captured from the farm.
    LinksPostExitCapture,
    /// Immediately before the durable "spawning" mark is persisted, on any capture path.
    BeforeSpawningMark,
}

/// The hook a test installs on a context to see the swap's windows.
#[doc(hidden)]
pub type RunHook = std::sync::Arc<dyn Fn(&Ctx, Option<&SwapJournal>, RunHookPoint) + Send + Sync>;

/// A test seam that makes journal writes fail: the hook returns `true` for a journal path whose
/// write should fail.
#[doc(hidden)]
pub type WriteFaultHook = std::sync::Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// Fire the run hook of `ctx` at `point`, when a test installed one on it. `journal` is the swap
/// journal of the run, when the run has one (the links and VFS paths have only the user-files
/// session journal). Production never installs a hook, so this does nothing.
#[doc(hidden)]
pub fn run_hook(ctx: &Ctx, journal: Option<&SwapJournal>, point: RunHookPoint) {
    let hook = ctx.test_seams.run_hook();
    if let Some(hook) = hook {
        hook(ctx, journal, point);
    }
}

/// Whether a journal write to `path` fails right now (a test installed a fault hook on `seams`
/// that names the path). Production never installs a hook, so this is always `false`.
#[doc(hidden)]
pub fn write_fault_fires(seams: &crate::test_seams::TestSeams, path: &Path) -> bool {
    seams.write_fault_fires(path)
}

/// The journal file of one game and store.
pub fn journal_path(ctx: &Ctx, game: &str, store: &str) -> PathBuf {
    ctx.paths.tool_swap_journal_path(game, store)
}

/// Write a journal durably: the bytes are on disk (`sync_all`) before this returns, and the file
/// appears under its final name only once they are.
pub fn write_journal(ctx: &Ctx, journal: &SwapJournal) -> Result<(), SwapError> {
    let path = journal_path(ctx, &journal.game, &journal.store);
    // Test seam only: `write_fault_fires` is false unless the context's test installed a fault
    // hook, so production writes never fail here.
    if write_fault_fires(&ctx.test_seams, &path) {
        return Err(SwapError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "journal write fault injected by the test hook",
        )));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // The shared durable writer: a temporary file flushed, renamed into place, and the folder entry
    // flushed, so a power cut never brings back no journal for a swap whose Data has moved.
    crate::recovery::write(&path, journal)?;
    Ok(())
}

/// Remove a journal, the last step of a swap. Only "not found" is already removed.
pub fn remove_journal(ctx: &Ctx, journal: &SwapJournal) -> Result<(), SwapError> {
    let path = journal_path(ctx, &journal.game, &journal.store);
    match std::fs::remove_file(&path) {
        Ok(()) => crate::recovery::sync_parent(&path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Read a journal. A version 1 journal (a junction swap, which this Agora no longer makes or reads) is
/// refused by name, and nothing is changed.
pub fn read_journal(path: &Path) -> Result<SwapJournal, SwapError> {
    let text = std::fs::read_to_string(path)?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        SwapError::Stuck(format!(
            "the swap journal {} is unreadable ({e}), so Agora cannot tell what it changed. Nothing was changed. Find the real install's Data folder and any Data.agora-aside-* or Data.agora-copy-* folder next to it, and put them back by hand, then delete the journal.",
            path.display()
        ))
    })?;
    if value.get("format").is_some() {
        let journal: SwapJournal = serde_json::from_value(value).map_err(|e| {
            SwapError::Stuck(format!(
                "the swap journal {} is unreadable ({e}). Nothing was changed.",
                path.display()
            ))
        })?;
        if journal.envelope.kind != crate::recovery::OperationKind::ToolSwap {
            return Err(SwapError::Stuck(format!(
                "the swap journal {} is a {} journal, not a tool swap's. Nothing was changed.",
                path.display(),
                journal.envelope.kind.as_str()
            )));
        }
        return Ok(journal);
    }
    match value.get("version").and_then(serde_json::Value::as_u64) {
        Some(1) => {
            let field = |name: &str| {
                value
                    .get(name)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("(unknown)")
                    .to_string()
            };
            Err(SwapError::Stuck(format!(
                "the swap journal {} is version 1: a junction swap, which this Agora no longer makes or reads. Nothing was changed. If {} is a link, remove the link by hand; if {} is the original folder, rename it back to {}, and then delete the journal.",
                path.display(),
                field("real_data"),
                field("aside"),
                field("real_data")
            )))
        }
        Some(v) if v == u64::from(LEGACY_JOURNAL_VERSION) => {
            let field = |name: &str| {
                value
                    .get(name)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("(unknown)")
                    .to_string()
            };
            Err(SwapError::Stuck(format!(
                "the swap journal {} was written by an older Agora, before journals recorded who \
                 wrote them, so Agora cannot prove the run is over. Nothing was changed. If no tool \
                 of instance {} is running, put the real Data folder back by hand: rename {} to {} \
                 if {} is the copy, or delete the copy only if you are sure, then delete the journal.",
                path.display(),
                field("instance_id"),
                field("aside"),
                field("real_data"),
                field("real_data")
            )))
        }
        other => Err(SwapError::Stuck(format!(
            "the swap journal {} has version {}, which this Agora does not read. Nothing was changed.",
            path.display(),
            other.map(|v| v.to_string()).unwrap_or_else(|| "none".into())
        ))),
    }
}

/// Whether a path is a link that redirects a name, from the game contract: a symbolic link, a
/// junction or a mount point. A cloud placeholder or a deduplicated file is an ordinary folder, and
/// a missing path redirects nothing.
pub fn is_reparse_point(path: &Path) -> bool {
    agora_game_api::redirects_a_name(path)
}

#[cfg(windows)]
fn link_target(link: &Path) -> Option<PathBuf> {
    junction::get_target(link).ok()
}

#[cfg(not(windows))]
fn link_target(link: &Path) -> Option<PathBuf> {
    std::fs::read_link(link).ok()
}

/// What a path is, in words for a message.
pub fn describe_folder(path: &Path) -> String {
    if is_reparse_point(path) {
        match link_target(path) {
            Some(target) => format!("a link to {}", target.display()),
            None => "a link whose target Agora cannot read".to_string(),
        }
    } else if path.is_dir() {
        format!("a folder with {} file(s)", count_files(path))
    } else if path.exists() {
        "a file".to_string()
    } else {
        "missing".to_string()
    }
}

/// The files under a folder, recursively. Only used to describe a folder in a message.
fn count_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() && !is_reparse_point(&path) => count_files(&path),
                Ok(_) => 1,
                Err(_) => 0,
            }
        })
        .sum()
}

/// The nearest folder that exists: the path itself, or the first ancestor that does.
fn nearest_existing(path: &Path) -> Option<PathBuf> {
    path.ancestors().find(|p| p.exists()).map(Path::to_path_buf)
}

/// The mount root of the volume a path is on, lower-cased, or `None` when it cannot be read.
fn volume_key(path: &Path) -> Option<String> {
    let probe = nearest_existing(path)?;
    crate::game_discovery::volume::get_volume_mount_root(&probe)
        .map(|root| fold_path_case(&root.to_string_lossy()))
}

/// Whether two paths are on the same volume. An unknown volume is treated as a different one, which
/// is the choice that always works (a per-run copy needs no rename across volumes).
pub fn same_volume(seams: &crate::test_seams::TestSeams, a: &Path, b: &Path) -> bool {
    if let Some(same) = seams.volume_seam().same_volume {
        return same;
    }
    match (volume_key(a), volume_key(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// The free bytes available to this user on the volume of `path`, or `None` when they cannot be read.
#[cfg(windows)]
pub fn available_bytes(seams: &crate::test_seams::TestSeams, path: &Path) -> Option<u64> {
    if let Some(free) = seams.volume_seam().free_bytes {
        return Some(free);
    }
    use std::os::windows::ffi::OsStrExt;
    let probe = nearest_existing(path)?;
    let wide: Vec<u16> = probe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_to_caller: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_to_caller,
            &mut total,
            &mut total_free,
        )
    };
    (ok != 0).then_some(free_to_caller)
}

#[cfg(not(windows))]
pub fn available_bytes(seams: &crate::test_seams::TestSeams, path: &Path) -> Option<u64> {
    seams.volume_seam().free_bytes.filter(|_| path.exists())
}

/// Bytes in words for a message: "12.4 GB", "830 MB", "512 bytes".
pub fn human_bytes(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.0} MB", b / MB)
    } else {
        format!("{bytes} bytes")
    }
}

/// Whether Steam's client is running. Steam updating the game during a swap is a warning, not a refusal.
pub fn steam_running() -> bool {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes();
    sys.processes()
        .values()
        .any(|process| process.name().eq_ignore_ascii_case("steam.exe"))
}

fn processes_list(procs: &[RunningGameProcess]) -> String {
    procs
        .iter()
        .take(5)
        .map(|p| format!("pid {} ({})", p.pid, p.exe.display()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The swap's location for one instance, from trusted inputs: the instance's pinned base manifest gives
/// the install folder (its source) and the deployments folder (beside the base's own folder).
pub fn swap_location(ctx: &Ctx, instance_id: &str) -> Result<SwapLocation, SwapError> {
    let manifest = crate::game_instance::get_manifest(ctx, instance_id).map_err(|e| {
        SwapError::Other(format!(
            "instance '{instance_id}' cannot be read ({e}), so its swap location is unknown"
        ))
    })?;
    let BaseReference::Pinned { id: base_id, .. } = manifest.base else {
        return Err(SwapError::Refused(format!(
            "instance '{instance_id}' runs from its install folder, so there is no copy of Data to swap."
        )));
    };
    let base_path = ctx.paths.base_manifest_path(&base_id);
    let text = std::fs::read_to_string(&base_path).map_err(|e| {
        SwapError::Other(format!(
            "base '{base_id}' of instance '{instance_id}' cannot be read ({e})"
        ))
    })?;
    let base: BaseManifest = serde_json::from_str(&text)
        .map_err(|e| SwapError::Other(format!("base manifest '{base_id}' is unreadable: {e}")))?;
    let bases_root = base
        .location
        .parent()
        .ok_or_else(|| SwapError::Other(format!("base '{base_id}' has no parent folder")))?;
    Ok(SwapLocation {
        install: base.source_location.clone(),
        swap_dir: bases_root
            .join("deployments")
            .join(instance_id)
            .join("swap"),
        base_id,
        store: base.runtime.store.as_str().to_string(),
    })
}

/// The space a copy needs, and the folder whose volume must hold it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceNeed {
    pub folder: PathBuf,
    pub bytes: u64,
}

/// Refuse a swap before anything is created or moved (MASTER_SPEC §26.9): the real `Data` is already a
/// link, is missing, or the aside name is taken; a program runs from the install folder; or the copy's
/// volume lacks the space for what must be copied. Nothing is changed in any case.
pub fn preflight(
    seams: &crate::test_seams::TestSeams,
    install_dir: &Path,
    real_data: &Path,
    aside: &Path,
    space: &SpaceNeed,
) -> Result<(), SwapError> {
    if is_reparse_point(real_data) {
        return Err(SwapError::Refused(format!(
            "the real Data folder {} is already {}, so it cannot be swapped. Nothing was changed.",
            real_data.display(),
            describe_folder(real_data)
        )));
    }
    if !real_data.is_dir() {
        return Err(SwapError::Refused(format!(
            "the real Data folder {} is missing, so there is nothing to swap. Nothing was changed.",
            real_data.display()
        )));
    }
    if std::fs::symlink_metadata(aside).is_ok() {
        return Err(SwapError::Refused(format!(
            "{} already exists, so the real Data folder cannot be moved aside there. Nothing was changed; move or remove it, then retry.",
            aside.display()
        )));
    }
    let procs = processes_running_from(install_dir);
    if !procs.is_empty() {
        return Err(SwapError::Refused(format!(
            "a program is running from the game's install folder ({}). Close the game, its launcher and Steam, then retry. Nothing was changed.",
            processes_list(&procs)
        )));
    }
    match available_bytes(seams, &space.folder) {
        None => Err(SwapError::Refused(format!(
            "Agora could not read the free space on {}, so it will not copy Data there. Nothing was changed.",
            space.folder.display()
        ))),
        Some(free) if free < space.bytes => Err(SwapError::Refused(format!(
            "the copy of Data needs {} on the volume of {}, but only {} is free. Nothing was changed. Free at least {} and retry.",
            human_bytes(space.bytes),
            space.folder.display(),
            human_bytes(free),
            human_bytes(space.bytes - free)
        ))),
        Some(_) => Ok(()),
    }
}

/// Steps 4 and 5 of a run: the real `Data` is renamed aside, and the copy is renamed into its place.
/// The caller has written the journal, and runs [`restore_and_discard`] if this fails part way.
pub fn engage(journal: &SwapJournal) -> Result<(), SwapError> {
    std::fs::rename(&journal.real_data, &journal.aside)?;
    std::fs::rename(&journal.copy_dir, &journal.real_data)?;
    Ok(())
}

/// Whether the folder at the real `Data` path is the copy this journal made (its marker matches).
pub fn copy_is_in_place(journal: &SwapJournal) -> bool {
    game_tool_copy::marker_matches(
        &journal.real_data,
        &journal.instance_id,
        journal.copy_kind,
        &journal.run,
    )
}

/// Steps 7 and 8 of a run: the copy goes back to where it came from, and the real `Data` comes back
/// from the aside. Never merges and never deletes. Nothing is changed when the folders are not what a
/// swap of this journal left.
pub fn disengage(journal: &SwapJournal) -> Result<(), SwapError> {
    if !copy_is_in_place(journal) {
        return Err(SwapError::Stuck(format!(
            "the real Data folder {} is {}, not the copy this run made, so Agora did not change it. Nothing was merged or deleted. Check it by hand, then delete the swap journal for {} ({}).",
            journal.real_data.display(),
            describe_folder(&journal.real_data),
            journal.game,
            journal.store
        )));
    }
    if std::fs::symlink_metadata(&journal.copy_dir).is_ok() {
        return Err(SwapError::Stuck(format!(
            "both the copy's home {} and the copy in place of Data exist, so Agora cannot move the copy home. Nothing was changed.",
            journal.copy_dir.display()
        )));
    }
    if !journal.aside.is_dir() {
        return Err(SwapError::Stuck(format!(
            "the original Data folder {} is missing, so the real Data cannot come back. The copy was left in place. Nothing was merged or deleted.",
            journal.aside.display()
        )));
    }
    std::fs::rename(&journal.real_data, &journal.copy_dir)?;
    std::fs::rename(&journal.aside, &journal.real_data)?;
    Ok(())
}

fn both_present(journal: &SwapJournal) -> String {
    format!(
        "both {} ({}) and {} ({}) exist, so Agora cannot tell which one is the game's Data folder. Nothing was changed and nothing was merged. {} is the Data folder as it was before the tool run; {} is what is there now. To fix it by hand: check both, move the one you do not want out of the way, rename {} to {}, then delete the swap journal for {} ({}).",
        journal.real_data.display(),
        describe_folder(&journal.real_data),
        journal.aside.display(),
        describe_folder(&journal.aside),
        journal.aside.display(),
        journal.real_data.display(),
        journal.aside.display(),
        journal.real_data.display(),
        journal.game,
        journal.store,
    )
}

/// Put the real `Data` back, whatever state a swap was left in, and discard the copy's writes. The
/// states are the ones a crash can leave (MASTER_SPEC §26.9, decision 5):
/// - the real `Data` is in place and nothing was renamed aside: the copy is discarded;
/// - the copy is in place of `Data` (its marker matches): it is moved home, then the aside comes back,
///   then the copy is discarded;
/// - the aside holds the real `Data` and nothing is in place: the aside comes back, then the copy is
///   discarded.
///
/// Anything else is `Stuck`: nothing is merged, overwritten, or deleted. Does not remove the journal.
pub fn restore_and_discard(journal: &SwapJournal) -> Result<(), SwapError> {
    let real = &journal.real_data;
    let aside = &journal.aside;
    if is_reparse_point(real) {
        return Err(SwapError::Stuck(format!(
            "the real Data folder {} is {}. A swap now makes a copy, not a link, so Agora did not change it. Check it by hand, then delete the swap journal for {} ({}).",
            real.display(),
            describe_folder(real),
            journal.game,
            journal.store
        )));
    }
    // A folder at the copy's home that is not the copy the journal made is refused before anything moves.
    if std::fs::symlink_metadata(&journal.copy_dir).is_ok()
        && !game_tool_copy::marker_matches(
            &journal.copy_dir,
            &journal.instance_id,
            journal.copy_kind,
            &journal.run,
        )
    {
        return Err(SwapError::Stuck(format!(
            "{} is not Agora's copy of Data for instance {} (its marker does not match the swap journal). Nothing was moved or deleted. Check it by hand, then delete the swap journal for {} ({}).",
            journal.copy_dir.display(),
            journal.instance_id,
            journal.game,
            journal.store
        )));
    }
    if real.is_dir() && !copy_is_in_place(journal) {
        if aside.exists() {
            return Err(SwapError::Stuck(both_present(journal)));
        }
        return game_tool_copy::discard_copy(journal);
    }
    if copy_is_in_place(journal) {
        if !aside.exists() {
            return Err(SwapError::Stuck(format!(
                "the copy is in place of the real Data folder {}, but the original {} is missing. Nothing was changed or deleted. Check both by hand, then delete the swap journal for {} ({}).",
                real.display(),
                aside.display(),
                journal.game,
                journal.store
            )));
        }
        if std::fs::symlink_metadata(&journal.copy_dir).is_ok() {
            return Err(SwapError::Stuck(format!(
                "both the copy's home {} and the copy in place of Data exist. Nothing was changed or deleted.",
                journal.copy_dir.display()
            )));
        }
        std::fs::rename(real, &journal.copy_dir)?;
    } else if real.exists() {
        return Err(SwapError::Stuck(format!(
            "the real Data path {} is {}, which Agora does not recognise. Nothing was changed. Check it by hand.",
            real.display(),
            describe_folder(real)
        )));
    }
    if !aside.exists() {
        return Err(SwapError::Stuck(format!(
            "neither the real Data folder {} nor {} exists. Agora did not create or change anything. Check the install folder by hand, then delete the swap journal for {} ({}).",
            real.display(),
            aside.display(),
            journal.game,
            journal.store
        )));
    }
    std::fs::rename(aside, real)?;
    game_tool_copy::discard_copy(journal)
}

/// Whether the journal's paths are the shape a swap of its instance makes, checked against the
/// instance's trusted location. A journal naming anything else is not acted on.
pub fn check_journal_shape(journal: &SwapJournal, loc: &SwapLocation) -> Result<(), String> {
    let run_ok = !journal.run.is_empty()
        && journal
            .run
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !run_ok {
        return Err(format!(
            "its run id '{}' is not one Agora writes",
            journal.run
        ));
    }
    if !agora_game_api::same_spelling(&journal.install_dir, &loc.install) {
        return Err("its install folder is not the instance's install folder".into());
    }
    if !agora_game_api::same_spelling(&journal.real_data, &loc.install.join("Data")) {
        return Err("its Data folder is not the install folder's Data".into());
    }
    if !agora_game_api::same_spelling(
        &journal.aside,
        &loc.install.join(format!("{ASIDE_PREFIX}{}", journal.run)),
    ) {
        return Err("its aside folder is not Data's sibling named for this run".into());
    }
    if !agora_game_api::same_spelling(&journal.swap_dir, &loc.swap_dir) {
        return Err("its swap folder is not the instance's swap folder".into());
    }
    let expected = game_tool_copy::copy_dir_for(journal.copy_kind, loc, &journal.run);
    if !agora_game_api::same_spelling(&journal.copy_dir, &expected) {
        return Err(format!(
            "its copy folder is not where a {} copy goes",
            journal.copy_kind.as_str()
        ));
    }
    Ok(())
}

/// Recovery for one game and store, under the caller's user-files lock: a journal whose run is not
/// alive is put back. Returns the journal that was put back, if there was one.
pub fn recover_store_unlocked(
    ctx: &Ctx,
    lock: &crate::lock_manager::LockGuard,
    game: &GameId,
    store: &StoreId,
) -> Result<Option<SwapJournal>, SwapError> {
    let path = journal_path(ctx, game.as_str(), store.as_str());
    if !may_exist(&path) {
        return Ok(None);
    }
    let journal = read_journal(&path)?;
    // The one recovery decision (§32.11): the journal is a tool swap's, written under this lock,
    // and its writer is gone (or is this process, whose run released the lock it holds now).
    let resource = crate::lock_manager::LockResource::GameUserFiles(game.clone(), store.clone());
    let self_writer = journal.envelope.writer.as_ref().and_then(|writer| {
        (writer.pid == std::process::id()
            && crate::process_identity::capture_self().as_ref() == Some(writer))
        .then(|| journal.envelope.operation_id.clone())
    });
    let capability = match crate::recovery::decide_holding_reading::<SwapState>(
        lock,
        &resource,
        Some(&path),
        || crate::recovery::read(&path),
        &crate::recovery::NoContentProof,
        &crate::process_identity::OsProcesses,
        self_writer.as_deref(),
    ) {
        crate::recovery::Decision::Nothing => return Ok(None),
        crate::recovery::Decision::Busy(why) => {
            return Err(SwapError::Refused(format!(
                "the tool swap for instance {} may still be going: {why}",
                journal.instance_id
            )))
        }
        crate::recovery::Decision::NeedsHand(why) => {
            return Err(SwapError::Stuck(format!(
                "the swap journal {} for instance {} needs a hand: {why}",
                path.display(),
                journal.instance_id
            )))
        }
        crate::recovery::Decision::Act(capability) => capability,
    };
    let loc = swap_location(ctx, &journal.instance_id).map_err(|e| {
        SwapError::Stuck(format!(
            "the swap journal {} names instance {}, whose location Agora cannot read ({e}). Nothing was changed.",
            path.display(),
            journal.instance_id
        ))
    })?;
    if let Err(why) = check_journal_shape(&journal, &loc) {
        return Err(SwapError::Stuck(format!(
            "the swap journal {} does not describe a swap Agora makes ({why}), so Agora will not act on it. Nothing was changed. Check the install's Data folder and any Data.agora-aside-* or Data.agora-copy-* folder next to it by hand, then delete the journal.",
            path.display()
        )));
    }
    let procs = processes_running_from(&journal.install_dir);
    if !procs.is_empty() {
        return Err(SwapError::Refused(format!(
            "a tool run for instance {} is still going ({}). Let it finish or close it, then retry. Nothing was changed.",
            journal.instance_id,
            processes_list(&procs)
        )));
    }
    if let Some(process) = recorded_process_running(&journal) {
        return Err(SwapError::Refused(format!(
            "a tool run for instance {} is still going (pid {}{}). Let it finish or close it, then retry. Nothing was changed.",
            journal.instance_id,
            process.pid,
            process
                .expected_exe
                .as_ref()
                .map(|exe| format!(" ({exe})"))
                .unwrap_or_default()
        )));
    }
    // The journal says a tool was spawning and no recorded process is provably dead: the writer
    // may have died between the spawn and recording the process, so a tool may be running that
    // no record can prove dead. That is a needs-a-hand case, never an automatic restore.
    if journal.spawning()
        && !journal.processes.iter().any(|process| {
            crate::process_identity::check(process) == crate::process_identity::ProcessCheck::Gone
        })
    {
        return Err(SwapError::Stuck(format!(
            "the swap journal {} says a tool was spawning for instance {} and records no provably \
             dead process, so Agora cannot tell whether a tool is still running. Nothing was \
             changed. If no tool of that instance is running, check {} and {} by hand, put the \
             real Data folder back, then delete the journal.",
            path.display(),
            journal.instance_id,
            journal.real_data.display(),
            journal.aside.display()
        )));
    }
    restore_and_discard(&journal)?;
    // The journal and the operation's markers go together, durably.
    capability.finish()?;
    Ok(Some(journal))
}

/// Whether a process the swap recorded may still be running. An external tool runs from outside
/// the install folder, so the install-folder scan alone would miss it. A process whose liveness
/// cannot be checked counts: refusing a restore is recoverable, restoring under a live tool is not.
pub(crate) fn recorded_process_running(
    journal: &SwapJournal,
) -> Option<&crate::process_identity::ProcessIdentity> {
    journal.processes.iter().find(|process| {
        !matches!(
            crate::process_identity::check(process),
            crate::process_identity::ProcessCheck::Gone
        ) || process
            .job
            .as_deref()
            .is_some_and(|job| crate::process_job::active(job) > 0)
    })
}

/// How long a recovery pass waits for the game's user-files lock before giving up on a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockWait {
    /// The explicit `tools-swap restore` command waits for a live operation to let go.
    Wait,
    /// The startup pass never waits: another Agora process may hold the lock for a live swap, and
    /// that swap must not be recovered underneath it, so the journal is left alone and reported.
    NoWait,
}

/// One store's outcome in a recovery pass.
enum StoreOutcome {
    /// The interrupted swap was put back.
    Restored(Box<SwapJournal>),
    /// The journal was left alone because another Agora process holds its lock.
    LeftAlone(String),
    /// The journal could not be recovered; the original error keeps its variant (`Refused` for a
    /// live run, `Stuck` for a needs-a-hand case).
    Failed(SwapError),
}

/// The per-store check, under the caller's rules for waiting on the lock. Each store's outcome is
/// reported on its own line; nothing is raised.
fn recover_game_locked(
    ctx: &Ctx,
    definition: &GameDefinition,
    wait: LockWait,
) -> Vec<StoreOutcome> {
    let mut out = Vec::new();
    for entry in &definition.stores {
        let store = entry.store.as_str();
        if !may_exist(&journal_path(ctx, definition.id.as_str(), store)) {
            continue;
        }
        let resource = LockResource::GameUserFiles(definition.id.clone(), entry.store.clone());
        let lock = match wait {
            LockWait::Wait => ctx.lock_manager.acquire(resource, "tool-swap-recover"),
            LockWait::NoWait => ctx.lock_manager.acquire_with_timeout(
                resource,
                "tool-swap-recover",
                std::time::Duration::ZERO,
                None,
            ),
        };
        let _lock = match lock {
            Ok(lock) => lock,
            Err(error) => {
                out.push(match wait {
                    LockWait::Wait => StoreOutcome::Failed(SwapError::Lock(error)),
                    LockWait::NoWait => StoreOutcome::LeftAlone(format!(
                        "the swap journal for {}/{store} was left alone: another Agora \
                         holds its lock right now ({error}). Nothing was changed.",
                        definition.id
                    )),
                });
                continue;
            }
        };
        match recover_store_unlocked(ctx, &_lock, &definition.id, &entry.store) {
            Ok(Some(journal)) => out.push(StoreOutcome::Restored(Box::new(journal))),
            Ok(None) => {}
            Err(e) => out.push(StoreOutcome::Failed(e)),
        }
    }
    out
}

/// The per-game check: for each store of the game with a journal, take the game's user-files lock
/// and put back an interrupted swap. One file existence test per store when nothing is pending.
pub fn recover_game(ctx: &Ctx, definition: &GameDefinition) -> Result<Vec<SwapJournal>, SwapError> {
    let mut restored = Vec::new();
    for outcome in recover_game_locked(ctx, definition, LockWait::Wait) {
        match outcome {
            StoreOutcome::Restored(journal) => restored.push(*journal),
            StoreOutcome::LeftAlone(message) => return Err(SwapError::Stuck(message)),
            StoreOutcome::Failed(e) => return Err(e),
        }
    }
    Ok(restored)
}

/// The explicit check: recover every game the registry knows, waiting for a live operation to let
/// go of a store's lock. Each result is reported, never raised.
pub fn recover_all(ctx: &Ctx) -> Vec<Recovery> {
    recover_all_with(ctx, LockWait::Wait)
}

/// The startup check: the same pass, but never waiting on a lock. A journal whose lock another
/// Agora process holds belongs to a live operation and is left alone and reported, not recovered
/// underneath it. Each result is reported, never raised.
pub fn recover_all_nowait(ctx: &Ctx) -> Vec<Recovery> {
    recover_all_with(ctx, LockWait::NoWait)
}

fn recover_all_with(ctx: &Ctx, wait: LockWait) -> Vec<Recovery> {
    let mut out = Vec::new();
    for definition in ctx.games.games() {
        for outcome in recover_game_locked(ctx, definition, wait) {
            out.push(match outcome {
                StoreOutcome::Restored(journal) => Recovery::Restored(journal),
                StoreOutcome::LeftAlone(message) => Recovery::Stuck(message),
                StoreOutcome::Failed(e) => Recovery::Stuck(e.to_string()),
            });
        }
    }
    out
}

/// Every journal the registry's games and stores have, for `games tools-swap status`.
pub fn pending(ctx: &Ctx) -> Vec<PendingSwap> {
    let mut out = Vec::new();
    for definition in ctx.games.games() {
        for entry in &definition.stores {
            let store = entry.store.as_str();
            let path = journal_path(ctx, definition.id.as_str(), store);
            if !may_exist(&path) {
                continue;
            }
            match read_journal(&path) {
                Ok(journal) => {
                    let running = !processes_running_from(&journal.install_dir).is_empty()
                        || recorded_process_running(&journal).is_some();
                    out.push(PendingSwap {
                        game: definition.id.to_string(),
                        store: store.to_string(),
                        path,
                        journal: Some(journal),
                        read_error: None,
                        running,
                    });
                }
                Err(e) => out.push(PendingSwap {
                    game: definition.id.to_string(),
                    store: store.to_string(),
                    path,
                    journal: None,
                    read_error: Some(e.to_string()),
                    running: false,
                }),
            }
        }
    }
    out
}

/// The `LockResource` a swap of an instance holds for its own changes, for callers outside a run.
pub(crate) fn instance_lock(instance_id: &str) -> LockResource {
    LockResource::Instance(instance_id.to_string())
}

/// Whether something may be at `path`: anything but "the OS said not found" (§32.13). A path that
/// cannot be examined goes on to the read, which reports it, instead of being skipped as absent.
fn may_exist(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn paths_compare_without_case_or_the_extended_prefix() {
        assert!(agora_game_api::same_spelling(
            Path::new(r"\\?\C:\Games\Data\"),
            Path::new(r"c:/games/data")
        ));
        assert!(!agora_game_api::same_spelling(
            Path::new(r"C:\Games\Data"),
            Path::new(r"C:\Games\Data2")
        ));
    }

    #[test]
    fn human_bytes_says_gb_mb_or_bytes() {
        assert_eq!(human_bytes(512), "512 bytes");
        assert_eq!(human_bytes(3 * 1024 * 1024), "3 MB");
        assert_eq!(
            human_bytes(5 * 1024 * 1024 * 1024 + 512 * 1024 * 1024),
            "5.5 GB"
        );
    }
}
