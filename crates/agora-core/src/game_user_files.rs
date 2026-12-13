//! Per-user game files managed by journaled swap (MASTER_SPEC §26.5).
//!
//! Skyrim and Creation Engine games keep plugin lists and configuration INIs
//! in the user's profile (`LocalAppData`, `Documents`), one copy per store,
//! shared by every instance of that game.
//!
//! Each instance needs its own copies, swapped in for the launch session and
//! put back afterwards, without losing user files.
//!
//! All session state is journaled on disk at `<data>/user-files/<game>_<store>/journal.json`
//! so interruptions, crashes, or ungraceful terminations can be safely recovered.

use std::path::{Path, PathBuf};

use agora_game_api::{
    fold_path_case, probe, GameDefinition, GameId, GamePath, Probe, RelPath, StoreId,
    UserDataLocation, UserFileMapping, UserFileStrategy,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ctx::Ctx;
use crate::lock_manager::LockResource;
use crate::process_identity::{self, ProcessIdentity};

pub mod watcher;

/// Stable code for a both-changed conflict. The desktop's restore command gives an explicit
/// override only for this failure, matched by code rather than by message text.
pub const ERR_USER_FILES_CONFLICT: &str = "ERR_USER_FILES_CONFLICT";

// ---------------------------------------------------------------------------
// Error types
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum UserFilesError {
    #[error("{0}")]
    SessionRunning(String),
    #[error("cannot restore while session is running: instance '{instance}' is active")]
    CannotRestoreRunning { instance: String },
    #[error("no session found for game '{game}' ({store})")]
    NoSession { game: GameId, store: StoreId },
    #[error("user data location '{0:?}' could not be resolved")]
    UserDataNotFound(UserDataLocation),
    #[error(
        "the backup '{path}' of the user file '{real_path}' does not match the recorded original: expected {expected}, got {actual}"
    )]
    HashMismatch {
        path: PathBuf,
        real_path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("lock error: {0}")]
    Lock(#[from] crate::error::LauncherError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A file needed by restore could not be read. Absence is handled separately; a read error
    /// is "can't tell", so recovery keeps every copy. The Io source keeps a Windows sharing
    /// violation retryable by `retry_while_running`.
    #[error("the {what} '{path}' could not be read ({source}); Agora did not overwrite it and changed nothing. Check the file by hand")]
    Read {
        what: String,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot write '{path}': {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// Both the real file and the instance copy changed since the swap. Only an explicit
    /// override may proceed; `ERR_USER_FILES_CONFLICT` is how a caller recognises it.
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Other(String),
}

// ---------------------------------------------------------------------------
// Data structures
// ---------------------------------------------------------------------------

/// Where a user-files session had got to, the session journal's state on the envelope
/// (MASTER_SPEC §32.11). Each file's own write-ahead progress stays in [`FileState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionState {
    /// The swap is under way, under the user-files lock: files are being backed up and swapped.
    SwappingIn,
    /// Every file is swapped in and the swap released the lock. The session now lasts as long as
    /// its game, which the payload records (processes, the starting launcher, the spawning mark,
    /// the folder it runs from).
    Swapped,
    /// The files are being put back, under the user-files lock.
    Restoring,
}

impl crate::recovery::JournalState for SessionState {
    const KIND: crate::recovery::OperationKind = crate::recovery::OperationKind::UserFiles;

    /// A swapped session is handed over: the writer (usually the desktop, open for hours) released
    /// the lock when the swap ended, so whether the session is over is the session's own liveness
    /// rules' question ([`is_session_running`] and the needs-a-hand checks), not the writer's.
    fn writer_holds_lock(&self) -> bool {
        !matches!(self, SessionState::Swapped)
    }
}

/// A new session journal's envelope, in `state`, under the game and store's user-files lock.
pub fn new_envelope(
    game: &GameId,
    store: &StoreId,
    state: SessionState,
) -> Result<crate::recovery::Envelope<SessionState>, UserFilesError> {
    Ok(crate::recovery::Envelope::new(
        &LockResource::GameUserFiles(game.clone(), store.clone()),
        state,
        Vec::new(),
    )?)
}

/// The record of a user file session on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Journal {
    /// The envelope every crash journal shares: operation id, kind, the lock, the writer, the state.
    #[serde(flatten)]
    pub envelope: crate::recovery::Envelope<SessionState>,
    pub game: GameId,
    pub store: StoreId,
    pub instance_id: String,
    pub created_at: String,
    pub running_from: PathBuf,
    pub processes: Vec<ProcessIdentity>,
    /// Unix process groups led by tools this session started (`LaunchedGame.own_group`), recorded
    /// at spawn so recovery can still check whether any member survives after an Agora restart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub process_groups: Vec<u32>,
    /// The Agora process that swapped these files in and has not yet recorded the game's process.
    /// While it is alive the session counts as running: a launch between the swap and the spawn is
    /// still a launch. A crash leaves a dead identity, so recovery is not blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starting_launcher: Option<ProcessIdentity>,
    /// Identifies the launch that swapped these files in. The desktop is one process for every
    /// launch, so the process that made the swap is not enough: only the launch whose id matches
    /// may give up its own start (for example when its spawn fails).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_id: Option<String>,
    /// Written before a tool is spawned for this session (a payload flag, not a state: a session
    /// spawns its tools while it is [`SessionState::Swapped`]). While this is set and no recorded
    /// process is provably dead, automatic recovery cannot tell whether a tool is running — the
    /// writer may have died between the spawn and recording it — so the session needs a hand,
    /// never an automatic restore. Cleared when the spawned process is recorded.
    #[serde(default)]
    pub spawning: bool,
    pub files: Vec<JournaledFile>,
}

/// How far the write-ahead record of one file has got. A stop leaves the last state written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileState {
    /// The player's file is hashed and recorded; no backup is complete yet.
    BackingUp,
    /// A verified backup exists; the real file is untouched.
    BackedUp,
    /// The instance's file has been (or is about to be) written over the real file.
    Swapped,
}

/// The state a journal entry records. Old journals have no `state`; their `swapped` flag and
/// recorded hashes say how far they got.
fn file_state(file: &JournaledFile) -> FileState {
    match file.state {
        Some(state) => state,
        None if file.swapped => FileState::Swapped,
        None if file.backup_path.is_some() || file.original_sha256.is_some() => FileState::BackedUp,
        None => FileState::BackingUp,
    }
}

/// A specific file tracked in the session journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournaledFile {
    pub real_path: PathBuf,
    pub instance_path: RelPath,
    pub instance_copy_path: PathBuf,
    pub existed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_sha256: Option<String>,
    pub written_sha256: String,
    #[serde(default)]
    pub swapped: bool,
    /// The write-ahead state, when this journal was written by the hash-first protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<FileState>,
    /// Set once this entry's original is back on disk, so a re-run of an interrupted restore does
    /// not put the user's file over the session's saved copy again.
    #[serde(default)]
    pub restored: bool,
    /// Where `real_path` resolved to when the swap read it — the whole link chain and every
    /// ancestor directory resolved (the canonical path); `None` when it did not resolve (a
    /// legacy journal, or a dangling link). A restore never writes through a path that no
    /// longer resolves there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub real_resolved_path: Option<PathBuf>,
    /// Whether Agora created the real file during this session (only set after writing to an
    /// originally-absent path succeeded).
    #[serde(default)]
    pub created: bool,
    /// Identity of the real file Agora created when `!existed`, recorded only after creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_identity: Option<crate::game_base::FileIdentity>,
    /// Identity of the backup file at `backup_path`, recorded when the backup was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_identity: Option<crate::game_base::FileIdentity>,
    /// Temp backup file created before renaming to `backup_path`, with its identity, so crash
    /// cleanup removes only a temp backup this session created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_backup_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_backup_identity: Option<crate::game_base::FileIdentity>,
}

/// Status of an active or recoverable user-file session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStatus {
    pub instance: String,
    pub running: bool,
    pub files: Vec<JournaledFile>,
}

/// Status of a file restored from a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoredFile {
    pub real_path: PathBuf,
    pub instance_path: RelPath,
    pub changed: bool,
    pub original_sha256: Option<String>,
    pub final_sha256: Option<String>,
}

/// Summary report after restoring a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreReport {
    pub game: GameId,
    pub store: StoreId,
    pub instance_id: String,
    pub files: Vec<RestoredFile>,
    /// What the restore left in place on purpose, one line each: a file it cannot prove Agora
    /// made, or a backup (and so the journal) it could not remove. Empty when nothing was left.
    #[serde(default)]
    pub kept: Vec<String>,
}

impl RestoreReport {
    pub fn changed_files(&self) -> Vec<&RestoredFile> {
        self.files.iter().filter(|f| f.changed).collect()
    }
}

/// Outcome of a swap-in operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapOutcome {
    pub swapped_files: usize,
    /// The launch that swapped the files in. Its own spawn failure may clear its start with this;
    /// any other restore must wait for the launch to finish.
    pub launch_id: String,
}

/// Swap for a direct launch and start one watcher for the journal this call created.
/// The Steam wrapper uses `swap_in` and restores when its own wait ends.
pub fn swap_in_for_launch(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    store: &StoreId,
    running_from: &Path,
) -> Result<(SwapOutcome, Option<String>), UserFilesError> {
    let swapped = swap_in(ctx, instance_id, definition, store, running_from)?;
    if swapped.swapped_files == 0 {
        return Ok((swapped, None));
    }
    let session = watcher::Session {
        game: definition.id.clone(),
        store: store.clone(),
        instance_id: instance_id.to_owned(),
        launch_id: swapped.launch_id.clone(),
    };
    let started = match &ctx.user_files_watcher {
        Some(start) => start(&ctx.paths, &session),
        None => Err(std::io::Error::other(
            "no user-files watcher executable configured",
        )),
    };
    let notice = started.err().map(|error| {
        let line = format!("Could not start the user-files watcher: {error}");
        if let Err(error) = crate::game_instance::append_launch_log(ctx, instance_id, &line) {
            eprintln!("{line}. Could not write the launch log: {error}");
        }
        "Agora could not start watching for the game to close. If you close Agora first, your files will be put back the next time Agora runs.".to_owned()
    });
    Ok((swapped, notice))
}

// ---------------------------------------------------------------------------
// UserData resolution
// ---------------------------------------------------------------------------

/// Resolving `UserData` goes through this single function core owns.
/// An environment variable `AGORA_TEST_USER_DATA_ROOT=<dir>` redirects
/// Documents, LocalAppData, RoamingAppData and Home for hermetic tests.
pub fn user_data_root(location: &UserDataLocation) -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("AGORA_TEST_USER_DATA_ROOT") {
        if !dir.is_empty() {
            let base = PathBuf::from(dir);
            return Some(match location {
                UserDataLocation::Documents => base.join("documents"),
                UserDataLocation::LocalAppData => base.join("local"),
                UserDataLocation::RoamingAppData => base.join("roaming"),
                UserDataLocation::Home => base.join("home"),
            });
        }
    }
    match location {
        UserDataLocation::Documents => dirs::document_dir(),
        UserDataLocation::RoamingAppData => dirs::data_dir(),
        UserDataLocation::LocalAppData => dirs::data_local_dir(),
        UserDataLocation::Home => dirs::home_dir(),
    }
}

/// Resolve a relative path component-by-component, matching case-insensitively
/// when an entry already exists on disk (e.g. matching `plugins.txt` to `Plugins.txt`).
pub fn resolve_rel_case_insensitive(base: &Path, rel: &str) -> PathBuf {
    let mut current = base.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() {
            continue;
        }
        let mut matched = false;
        if let Ok(entries) = std::fs::read_dir(&current) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if fold_path_case(&name.to_string_lossy()) == fold_path_case(part) {
                    current.push(name);
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            current.push(part);
        }
    }
    current
}

/// Compare two paths component-by-component case-insensitively. This is for checking a trusted
/// journal's spelling, never for choosing a write target. Non-UTF-8 components are equal only when
/// their native bytes match: lossy conversion would collapse distinct names into one.
pub fn paths_eq_case_insensitive(a: &Path, b: &Path) -> bool {
    let mut ac = a.components();
    let mut bc = b.components();
    loop {
        match (ac.next(), bc.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) => {
                let (x, y) = (x.as_os_str(), y.as_os_str());
                let equal = if x == y {
                    true
                } else {
                    match (x.to_str(), y.to_str()) {
                        (Some(x), Some(y)) => fold_path_case(x) == fold_path_case(y),
                        _ => false,
                    }
                };
                if !equal {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// Compare two already-resolved paths exactly, losslessly. `canonicalize` returns the real casing
/// on Windows, so a case-only difference between two canonical paths is a real change of target.
/// Components are compared as native `OsStr` bytes/wide characters — never through a lossy string
/// conversion, which could make two distinct non-UTF-8 targets compare equal.
pub fn paths_eq_exact(a: &Path, b: &Path) -> bool {
    let mut ac = a.components();
    let mut bc = b.components();
    loop {
        match (ac.next(), bc.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) => {
                if !component_eq_lossless(x.as_os_str(), y.as_os_str()) {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// Windows canonicalize returns a verbatim `\\?\` prefix; a path carried forward from a journal
/// that could not resolve its parent does not. Strip that prefix natively, then compare the raw
/// bytes/wide characters so no information is lost.
fn component_eq_lossless(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        a.as_bytes() == b.as_bytes()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        fn strip_verbatim(s: &std::ffi::OsStr) -> Vec<u16> {
            let wide: Vec<u16> = s.encode_wide().collect();
            const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
            if wide.starts_with(&VERBATIM) {
                wide[4..].to_vec()
            } else {
                wide
            }
        }
        strip_verbatim(a) == strip_verbatim(b)
    }
}

/// The Windows user folder a `UserDataLocation` names, inside a Proton prefix. Proton's default
/// user is `steamuser`; a prefix that names another single user folder uses that one instead.
pub fn user_data_root_in_prefix(prefix: &Path, location: &UserDataLocation) -> PathBuf {
    let users = prefix.join("drive_c").join("users");
    let user = if users.join("steamuser").is_dir() {
        users.join("steamuser")
    } else {
        std::fs::read_dir(&users)
            .ok()
            .and_then(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .find(|path| path.is_dir() && !path.ends_with("Public"))
            })
            .unwrap_or_else(|| users.join("steamuser"))
    };
    match location {
        UserDataLocation::Documents => user.join("Documents"),
        UserDataLocation::RoamingAppData => user.join("AppData").join("Roaming"),
        UserDataLocation::LocalAppData => user.join("AppData").join("Local"),
        UserDataLocation::Home => user,
    }
}

/// Resolve a `GamePath` targeting `UserData` to its absolute host path. A Proton prefix, when
/// given, replaces the Linux home folders with the prefix's Windows ones.
pub fn resolve_user_file_source_in(
    prefix: Option<&Path>,
    source: &GamePath,
) -> Result<PathBuf, UserFilesError> {
    match source {
        GamePath::UserData { location, path } => {
            let base = match prefix {
                Some(prefix) => Some(user_data_root_in_prefix(prefix, location)),
                None => user_data_root(location),
            };
            let Some(base) = base else {
                return Err(UserFilesError::UserDataNotFound(location.clone()));
            };
            let rel = path.as_str();
            if rel.is_empty() {
                Ok(base)
            } else {
                Ok(resolve_rel_case_insensitive(&base, rel))
            }
        }
        other => Err(UserFilesError::Other(format!(
            "unsupported user file source root: {other:?}"
        ))),
    }
}

/// Resolve a `GamePath` targeting `UserData` to its absolute host path.
pub fn resolve_user_file_source(source: &GamePath) -> Result<PathBuf, UserFilesError> {
    resolve_user_file_source_in(None, source)
}

/// A definition's path with its own casing, with no case-insensitive lookup. This is only a
/// consistency check against the journal at restore time — recovery never writes to a path found
/// by searching for a case-folded sibling.
fn exact_source_path(prefix: Option<&Path>, source: &GamePath) -> Result<PathBuf, UserFilesError> {
    match source {
        GamePath::UserData { location, path } => {
            let base = match prefix {
                Some(prefix) => user_data_root_in_prefix(prefix, location),
                None => user_data_root(location)
                    .ok_or_else(|| UserFilesError::UserDataNotFound(location.clone()))?,
            };
            Ok(if path.as_str().is_empty() {
                base
            } else {
                base.join(path.as_str())
            })
        }
        other => Err(UserFilesError::Other(format!(
            "unsupported user file source root: {other:?}"
        ))),
    }
}

/// A file's presence: only `NotFound` means absent, every other metadata error is "can't tell".
fn file_presence(path: &Path, what: &str) -> Result<bool, UserFilesError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(UserFilesError::Read {
            what: format!("metadata for {what}"),
            path: path.to_path_buf(),
            source: error,
        }),
    }
}

/// Resolve ONE destination exactly: the canonical path when it exists, otherwise its exact final
/// name appended to the deepest ancestor that resolves. Walking up checks EVERY ancestor on the
/// way: a dangling link or a non-directory anywhere above the destination is "can't tell", never a
/// path rebuilt from unresolved ancestor names. A genuinely missing folder is fine for a file that
/// never existed, because no bytes are written there.
pub(crate) fn resolved_destination(path: &Path, what: &str) -> Result<PathBuf, UserFilesError> {
    match std::fs::canonicalize(path) {
        Ok(canonical) => Ok(canonical),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let cant_tell = |at: &Path, reason: &str| {
                UserFilesError::Other(format!(
                    "the ancestor '{}' of {what} '{}' could not be resolved ({reason}); Agora \
                     cannot tell where to write and changed nothing. Check the folder by hand, \
                     then put the files back.",
                    at.display(),
                    path.display()
                ))
            };
            let name = path.file_name().ok_or_else(|| {
                UserFilesError::Other(format!("{what} '{}' has no file name", path.display()))
            })?;
            let mut suffix: Vec<std::ffi::OsString> = vec![name.to_os_string()];
            let mut cursor = path.parent().ok_or_else(|| {
                UserFilesError::Other(format!("{what} '{}' has no parent folder", path.display()))
            })?;
            let base = loop {
                let resolved = match std::fs::canonicalize(cursor) {
                    Ok(path) => Some(path),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        return Err(UserFilesError::Read {
                            what: what.to_string(),
                            path: cursor.to_path_buf(),
                            source: error,
                        })
                    }
                };
                // Metadata does not follow links, so it distinguishes a real folder from a link
                // (including one whose target is gone) and from a file sitting in the path.
                match std::fs::symlink_metadata(cursor) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if resolved.as_ref().is_some_and(|path| path.is_dir()) {
                            break resolved.expect("checked above");
                        }
                        return Err(cant_tell(cursor, "it is a dangling link"));
                    }
                    Ok(meta) if !meta.is_dir() => {
                        return Err(cant_tell(cursor, "it is not a folder"));
                    }
                    Ok(_) => match resolved {
                        Some(path) => break path,
                        None => return Err(cant_tell(cursor, "it could not be resolved")),
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // Genuinely absent folder: keep walking up. Only a file that never
                        // existed ends here, so no bytes will be written under it.
                        if let Some(path) = resolved {
                            break path;
                        }
                    }
                    Err(error) => return Err(cant_tell(cursor, &error.to_string())),
                }
                suffix.push(
                    cursor
                        .file_name()
                        .ok_or_else(|| {
                            UserFilesError::Other(format!(
                                "the ancestor '{}' has no name",
                                cursor.display()
                            ))
                        })?
                        .to_os_string(),
                );
                cursor = cursor.parent().ok_or_else(|| {
                    UserFilesError::Other(format!(
                        "no ancestor of {what} '{}' resolves",
                        path.display()
                    ))
                })?;
            };
            let mut out = base;
            for component in suffix.iter().rev() {
                out.push(component);
            }
            Ok(out)
        }
        Err(error) => Err(UserFilesError::Read {
            what: what.to_string(),
            path: path.to_path_buf(),
            source: error,
        }),
    }
}

/// The single destination set recovery validates and writes. Every field is derived once here;
/// neither preflight nor writeback re-derives a path or looks one up case-insensitively.
struct RestoreDestination {
    /// The journal's exact real path — the one file that is checked and written.
    real: PathBuf,
    /// Where that exact path resolves now (or will resolve once it exists).
    real_resolved: PathBuf,
    instance_copy: PathBuf,
    backup: PathBuf,
}

fn restore_destination(
    file: &JournaledFile,
    mapping: &UserFileMapping,
    prefix: Option<&Path>,
    instance_dir: &Path,
    backup_dir: &Path,
    index: usize,
) -> Result<RestoreDestination, UserFilesError> {
    let expected = exact_source_path(prefix, &mapping.source)?;
    if !paths_eq_case_insensitive(&file.real_path, &expected) {
        return Err(UserFilesError::Other(format!(
            "journal entry real_path '{:?}' differs from derived real_path '{:?}'",
            file.real_path, expected
        )));
    }
    let instance_copy = instance_dir.join(mapping.instance_path.as_str());
    let backup = backup_dir.join(index.to_string());
    // These two only need their parent to resolve when they are actually present; the caller
    // checks presence with file_presence first so an absent backup directory stays harmless.
    let real_resolved = resolved_destination(&file.real_path, "the user file")?;
    Ok(RestoreDestination {
        real: file.real_path.clone(),
        real_resolved,
        instance_copy,
        backup,
    })
}

fn hash_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Where `path` resolves, or will resolve once it exists: the path itself when it resolves now,
/// otherwise the deepest ancestor that exists and resolves, plus the remaining components (the
/// file — or a folder on its way — does not exist yet at swap time; a redirected ancestor changes
/// this answer either way).
fn resolved_path_for(path: &Path) -> Option<PathBuf> {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return Some(resolved);
    }
    let mut suffix: Vec<std::ffi::OsString> = vec![path.file_name()?.to_os_string()];
    let mut dir = path.parent()?;
    loop {
        if let Ok(resolved) = std::fs::canonicalize(dir) {
            let mut out = resolved;
            for component in suffix.iter().rev() {
                out.push(component);
            }
            return Some(out);
        }
        suffix.push(dir.file_name()?.to_os_string());
        dir = dir.parent()?;
    }
}

/// Whether two paths are provably different files: neither is a link, and their file identities
/// (device + inode on Unix, volume serial + file index on Windows) differ. Anything else — the
/// same file under two names (a hard link), either path a link, or an identity that cannot be
/// read — is NOT provably distinct.
fn provably_distinct_files(a: &Path, b: &Path) -> bool {
    if symlink_target(a).is_some() || symlink_target(b).is_some() {
        return false;
    }
    crate::game_base::get_file_identity(a)
        .zip(crate::game_base::get_file_identity(b))
        .is_some_and(|(left, right)| left != right)
}

/// Where `path` points when it is a symbolic link, `None` when it is not one (or its target
/// cannot be read).
fn symlink_target(path: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_symlink() {
        return None;
    }
    std::fs::read_link(path).ok()
}

/// Read a file whose absence is meaningful but whose unreadability is not. A missing file is
/// `None`; any other read error is "can't tell", so recovery stops and keeps every copy rather
/// than treating unreadable bytes as unchanged and overwriting them later.
fn read_recovery_file(path: &Path, what: &str) -> Result<Option<Vec<u8>>, UserFilesError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(UserFilesError::Read {
            what: what.to_string(),
            path: path.to_path_buf(),
            source: error,
        }),
    }
}

/// Create a conflict archive without ever touching an existing file. `create_new` refuses both a
/// regular file and a symlink already at the name, so a file someone put there — or a link pointing
/// somewhere else — is never replaced or written through. If the name is taken, the next free
/// numbered name is used and returned.
fn write_conflict_file(path: &Path, bytes: &[u8]) -> Result<PathBuf, UserFilesError> {
    use std::io::Write;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file")
        .to_string();
    for attempt in 0..1000u32 {
        let candidate = if attempt == 0 {
            path.to_path_buf()
        } else {
            parent.join(format!("{name}-{attempt}"))
        };
        // `symlink_metadata` does not follow the link, so a symlink at the name counts as taken
        // too. Windows reports a directory at the name as a permission error rather than
        // AlreadyExists; checking first keeps the "pick a new name" rule portable. A plain file
        // that already holds exactly these bytes is the archive an earlier startup wrote: reuse it
        // instead of adding a numbered duplicate on every start.
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || meta.is_dir() {
                    continue;
                }
                if std::fs::read(&candidate).is_ok_and(|existing| existing.as_slice() == bytes) {
                    return Ok(candidate);
                }
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(UserFilesError::Write {
                    path: candidate,
                    source: error,
                })
            }
        };
        file.write_all(bytes)
            .map_err(|source| UserFilesError::Write {
                path: candidate.clone(),
                source,
            })?;
        file.sync_all().map_err(|source| UserFilesError::Write {
            path: candidate.clone(),
            source,
        })?;
        return Ok(candidate);
    }
    Err(UserFilesError::Other(format!(
        "could not find a free conflict file name next to {}",
        path.display()
    )))
}

/// Write a user file atomically: a temp file beside it, synced, renamed over the target, then the
/// directory synced where the platform supports it. A stop leaves the old bytes or the complete new
/// bytes, never a torn file. The target is named when the write is refused.
///
/// A file the player marked read-only is theirs: it is refused, and left exactly as it was. On
/// Windows a rename over it would fail anyway, but on Unix a rename only needs the folder to be
/// writable, so without this check the file would be silently replaced and lose its mode. A file
/// that is replaced keeps its permissions, so another attribute Agora has no business changing is
/// not lost on either platform.
fn write_user_file(
    path: &Path,
    bytes: &[u8],
) -> Result<Option<crate::game_base::FileIdentity>, UserFilesError> {
    publish_user_file(path, bytes, true)
}

fn publish_user_file(
    path: &Path,
    bytes: &[u8],
    replace: bool,
) -> Result<Option<crate::game_base::FileIdentity>, UserFilesError> {
    // A symlinked user file is the player's setup: write through to the file it points at so the
    // link stays a link. The atomic rename below would otherwise replace the link itself with a
    // regular file. A dangling or cyclic link is refused with the reason and left as it is.
    if replace
        && std::fs::symlink_metadata(path)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
    {
        let target = std::fs::canonicalize(path).map_err(|source| UserFilesError::Write {
            path: path.to_path_buf(),
            source: std::io::Error::new(
                source.kind(),
                format!("the file is a symbolic link that cannot be resolved: {source}"),
            ),
        })?;
        return write_user_file(&target, bytes);
    }
    let Some(parent) = path.parent() else {
        return Err(UserFilesError::Other(format!(
            "cannot write '{}': it has no folder",
            path.display()
        )));
    };
    std::fs::create_dir_all(parent)?;
    let existing_permissions = if replace {
        match std::fs::metadata(path) {
            Ok(metadata) => {
                let permissions = metadata.permissions();
                if permissions.readonly() {
                    return Err(UserFilesError::Write {
                        path: path.to_path_buf(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "the file is read-only",
                        ),
                    });
                }
                Some(permissions)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(source) => {
                return Err(UserFilesError::Write {
                    path: path.to_path_buf(),
                    source,
                })
            }
        }
    } else {
        None
    };
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(
        ".{name}.agora-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut created_identity = None;
    let written = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        created_identity = crate::game_base::get_file_identity_from_file(&file);
        Ok(())
    })();
    if let Err(source) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(UserFilesError::Write {
            path: path.to_path_buf(),
            source,
        });
    }
    if let Some(permissions) = existing_permissions {
        if let Err(source) = std::fs::set_permissions(&tmp, permissions) {
            let _ = std::fs::remove_file(&tmp);
            return Err(UserFilesError::Write {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    let published = if replace {
        std::fs::rename(&tmp, path)
    } else {
        publish_without_replacing(&tmp, path)
    };
    if let Err(source) = published {
        let _ = std::fs::remove_file(&tmp);
        return Err(UserFilesError::Write {
            path: path.to_path_buf(),
            source,
        });
    }
    sync_directory(parent);
    Ok(created_identity.or_else(|| crate::game_base::get_file_identity(path)))
}

#[cfg(windows)]
fn publish_without_replacing(tmp: &Path, path: &Path) -> std::io::Result<()> {
    // `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` refuses an existing name in the kernel, so
    // a file another program created at the name is never replaced.
    crate::recovery::durable_rename_no_replace(tmp, path)
}

#[cfg(not(windows))]
fn publish_without_replacing(tmp: &Path, path: &Path) -> std::io::Result<()> {
    // `link` publishes the complete file at the name, or leaves an existing name alone, atomically
    // on every Unix filesystem. Recovery's no-replace rename refuses on targets without
    // `RENAME_NOREPLACE`/`RENAME_EXCL`, so it is only the fallback for a folder that cannot link.
    match std::fs::hard_link(tmp, path) {
        Ok(()) => {
            // The destination is already published. A cleanup error must not make the
            // caller leave that file out of its recovery journal.
            let _ = std::fs::remove_file(tmp);
            Ok(())
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            crate::recovery::durable_rename_no_replace(tmp, path)
        }
        Err(error) => Err(error),
    }
}

/// Flush a directory entry where the platform supports it, so a rename is durable.
#[cfg(unix)]
fn sync_directory(dir: &Path) {
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_directory(_dir: &Path) {}

fn write_journal(
    seams: &crate::test_seams::TestSeams,
    journal_path: &Path,
    journal: &Journal,
) -> Result<(), UserFilesError> {
    // Test seam only: `write_fault_fires` is false unless the context's test installed a fault
    // hook, so production writes never fail here.
    if seams.write_fault_fires(journal_path) {
        return Err(UserFilesError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "journal write fault injected by the test hook",
        )));
    }
    if let Some(parent) = journal_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_string_pretty(journal)?;
    let tmp_path = journal_path.with_extension("tmp");
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(data.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp_path, journal_path)?;
    // Durable with its folder entry: a power cut must not bring back an older journal (or none)
    // for files already swapped.
    crate::recovery::sync_parent(journal_path)?;
    Ok(())
}

/// Read a session journal: the one parser every reader of the user-files journal goes through.
///
/// The envelope is validated first (MASTER_SPEC §32.11): a journal of another kind, of a newer
/// format or without the envelope's fields is refused. A journal with no `format` at all was
/// written by an older Agora, before journals recorded who wrote them: it is refused by name and
/// never improvised on, because nothing proves its session is over. The explicit forced restore
/// is the way out ([`restore_forced`]).
pub fn parse_journal(text: &str, path: &Path) -> Result<Journal, UserFilesError> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| {
        UserFilesError::Other(format!(
            "the user-files journal {} cannot be read: {e}",
            path.display()
        ))
    })?;
    if value.get("format").is_none() {
        // A journal that lost only `format` is not one from before the envelope: nothing about
        // it can be trusted, and the forced restore does not read it either.
        if let Some(field) = envelope_field_in(&value) {
            return Err(UserFilesError::Other(format!(
                "the user-files journal {} cannot be read: it has the envelope field `{field}` but \
                 no `format`, so it is neither a current journal nor one from an older Agora. \
                 Nothing was changed; check it by hand",
                path.display()
            )));
        }
        let field = |name: &str| {
            value
                .get(name)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("(unknown)")
                .to_string()
        };
        return Err(UserFilesError::Other(format!(
            "the user-files journal {} of instance {} was written by an older Agora before \
             journals recorded who wrote them; nothing proves the session is over, so Agora left \
             it and changed nothing. If no game or tool of {} is running, put the files back \
             with `{}`",
            path.display(),
            field("instance_id"),
            field("game"),
            restore_instruction_forced(&field("game"), &field("store"))
        )));
    }
    match crate::recovery::read_document::<SessionState>(
        text.as_bytes(),
        &path.display().to_string(),
    ) {
        crate::recovery::JournalRead::Valid(journal) => journal.payload::<Journal>(),
        crate::recovery::JournalRead::Unusable(problem) => Err(problem),
        // `read_document` only reads what it is given; there is always a document here.
        crate::recovery::JournalRead::Absent => Err(crate::recovery::JournalProblem::Malformed(
            "it is empty".into(),
        )),
    }
    .map_err(|problem| {
        UserFilesError::Other(format!(
            "the user-files journal {} cannot be read: {problem}. Nothing was changed",
            path.display()
        ))
    })
}

/// A journal from before the envelope, read for the explicit forced restore only: the human who
/// checked that nothing of the game is running is the proof its session is over. It gets a new
/// envelope under the lock the restore holds, and the restore writes that from then on.
fn parse_legacy_for_forced_restore(
    text: &str,
    game: &GameId,
    store: &StoreId,
) -> Result<Option<Journal>, UserFilesError> {
    let value: serde_json::Value = serde_json::from_str(text)?;
    // Only the recognised legacy shape: no envelope field at all. Anything else would have its
    // kind or lock silently overwritten by the new envelope.
    if envelope_field_in(&value).is_some() {
        return Ok(None);
    }
    let value = with_new_envelope(value, game, store, SessionState::Swapped)?;
    Ok(Some(serde_json::from_value(value)?))
}

/// The fields every crash journal's envelope adds at the top level.
const ENVELOPE_FIELDS: [&str; 7] = [
    "format",
    "operation_id",
    "kind",
    "lock",
    "writer",
    "owned",
    "state",
];

/// The first envelope field `value` carries, if any: a journal from before the envelope has none.
fn envelope_field_in(value: &serde_json::Value) -> Option<&'static str> {
    ENVELOPE_FIELDS
        .into_iter()
        .find(|field| value.get(field).is_some())
}

/// A session journal's own fields with a new envelope (in `state`, under the game and store's
/// user-files lock, written by this process) merged in at the top level, where a journal keeps it.
/// For a caller that builds the payload as JSON: a test fixture, or a journal from before the
/// envelope.
pub fn with_new_envelope(
    mut payload: serde_json::Value,
    game: &GameId,
    store: &StoreId,
    state: SessionState,
) -> Result<serde_json::Value, UserFilesError> {
    let serde_json::Value::Object(fields) =
        serde_json::to_value(new_envelope(game, store, state)?)?
    else {
        return Err(UserFilesError::Other(
            "the journal envelope is not a JSON object".into(),
        ));
    };
    let Some(object) = payload.as_object_mut() else {
        return Err(UserFilesError::Other(
            "a session journal is a JSON object".into(),
        ));
    };
    object.extend(fields);
    Ok(payload)
}

/// The one recovery decision about a session journal (MASTER_SPEC §32.11), under the game and
/// store's user-files lock the caller holds: the journal is a user-files session's, written under
/// this lock, and its writer is gone, or is this process, or handed the session over (a swapped
/// session). `Ok(false)` means there is no journal any more. Only after `Ok(true)` do the session's
/// own liveness rules run.
///
/// `forced` is the explicit forced restore: the person who checked that nothing of the game is
/// running vouches for the writer, so a journal whose writer cannot be told, or whose writer lives
/// on with the lock free, can still be put back. A journal of another kind or another lock is
/// never acted on.
#[allow(clippy::too_many_arguments)]
fn decide_session(
    ctx: &Ctx,
    lock: &crate::lock_manager::LockGuard,
    game: &GameId,
    store: &StoreId,
    journal_path: &Path,
    text: &str,
    journal: &Journal,
    forced: bool,
) -> Result<bool, UserFilesError> {
    let resource = LockResource::GameUserFiles(game.clone(), store.clone());
    let self_writer = journal.envelope.writer.as_ref().and_then(|writer| {
        (writer.pid == std::process::id()
            && process_identity::capture_self().as_ref() == Some(writer))
        .then(|| journal.envelope.operation_id.clone())
    });
    let vouched = if forced {
        Some(journal.envelope.operation_id.clone())
    } else {
        self_writer
    };
    match crate::recovery::decide_holding_reading::<SessionState>(
        lock,
        &resource,
        Some(&ctx.paths.locks_root()),
        Some(journal_path),
        || crate::recovery::read_document(text.as_bytes(), &journal_path.display().to_string()),
        &crate::recovery::NoContentProof,
        &*ctx.process_view(),
        vouched.as_deref(),
    ) {
        crate::recovery::Decision::Nothing => Ok(false),
        crate::recovery::Decision::Busy(_) => Err(UserFilesError::CannotRestoreRunning {
            instance: journal.instance_id.clone(),
        }),
        crate::recovery::Decision::NeedsHand(why) => {
            // The forced restore overrides the writer's liveness, never a journal written under
            // another lock: it is offered only where it would help.
            let same_lock =
                matches!(resource.lock_name(), Ok(name) if name == journal.envelope.lock);
            let way_out = if forced || !same_lock {
                String::new()
            } else {
                format!(
                    " If no game or tool of {} is running, put the files back with `{}`",
                    journal.game,
                    restore_instruction_forced(game.as_str(), store.as_str())
                )
            };
            Err(UserFilesError::Other(format!(
                "the user-files journal {} of instance {} ({}/{}) needs a hand: {why}{way_out}",
                journal_path.display(),
                journal.instance_id,
                game,
                store
            )))
        }
        crate::recovery::Decision::Act(_) => Ok(true),
    }
}

/// Owns the "starting" mark a launch writes into the journal. The mark keeps a swap that has not
/// yet spawned from being restored under it, but it must not outlive the call that wrote it: a
/// failed swap keeps its journal for recovery, and a live mark would make that recovery and every
/// later launch refuse. `swap_in` disarms the guard when it hands the launch back to its caller,
/// which then owns clearing the mark through `record_process` or `finish_starting_launch`.
struct StartingMarkGuard<'a> {
    seams: &'a crate::test_seams::TestSeams,
    journal_path: &'a Path,
    finished: bool,
}

impl Drop for StartingMarkGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let Ok(text) = std::fs::read_to_string(self.journal_path) else {
            return;
        };
        let Ok(mut journal) = parse_journal(&text, self.journal_path) else {
            return;
        };
        if journal.starting_launcher.is_some() {
            journal.starting_launcher = None;
            journal.spawning = false;
            let _ = write_journal(self.seams, self.journal_path, &journal);
        }
    }
}

// ---------------------------------------------------------------------------
// Running session detection
// ---------------------------------------------------------------------------

fn liveness_evidence(journal: &Journal) -> process_identity::RunEvidence<'_> {
    process_identity::RunEvidence {
        running_from: &journal.running_from,
        check_running_from: !matches!(probe(&journal.running_from), Probe::Absent),
        processes: &journal.processes,
        process_groups: &journal.process_groups,
        starting_launcher: journal.starting_launcher.as_ref(),
        spawning: journal.spawning,
        require_evidence: true,
    }
}

/// The one shared run-liveness verdict for a user-files session, used by recovery, `agora doctor`,
/// and status checks.
pub(crate) fn run_check(
    journal: &Journal,
    view: &dyn process_identity::ProcessView,
) -> process_identity::RunLiveness {
    process_identity::check_run_liveness(&liveness_evidence(journal), view)
}

/// Check whether a journal's session is still running.
/// A session is running if any recorded process, job, Unix process group, or descendant may still
/// be alive, or if any process runs from (or cannot be identified in) the recorded folder.
pub fn is_session_running(journal: &Journal) -> bool {
    is_session_running_with(journal, &process_identity::OsProcesses)
}

fn is_session_running_with(journal: &Journal, view: &dyn process_identity::ProcessView) -> bool {
    if session_running_apart_from_starting_with(journal, view) {
        return true;
    }
    starting_launcher_verifies_with(journal, view)
}

fn starting_launcher_verifies_with(
    journal: &Journal,
    view: &dyn process_identity::ProcessView,
) -> bool {
    // A launcher whose liveness cannot be checked may still be starting the game, so only a
    // provably gone one stops counting.
    journal.starting_launcher.as_ref().is_some_and(|launcher| {
        !matches!(
            process_identity::check_with(launcher, view),
            process_identity::ProcessCheck::Gone
        )
    })
}

/// The session's own processes, process groups, descendants, and any process running from its game
/// folder. A launch that has swapped in but has not recorded its game yet is not counted here.
fn session_running_apart_from_starting_with(
    journal: &Journal,
    view: &dyn process_identity::ProcessView,
) -> bool {
    let mut evidence = liveness_evidence(journal);
    evidence.starting_launcher = None;
    evidence.spawning = false;
    evidence.require_evidence = false;
    !matches!(
        process_identity::check_run_liveness(&evidence, view),
        process_identity::RunLiveness::Over
    )
}

/// Positive evidence in `journal` that a game, tool or starting launcher is alive right now
/// (never waived by `--force`), naming which evidence proved it.
fn positive_live_evidence_reason(
    journal: &Journal,
    view: &dyn process_identity::ProcessView,
) -> Option<String> {
    match run_check(journal, view) {
        process_identity::RunLiveness::Running(reason) => Some(reason),
        process_identity::RunLiveness::Over
        | process_identity::RunLiveness::IndeterminateRunning(_)
        | process_identity::RunLiveness::NeedsHand(_) => None,
    }
}

/// Whether a journal records no process identity at all: no starting launcher, no recorded
/// process, and no recorded Unix process group. That is a legacy journal or a self-capture that
/// failed, and it means liveness is unknown — a launch between its swap and its spawn looks
/// exactly like this — so automatic recovery must not act on the journal; it is reported as needing
/// a hand.
pub fn liveness_unknown(journal: &Journal) -> bool {
    journal.starting_launcher.is_none()
        && journal.processes.is_empty()
        && journal.process_groups.is_empty()
}

/// [`liveness_unknown`] for session details read without the full journal.
pub fn details_liveness_unknown(details: &SessionDetails) -> bool {
    details.starting_launcher.is_none()
        && details.processes.is_empty()
        && details.process_groups.is_empty()
}

/// Whether a journal is in its "spawning" window with no provably dead recorded process: the
/// writer recorded that it was about to spawn a tool, and no recorded process can be proven dead,
/// so a tool may be running that no record can see. Automatic recovery treats that as needing a
/// hand, never as a dead session.
pub fn spawning_without_dead_process(journal: &Journal) -> bool {
    spawning_without_dead_process_with(journal, &process_identity::OsProcesses)
}

fn spawning_without_dead_process_with(
    journal: &Journal,
    view: &dyn process_identity::ProcessView,
) -> bool {
    journal.spawning
        && !journal.processes.iter().any(|process| {
            process_identity::check_with(process, view) == process_identity::ProcessCheck::Gone
        })
}

/// [`spawning_without_dead_process`] for session details read without the full journal.
pub fn details_spawning_without_dead_process(details: &SessionDetails) -> bool {
    details.spawning
        && !details
            .processes
            .iter()
            .any(|process| process_identity::check(process) == process_identity::ProcessCheck::Gone)
}

fn uncertain_liveness_message(journal_path: &Path, journal: &Journal, why: &str) -> String {
    format!(
        "the user-files journal {} of instance {} ({}/{}) could not prove the session is over \
         ({why}); it was left alone and nothing was changed. If no game or tool of {} is running, \
         put the files back with `{}`",
        journal_path.display(),
        journal.instance_id,
        journal.game,
        journal.store,
        journal.game,
        restore_instruction_forced(journal.game.as_str(), journal.store.as_str())
    )
}

/// The needs-a-hand line for a session in its spawning window.
pub fn spawning_needs_hand_message(journal_path: &Path, journal: &Journal) -> String {
    format!(
        "the user-files journal {} of instance {} ({}/{}) is marked as spawning a tool and \
         records no provably dead process, so Agora cannot tell whether a tool is still running; \
         it was left alone and nothing was changed. If no tool of {} is running, put the files \
         back by hand with `{}`",
        journal_path.display(),
        journal.instance_id,
        journal.game,
        journal.store,
        journal.game,
        // The ordinary restore respects the spawning window too; only the explicit override,
        // where a person vouches that no tool runs, puts the files back.
        restore_instruction_forced(journal.game.as_str(), journal.store.as_str())
    )
}

/// The needs-a-hand line for a journal whose liveness is unknown: what was left alone, and the
/// command that can decide once nothing of that game is running.
pub fn needs_hand_message(journal_path: &Path, journal: &Journal) -> String {
    format!(
        "the user-files journal {} of instance {} ({}/{}) records no process identity, so Agora \
         cannot tell whether its session is still live; it was left alone and nothing was \
         changed. If no game or tool of {} is running, put the files back by hand with `{}`",
        journal_path.display(),
        journal.instance_id,
        journal.game,
        journal.store,
        journal.game,
        restore_instruction(journal.game.as_str(), journal.store.as_str())
    )
}

// ---------------------------------------------------------------------------
// Core Operations: swap_in, restore, status
// ---------------------------------------------------------------------------

/// Swap in per-user files for an instance launch session.
pub fn swap_in(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    store: &StoreId,
    running_from: &Path,
) -> Result<SwapOutcome, UserFilesError> {
    let lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(definition.id.clone(), store.clone()),
        "swap-in",
    )?;
    swap_in_locked(ctx, &lock, instance_id, definition, store, running_from)
}

/// [`swap_in`] for a caller that already holds the game/store user-files lock (the lock manager
/// is not re-entrant). A tool swap holds that lock for the whole run — from before this journal
/// is written until the run's own swap journal is cleared — so a recovery in another process
/// can never act on the live run.
pub fn swap_in_locked(
    ctx: &Ctx,
    lock: &crate::lock_manager::LockGuard,
    instance_id: &str,
    definition: &GameDefinition,
    store: &StoreId,
    running_from: &Path,
) -> Result<SwapOutcome, UserFilesError> {
    let resource = LockResource::GameUserFiles(definition.id.clone(), store.clone());
    if !lock.is_for_in(&ctx.paths.locks_root(), &resource) {
        return Err(UserFilesError::Other(format!(
            "the swap-in of {} ({}) was asked to run under the lock {}, which is not this game \
             and store's; nothing was changed",
            definition.id,
            store,
            lock.path().display()
        )));
    }
    // This launch's own identity, recorded in the journal before any real file is touched. Only
    // the launch that made the swap may give up its start; a restore from the same process but a
    // different launch (the previous session's exit watcher, the Restore command) must not.
    let launch_id = uuid::Uuid::new_v4().to_string();

    // An interrupted tool swap for this game and store is put back before a session starts
    // (MASTER_SPEC §26.9). The lock is held here, so the check does not take it again.
    crate::game_tool_swap::recover_store_unlocked(ctx, lock, &definition.id, store)
        .map_err(|e| UserFilesError::Other(e.to_string()))?;

    let journal_path = ctx
        .paths
        .user_files_journal_path(definition.id.as_str(), store.as_str());

    // 1. If a journal exists, check if running. A journal that cannot be examined is not "no
    // journal": it may record a live session, and swapping in over one would lose its files.
    if let Some(text) = read_journal(&journal_path)? {
        let existing = parse_journal(&text, &journal_path)?;
        // The one recovery decision first (§32.11), under the lock this swap holds; the session's
        // own liveness rules run after it.
        let decided = decide_session(
            ctx,
            lock,
            &definition.id,
            store,
            &journal_path,
            &text,
            &existing,
            false,
        )?;
        if decided {
            let view = ctx.process_view();
            match run_check(&existing, &*view) {
                process_identity::RunLiveness::Over => {}
                process_identity::RunLiveness::Running(_)
                | process_identity::RunLiveness::IndeterminateRunning(_) => {
                    let store_display = match store.as_str() {
                        "steam" => "Steam",
                        "gog" => "GOG",
                        other => other,
                    };
                    let game_display = if definition.name.is_empty() {
                        definition.id.as_str()
                    } else {
                        &definition.name
                    };
                    return Err(UserFilesError::SessionRunning(format!(
                        "{} ({}) is running as instance {}; close it first",
                        game_display, store_display, existing.instance_id
                    )));
                }
                process_identity::RunLiveness::NeedsHand(why) => {
                    return Err(UserFilesError::Other(if liveness_unknown(&existing) {
                        needs_hand_message(&journal_path, &existing)
                    } else if spawning_without_dead_process_with(&existing, &*view) {
                        spawning_needs_hand_message(&journal_path, &existing)
                    } else {
                        uncertain_liveness_message(&journal_path, &existing, &why)
                    }));
                }
            }
            // A new launch's catch-up is automatic recovery, so it is strict.
            let _ = restore_journal_internal(ctx, definition, store, &existing, true, false)?;
        }
    }

    // 2. Filter mappings that apply to this store
    let applicable_mappings: Vec<&UserFileMapping> = definition
        .user_files
        .iter()
        .filter(|m| m.strategy == UserFileStrategy::JournaledSwap && m.applies_to_store(store))
        .collect();

    if applicable_mappings.is_empty() {
        return Ok(SwapOutcome {
            swapped_files: 0,
            launch_id,
        });
    }

    let instance_dir = ctx
        .paths
        .instance_dir(instance_id)
        .map_err(|e| UserFilesError::Other(e.to_string()))?;
    let backup_dir = ctx
        .paths
        .user_files_backup_dir(definition.id.as_str(), store.as_str());
    std::fs::create_dir_all(&backup_dir)?;
    // A Windows game run through Proton keeps its user folders in the prefix, not in the
    // Linux home folder. `None` on every other platform, store and native Linux game.
    let prefix = crate::game_instance::proton_prefix_for_store_checked(ctx, instance_id, store)
        .map_err(|e| UserFilesError::Other(e.to_string()))?;

    // 3. Settle the mappings before anything else. Two mappings for one real file, or two that
    // share one instance path, cannot be swapped and restored unambiguously: the journal is looked
    // up by instance path, and two entries for one real file would back up each other's writes.
    // Refuse and name both, touching nothing.
    let mut chosen: Vec<(&UserFileMapping, PathBuf)> = Vec::new();
    let mut real_to_instance: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut instance_to_real: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for m in &applicable_mappings {
        let real_path = resolve_user_file_source_in(prefix.as_deref(), &m.source)?;
        // A journaled path whose parent cannot be resolved (a dangling junction,
        // a file sitting where a folder should be) is "can't tell", not an
        // absent player file. Refuse before writing a journal or touching bytes.
        resolved_destination(&real_path, "the user file")?;
        let real_key = fold_path_case(&real_path.to_string_lossy());
        let instance_key = fold_path_case(m.instance_path.as_str());
        if let Some(other) = real_to_instance.get(&real_key) {
            return Err(UserFilesError::Other(format!(
                "two user-file mappings name the same real file '{}' (instance paths '{}' and '{}'); fix the game definition",
                real_path.display(),
                other,
                m.instance_path
            )));
        }
        if let Some(other) = instance_to_real.get(&instance_key) {
            return Err(UserFilesError::Other(format!(
                "two user-file mappings share instance path '{}' (real files '{}' and '{}'); fix the game definition",
                m.instance_path,
                other,
                real_path.display()
            )));
        }
        real_to_instance.insert(real_key, m.instance_path.as_str().to_string());
        instance_to_real.insert(instance_key, real_path.display().to_string());
        chosen.push((m, real_path));
    }

    // 4. Initial journal record, before touching any real file.
    let journal_files: Vec<JournaledFile> = chosen
        .into_iter()
        .map(|(m, real_path)| JournaledFile {
            real_path,
            instance_path: m.instance_path.clone(),
            instance_copy_path: instance_dir.join(m.instance_path.as_str()),
            existed: false,
            backup_path: None,
            original_sha256: None,
            written_sha256: String::new(),
            swapped: false,
            state: Some(FileState::BackingUp),
            restored: false,
            real_resolved_path: None,
            created: false,
            created_identity: None,
            backup_identity: None,
            temp_backup_path: None,
            temp_backup_identity: None,
        })
        .collect();

    let mut journal = Journal {
        envelope: new_envelope(&definition.id, store, SessionState::SwappingIn)?,
        game: definition.id.clone(),
        store: store.clone(),
        instance_id: instance_id.to_string(),
        created_at: chrono::DateTime::<chrono::Utc>::from(ctx.clock.now()).to_rfc3339(),
        running_from: running_from.to_path_buf(),
        processes: Vec::new(),
        process_groups: Vec::new(),
        starting_launcher: process_identity::capture_self(),
        launch_id: Some(launch_id.clone()),
        spawning: false,
        files: journal_files,
    };

    write_journal(&ctx.test_seams, &journal_path, &journal)?;
    let mut starting_mark = StartingMarkGuard {
        seams: &ctx.test_seams,
        journal_path: &journal_path,
        finished: false,
    };

    // 5. Hash first, then back up, then journal, then swap. Every journal write is fsynced, so a
    // stop leaves a record of exactly what the disk may hold: a complete backup is never mistaken
    // for the player's file until its hash matches the hash recorded before the copy.
    let swap_result: Result<(), UserFilesError> = (|| {
        for i in 0..journal.files.len() {
            let real_path = journal.files[i].real_path.clone();
            let instance_copy_path = journal.files[i].instance_copy_path.clone();
            let final_backup = backup_dir.join(format!("{i}"));
            let temp_backup = backup_dir.join(format!("{i}.tmp"));

            if !present(&real_path)? {
                let instance_bytes = if present(&instance_copy_path)? {
                    Some(std::fs::read(&instance_copy_path)?)
                } else {
                    None
                };
                let written_hash = match &instance_bytes {
                    Some(bytes) => hash_bytes(bytes),
                    None => String::new(),
                };

                // The file is NOT marked created or swapped yet. When there is no instance copy,
                // Agora writes nothing and leaves the entry unswapped; when there is one,
                // `created` and its file identity are recorded only once Agora's create succeeded.
                journal.files[i].existed = false;
                journal.files[i].backup_path = None;
                journal.files[i].backup_identity = None;
                journal.files[i].temp_backup_path = None;
                journal.files[i].temp_backup_identity = None;
                journal.files[i].original_sha256 = None;
                journal.files[i].written_sha256 = written_hash;
                journal.files[i].swapped = false;
                journal.files[i].state = Some(FileState::BackingUp);
                journal.files[i].created = false;
                journal.files[i].created_identity = None;
                journal.files[i].restored = false;
                journal.files[i].real_resolved_path = resolved_path_for(&real_path);
                write_journal(&ctx.test_seams, &journal_path, &journal)?;

                let Some(instance_bytes) = instance_bytes else {
                    continue;
                };
                match publish_user_file(&real_path, &instance_bytes, false) {
                    Ok(created_identity) => {
                        journal.files[i].created = true;
                        journal.files[i].created_identity = created_identity;
                        journal.files[i].swapped = true;
                        journal.files[i].state = Some(FileState::Swapped);
                        write_journal(&ctx.test_seams, &journal_path, &journal)?;
                        continue;
                    }
                    // Another program published the file. It needs the same backup as any
                    // other existing user file before we can replace it.
                    Err(UserFilesError::Write { source, .. })
                        if source.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
            }

            let original_bytes = std::fs::read(&real_path)?;
            let orig_hash = hash_bytes(&original_bytes);

            // The player's hash is durable before any copy exists.
            journal.files[i].existed = true;
            journal.files[i].backup_path = None;
            journal.files[i].original_sha256 = Some(orig_hash.clone());
            journal.files[i].written_sha256 = String::new();
            journal.files[i].swapped = false;
            journal.files[i].state = Some(FileState::BackingUp);
            journal.files[i].restored = false;
            journal.files[i].real_resolved_path = resolved_path_for(&real_path);
            write_journal(&ctx.test_seams, &journal_path, &journal)?;

            // Copy to a new temp file, make it durable, verify it, record it, and only then
            // move it to the final name. A torn copy never becomes the backup restore trusts,
            // and an unrelated file already at the temp or final name is never overwritten.
            if present(&temp_backup)? {
                return Err(UserFilesError::Other(format!(
                    "cannot create backup '{}' because a file already exists there",
                    temp_backup.display()
                )));
            }
            let temp_identity = {
                // A fresh file, not a permission-preserving copy: a read-only player file must
                // not make its backup read-only, because the backup is verified and then used.
                let mut source = std::fs::File::open(&real_path)?;
                let mut copy = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temp_backup)?;
                std::io::copy(&mut source, &mut copy)?;
                copy.sync_all()?;
                crate::game_base::get_file_identity_from_file(&copy)
            };
            let backup_bytes = std::fs::read(&temp_backup)?;
            let b_hash = hash_bytes(&backup_bytes);
            if b_hash != orig_hash {
                let _ = std::fs::remove_file(&temp_backup);
                return Err(UserFilesError::HashMismatch {
                    path: temp_backup,
                    real_path: real_path.clone(),
                    expected: orig_hash,
                    actual: b_hash,
                });
            }
            journal.files[i].temp_backup_path = Some(temp_backup.clone());
            journal.files[i].temp_backup_identity = temp_identity;
            write_journal(&ctx.test_seams, &journal_path, &journal)?;

            if present(&final_backup)? {
                let _ = std::fs::remove_file(&temp_backup);
                return Err(UserFilesError::Other(format!(
                    "cannot create backup '{}' because a file already exists there",
                    final_backup.display()
                )));
            }
            crate::recovery::durable_rename(&temp_backup, &final_backup, false)
                .map_err(|error| UserFilesError::Other(error.to_string()))?;
            let backup_identity =
                temp_identity.or_else(|| crate::game_base::get_file_identity(&final_backup));

            journal.files[i].backup_path = Some(final_backup);
            journal.files[i].backup_identity = backup_identity;
            journal.files[i].temp_backup_path = None;
            journal.files[i].temp_backup_identity = None;
            journal.files[i].state = Some(FileState::BackedUp);
            write_journal(&ctx.test_seams, &journal_path, &journal)?;

            let instance_bytes = if present(&instance_copy_path)? {
                Some(std::fs::read(&instance_copy_path)?)
            } else {
                None
            };
            let written_hash = match &instance_bytes {
                Some(bytes) => hash_bytes(bytes),
                // First launch keeps the user's settings: write nothing and
                // record original hash as what Agora "wrote".
                None => orig_hash.clone(),
            };

            journal.files[i].written_sha256 = written_hash;
            journal.files[i].swapped = true;
            journal.files[i].state = Some(FileState::Swapped);
            write_journal(&ctx.test_seams, &journal_path, &journal)?;

            if let Some(instance_bytes) = instance_bytes {
                write_user_file(&real_path, &instance_bytes)?;
            }
        }
        // Every file is in: the swap hands the session over. The lock is released when this
        // returns, and the session lasts as long as its game, which its own records decide.
        journal.envelope.state = SessionState::Swapped;
        write_journal(&ctx.test_seams, &journal_path, &journal)?;
        Ok(())
    })();

    if let Err(e) = swap_result {
        // Any error puts back what was swapped so far. A restore that also fails is reported, and
        // its journal is left for the next launch or a restore to finish.
        return Err(match restore_journal_internal(ctx, definition, store, &journal, true, false) {
            Ok(_) => e,
            Err(restore_error) => UserFilesError::Other(format!(
                "{e}; putting the player's files back also failed: {restore_error}. The journal was kept so recovery can finish it."
            )),
        });
    }

    starting_mark.finished = true;
    Ok(SwapOutcome {
        swapped_files: journal.files.len(),
        launch_id,
    })
}

/// Restore user files after session ends, at next launch, or by command.
pub fn restore(
    ctx: &Ctx,
    definition: &GameDefinition,
    store: &StoreId,
) -> Result<RestoreReport, UserFilesError> {
    let lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(definition.id.clone(), store.clone()),
        "restore",
    )?;
    restore_locked(ctx, &lock, definition, store)
}

/// [`restore`] with the explicit override: on a both-changed conflict it still writes the
/// conflict copy first, then restores. This is the human override for that one protection;
/// automatic startup recovery never forces.
pub fn restore_forced(
    ctx: &Ctx,
    definition: &GameDefinition,
    store: &StoreId,
) -> Result<RestoreReport, UserFilesError> {
    let lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(definition.id.clone(), store.clone()),
        "restore-forced",
    )?;
    restore_locked_forced(ctx, &lock, definition, store)
}

/// The body of [`restore`] under the caller's game-user-files lock: read the journal, refuse a
/// live session, put the files back. Callers that already hold the lock (startup recovery) use
/// this instead of taking the lock again — the lock manager is not re-entrant.
pub fn restore_locked(
    ctx: &Ctx,
    lock: &crate::lock_manager::LockGuard,
    definition: &GameDefinition,
    store: &StoreId,
) -> Result<RestoreReport, UserFilesError> {
    restore_locked_mode(ctx, lock, definition, store, false, false)
}

/// [`restore_forced`] for a caller that already holds the game/store user-files lock.
pub fn restore_locked_forced(
    ctx: &Ctx,
    lock: &crate::lock_manager::LockGuard,
    definition: &GameDefinition,
    store: &StoreId,
) -> Result<RestoreReport, UserFilesError> {
    restore_locked_mode(ctx, lock, definition, store, false, true)
}

/// [`restore`] as automatic crash recovery, under the caller's game-user-files lock: the same
/// put-back, with extra checks before deleting a file the swap created. Edits to a file with
/// a verified original are still carried into the instance (see [`restore_journal_internal`]).
pub fn restore_locked_recovery(
    ctx: &Ctx,
    lock: &crate::lock_manager::LockGuard,
    definition: &GameDefinition,
    store: &StoreId,
) -> Result<RestoreReport, UserFilesError> {
    restore_locked_mode(ctx, lock, definition, store, true, false)
}

/// [`restore_locked_recovery`] for an automatic caller that does not hold the lock.
pub fn restore_for_recovery(
    ctx: &Ctx,
    definition: &GameDefinition,
    store: &StoreId,
) -> Result<RestoreReport, UserFilesError> {
    let lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(definition.id.clone(), store.clone()),
        "restore-recovery",
    )?;
    restore_locked_recovery(ctx, &lock, definition, store)
}

fn restore_locked_mode(
    ctx: &Ctx,
    lock: &crate::lock_manager::LockGuard,
    definition: &GameDefinition,
    store: &StoreId,
    strict: bool,
    force: bool,
) -> Result<RestoreReport, UserFilesError> {
    // The guard the caller hands over must be this game and store's: under any other lock a
    // writer of this session could be working right now.
    let resource = LockResource::GameUserFiles(definition.id.clone(), store.clone());
    if !lock.is_for_in(&ctx.paths.locks_root(), &resource) {
        return Err(UserFilesError::Other(format!(
            "the restore of {} ({}) was asked to run under the lock {}, which is not this game and \
             store's; nothing was changed",
            definition.id,
            store,
            lock.path().display()
        )));
    }
    let journal_path = ctx
        .paths
        .user_files_journal_path(definition.id.as_str(), store.as_str());
    if !may_exist(&journal_path) {
        return Err(UserFilesError::NoSession {
            game: definition.id.clone(),
            store: store.clone(),
        });
    }

    let text = std::fs::read_to_string(&journal_path)?;
    let journal = match parse_journal(&text, &journal_path) {
        Ok(journal) => {
            // The one recovery decision first (§32.11), under the lock the caller holds; the
            // session's own liveness rules below run only once it says act.
            if !decide_session(
                ctx,
                lock,
                &definition.id,
                store,
                &journal_path,
                &text,
                &journal,
                force,
            )? {
                return Err(UserFilesError::NoSession {
                    game: definition.id.clone(),
                    store: store.clone(),
                });
            }
            journal
        }
        // A journal from before the envelope has no record to decide from: only the explicit
        // forced restore, where a person vouches that nothing of the game runs, may read it.
        Err(refused) if force => {
            match parse_legacy_for_forced_restore(&text, &definition.id, store) {
                Ok(Some(journal)) => journal,
                // Not a legacy journal (or not readable as one): the refusal stands.
                Ok(None) | Err(_) => return Err(refused),
            }
        }
        Err(refused) => return Err(refused),
    };

    let view = ctx.process_view();
    let run = run_check(&journal, &*view);
    // Positive evidence of a live process in either this journal or the sibling tool-swap journal
    // for this game and store always refuses, even under `--force`: force overrides uncertainty,
    // never a running game or tool.
    if matches!(run, process_identity::RunLiveness::Running(_)) {
        return Err(UserFilesError::CannotRestoreRunning {
            instance: journal.instance_id.clone(),
        });
    }
    let sibling_swap = crate::game_tool_swap::sibling_run_state(ctx, &definition.id, store);
    match &sibling_swap {
        crate::game_tool_swap::SiblingSwapRun::Running(instance) => {
            return Err(UserFilesError::CannotRestoreRunning {
                instance: instance.clone(),
            });
        }
        crate::game_tool_swap::SiblingSwapRun::CantTell(why) if !force => {
            return Err(UserFilesError::Other(format!(
                "the sibling tool-swap record for {}/{} could not prove no tool is running ({why}), \
                 so nothing was changed. If no game or tool of {} is running, put the files back \
                 with `{}`",
                definition.id,
                store,
                journal.game,
                restore_instruction_forced(definition.id.as_str(), store.as_str())
            )));
        }
        _ => {}
    }

    if !force {
        match run {
            process_identity::RunLiveness::Over => {}
            process_identity::RunLiveness::Running(_)
            | process_identity::RunLiveness::IndeterminateRunning(_) => {
                return Err(UserFilesError::CannotRestoreRunning {
                    instance: journal.instance_id.clone(),
                });
            }
            process_identity::RunLiveness::NeedsHand(why) => {
                if spawning_without_dead_process_with(&journal, &*view) {
                    return Err(UserFilesError::Other(spawning_needs_hand_message(
                        &journal_path,
                        &journal,
                    )));
                }
                // The explicit `restore` command is the manual override for a journal that records
                // no process identity at all (legacy / uncaptured); any other uncertainty
                // (unqueriable group or unreadable process table) requires `--force`.
                if !liveness_unknown(&journal) {
                    return Err(UserFilesError::Other(uncertain_liveness_message(
                        &journal_path,
                        &journal,
                        &why,
                    )));
                }
            }
        }
    }

    restore_journal_internal(ctx, definition, store, &journal, strict, force)
}

/// [`restore_for_recovery`] for the one session the caller checked before taking the lock: under
/// the lock the journal is read again, and only that session (same operation, same instance) is
/// restored. `Ok(None)` when the journal is gone or is another session by then: someone else
/// finished the checked one, and whatever is there now was not checked.
fn restore_checked_for_recovery(
    ctx: &Ctx,
    definition: &GameDefinition,
    store: &StoreId,
    operation_id: &str,
    instance_id: &str,
) -> Result<Option<RestoreReport>, UserFilesError> {
    let lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(definition.id.clone(), store.clone()),
        "restore-recovery",
    )?;
    let journal_path = ctx
        .paths
        .user_files_journal_path(definition.id.as_str(), store.as_str());
    let Some(text) = read_journal(&journal_path)? else {
        return Ok(None);
    };
    // An unreadable journal goes on to the restore, which refuses it with the reason.
    if let Ok(current) = parse_journal(&text, &journal_path) {
        if current.envelope.operation_id != operation_id || current.instance_id != instance_id {
            return Ok(None);
        }
    }
    restore_locked_recovery(ctx, &lock, definition, store).map(Some)
}

/// What a catch-up did with the per-user files of one finished session.
#[derive(Debug, Clone, PartialEq)]
pub struct FinishedRestore {
    pub game: GameId,
    pub store: StoreId,
    pub instance_id: String,
    pub restored: usize,
    pub changed: usize,
    /// Why the journal is still swapped in. `None` means it was restored and removed.
    pub error: Option<String>,
    /// What the restore left in place on purpose ([`RestoreReport::kept`]), one line each.
    pub kept: Vec<String>,
}

impl FinishedRestore {
    fn from_outcome(journal: &Journal, outcome: Result<RestoreReport, String>) -> Self {
        let (restored, changed, error, kept) = match outcome {
            Ok(found) => (
                found.files.len(),
                found.files.iter().filter(|file| file.changed).count(),
                None,
                found.kept,
            ),
            Err(error) => (0, 0, Some(error), Vec::new()),
        };
        Self {
            game: journal.game.clone(),
            store: journal.store.clone(),
            instance_id: journal.instance_id.clone(),
            restored,
            changed,
            error,
            kept,
        }
    }
}

/// Put back the user files of this instance's finished swap session, if there is one and its game
/// is not running. A running game is left alone, and a journal that cannot be read or restored is
/// reported rather than called success. Game-free: the journal itself names the game and store.
/// The catch-up's report for a session journal that cannot be read: its game and store come from
/// its folder's name (`<game>_<store>`), and the error names the way out. `None` when the folder
/// name is not one Agora makes (then it is not a session folder at all).
fn unreadable_session(
    folder: &std::ffi::OsStr,
    instance_id: &str,
    journal_path: &Path,
    error: &str,
) -> Option<FinishedRestore> {
    let name = folder.to_str()?;
    let (game, store) = name.rsplit_once('_')?;
    // A name that is not `<game>_<store>` of valid ids is not a folder Agora made.
    let (game, store) = match (GameId::new(game), StoreId::new(store)) {
        (Ok(game), Ok(store)) => (game, store),
        _ => return None,
    };
    Some(FinishedRestore {
        error: Some(format!(
            "the user-files session journal {} cannot be used ({error}), so Agora cannot tell \
             whether it is this instance's session and put nothing back. Check it with `agora games \
             user-files status`, then `agora games user-files restore {} {}` (add --force only if \
             you are sure no game of it is running).",
            journal_path.display(),
            game,
            store
        )),
        game,
        store,
        instance_id: instance_id.to_string(),
        restored: 0,
        changed: 0,
        kept: Vec::new(),
    })
}

fn unreadable_root_catch_up(ctx: &Ctx, instance_id: &str, error: String) -> FinishedRestore {
    let (game, store) = match crate::game_instance::get_manifest(ctx, instance_id) {
        Ok(manifest) => {
            let store = crate::game_instance::recorded_store(&manifest)
                .unwrap_or_else(|| StoreId::new("unknown").expect("valid fallback store id"));
            (manifest.game, store)
        }
        Err(_) => (
            GameId::new("unknown").expect("valid fallback game id"),
            StoreId::new("unknown").expect("valid fallback store id"),
        ),
    };
    FinishedRestore {
        game,
        store,
        instance_id: instance_id.to_string(),
        restored: 0,
        changed: 0,
        error: Some(error),
        kept: Vec::new(),
    }
}

// Both the instance catch-up and the detached watcher restore only the journal
// they checked. The lock-protected restore checks its identity and liveness again.
fn restore_finished_journal(
    ctx: &Ctx,
    journal: &Journal,
) -> Result<Option<RestoreReport>, UserFilesError> {
    let Some(definition) = ctx.games.game(&journal.game) else {
        return Err(UserFilesError::Other(format!(
            "the game '{}' is not registered, so its user files could not be restored",
            journal.game
        )));
    };
    ctx.test_seams.user_files_recovery_checked();
    restore_checked_for_recovery(
        ctx,
        definition,
        &journal.store,
        &journal.envelope.operation_id,
        &journal.instance_id,
    )
}

fn needs_hand_for_run(
    path: &Path,
    journal: &Journal,
    view: &dyn process_identity::ProcessView,
    why: &str,
) -> String {
    if liveness_unknown(journal) {
        needs_hand_message(path, journal)
    } else if spawning_without_dead_process_with(journal, view) {
        spawning_needs_hand_message(path, journal)
    } else {
        uncertain_liveness_message(path, journal, why)
    }
}

pub fn restore_finished_for_instance(ctx: &Ctx, instance_id: &str) -> Option<FinishedRestore> {
    let root = ctx.paths.user_files_root();
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(unreadable_root_catch_up(
                ctx,
                instance_id,
                format!(
                    "the user-files folder {} cannot be listed ({error}), so whether this \
                     instance's files are still swapped in cannot be told; nothing was changed.",
                    root.display()
                ),
            ))
        }
    };
    // The first journal that cannot be used, reported only when no folder holds this instance's
    // session that restores: the order folders come in must not decide the answer.
    let mut unusable: Option<FinishedRestore> = None;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                if unusable.is_none() {
                    unusable = Some(unreadable_root_catch_up(
                        ctx,
                        instance_id,
                        format!(
                            "an entry of the user-files folder {} cannot be read ({error}), so \
                             whether this instance's files are still swapped in cannot be told; \
                             nothing was changed.",
                            root.display()
                        ),
                    ));
                }
                continue;
            }
        };
        let entry_path = entry.path();
        match presence_following(&entry_path) {
            Presence::Present(metadata) if metadata.is_dir() => {}
            Presence::Present(_) | Presence::Absent => continue,
            Presence::CantTell(why) => {
                if unusable.is_none() {
                    unusable = Some(
                        unreadable_session(
                            &entry.file_name(),
                            instance_id,
                            &entry_path,
                            &format!("cannot be examined ({why})"),
                        )
                        .unwrap_or_else(|| {
                            unreadable_root_catch_up(
                                ctx,
                                instance_id,
                                format!(
                                    "the user-files session folder {} cannot be examined ({why}), \
                                     so whether this instance's files are still swapped in cannot \
                                     be told; nothing was changed.",
                                    entry_path.display()
                                ),
                            )
                        }),
                    );
                }
                continue;
            }
        }
        let journal_path = entry_path.join("journal.json");
        match presence_following(&journal_path) {
            Presence::Present(_) => {}
            Presence::Absent => continue,
            Presence::CantTell(why) => {
                if unusable.is_none() {
                    unusable = Some(
                        unreadable_session(&entry.file_name(), instance_id, &journal_path, &why)
                            .unwrap_or_else(|| {
                                unreadable_root_catch_up(
                                    ctx,
                                    instance_id,
                                    format!(
                                        "the user-files journal {} cannot be examined ({why}), so \
                                         whether it is this instance's session cannot be told; \
                                         nothing was changed.",
                                        journal_path.display()
                                    ),
                                )
                            }),
                    );
                }
                continue;
            }
        }
        // A session folder with no journal holds no session. A journal that cannot be read or used
        // may be this instance's: its files were not put back, and the caller is told so (never
        // "nothing to do", which would read as a clean catch-up).
        let read = std::fs::read_to_string(&journal_path)
            .map_err(|error| {
                (
                    error.kind() == std::io::ErrorKind::NotFound,
                    error.to_string(),
                )
            })
            .and_then(|text| {
                parse_journal(&text, &journal_path).map_err(|error| (false, error.to_string()))
            });
        let journal = match read {
            Ok(journal) => journal,
            Err((true, _)) => continue,
            Err((false, error)) => {
                if unusable.is_none() {
                    unusable =
                        unreadable_session(&entry.file_name(), instance_id, &journal_path, &error);
                }
                continue;
            }
        };
        if journal.instance_id != instance_id {
            continue;
        }
        // A journal is only ever acted on at its own game and store's place: one in another
        // folder cannot be told apart from a copy, and its restore would read another journal.
        let canonical = ctx
            .paths
            .user_files_journal_path(journal.game.as_str(), journal.store.as_str());
        if canonical != journal_path {
            if unusable.is_none() {
                unusable = unreadable_session(
                    &entry.file_name(),
                    instance_id,
                    &journal_path,
                    &format!(
                        "it names {}/{}, whose journal is {}",
                        journal.game,
                        journal.store,
                        canonical.display()
                    ),
                );
            }
            continue;
        }
        let view = ctx.process_view();
        let outcome = match run_check(&journal, &*view) {
            process_identity::RunLiveness::Over => match restore_finished_journal(ctx, &journal) {
                Ok(Some(report)) => Ok(report),
                Ok(None) => continue,
                Err(error) => Err(error.to_string()),
            },
            process_identity::RunLiveness::Running(_)
            | process_identity::RunLiveness::IndeterminateRunning(_) => {
                return unusable;
            }
            process_identity::RunLiveness::NeedsHand(why) => {
                Err(needs_hand_for_run(&journal_path, &journal, &*view, &why))
            }
        };
        return Some(FinishedRestore::from_outcome(&journal, outcome));
    }
    unusable
}

/// Startup recovery over every user-files journal on disk: a session whose game is no longer
/// running has its files put back. A session that is still running (a live game or launch, in
/// this or another process) is left alone — that is a normal session, not interrupted work — and
/// a store whose lock another Agora process holds is skipped and reported rather than recovered
/// underneath the live operation. Returns `(actions, warnings)`; nothing is raised.
pub fn recover_finished_sessions(ctx: &Ctx) -> (Vec<String>, Vec<String>) {
    let mut actions = Vec::new();
    let mut warnings = Vec::new();
    let root = ctx.paths.user_files_root();
    // Only "not found" is "no sessions" (§32.13): a folder that cannot be listed, an entry that
    // cannot be read, or a session folder or journal that cannot be examined is a warning.
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (actions, warnings),
        Err(error) => {
            warnings.push(format!(
                "the user-files folder {} cannot be listed ({error}), so no session in it was \
                 checked",
                root.display()
            ));
            return (actions, warnings);
        }
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => dirs.push(entry.path()),
            Err(error) => warnings.push(format!(
                "an entry of the user-files folder {} cannot be read ({error}), so a session in \
                 it may not have been checked",
                root.display()
            )),
        }
    }
    dirs.sort();
    for dir in dirs {
        match presence_following(&dir) {
            Presence::Present(metadata) if metadata.is_dir() => {}
            // A file beside the session folders is not one.
            Presence::Present(_) | Presence::Absent => continue,
            Presence::CantTell(why) => {
                warnings.push(format!(
                    "the user-files session folder {} cannot be examined ({why}), so whether it \
                     holds a session cannot be told; it was left alone",
                    dir.display()
                ));
                continue;
            }
        }
        let journal_path = dir.join("journal.json");
        match presence_following(&journal_path) {
            Presence::Present(_) => {}
            Presence::Absent => continue,
            Presence::CantTell(why) => {
                warnings.push(format!(
                    "the user-files journal {} cannot be examined ({why}), so it was left alone",
                    journal_path.display()
                ));
                continue;
            }
        }
        // Fail closed on an unreadable journal: never read "cannot tell" as "nothing pending".
        let text = match std::fs::read_to_string(&journal_path) {
            Ok(text) => text,
            Err(e) => {
                warnings.push(format!(
                    "the user-files journal {} cannot be read ({e}), so it was left alone",
                    journal_path.display()
                ));
                continue;
            }
        };
        let journal = match parse_journal(&text, &journal_path) {
            Ok(journal) => journal,
            Err(e) => {
                warnings.push(format!("{e}, so it was left alone"));
                continue;
            }
        };
        // A journal is only acted on at its own game and store's place; the restore reads it there.
        let canonical = ctx
            .paths
            .user_files_journal_path(journal.game.as_str(), journal.store.as_str());
        if canonical != journal_path {
            warnings.push(format!(
                "the user-files journal {} names {}/{}, whose journal is {}, so it was left alone",
                journal_path.display(),
                journal.game,
                journal.store,
                canonical.display()
            ));
            continue;
        }
        let view = ctx.process_view();
        if matches!(
            run_check(&journal, &*view),
            process_identity::RunLiveness::Running(_)
                | process_identity::RunLiveness::IndeterminateRunning(_)
        ) {
            continue;
        }
        let Some(definition) = ctx.games.game(&journal.game) else {
            warnings.push(format!(
                "the user-files session of instance {} was left alone: its game '{}' is not registered",
                journal.instance_id, journal.game
            ));
            continue;
        };
        // Never wait on the lock at startup: another Agora may be mid-swap on this game and store.
        let locked_store = journal.store.clone();
        let lock = ctx.lock_manager.acquire_with_timeout(
            LockResource::GameUserFiles(journal.game.clone(), locked_store.clone()),
            "startup-recovery",
            std::time::Duration::ZERO,
            None,
        );
        let lock = match lock {
            Ok(lock) => lock,
            Err(error) => {
                warnings.push(format!(
                    "the user-files session of instance {} ({}/{}) was left alone: another Agora \
                     holds its lock right now ({error}). Nothing was changed.",
                    journal.instance_id, journal.game, journal.store
                ));
                continue;
            }
        };
        // Under the lock, re-read the journal: another process may have finished or changed it
        // between the directory scan and the lock. A journal that records no process identity
        // has unknown liveness, so it is reported as needing a hand, never recovered.
        let text = match std::fs::read_to_string(&journal_path) {
            Ok(text) => text,
            Err(e) => {
                warnings.push(format!(
                    "the user-files journal {} cannot be read ({e}), so it was left alone",
                    journal_path.display()
                ));
                continue;
            }
        };
        let journal = match parse_journal(&text, &journal_path) {
            Ok(journal) => journal,
            Err(e) => {
                warnings.push(format!("{e}, so it was left alone"));
                continue;
            }
        };
        // The one recovery decision first (§32.11): busy or needing a hand is reported, and
        // only then do the session's own liveness rules decide.
        match decide_session(
            ctx,
            &lock,
            &definition.id,
            &locked_store,
            &journal_path,
            &text,
            &journal,
            false,
        ) {
            Ok(true) => {}
            // Another process finished the session between the directory scan and the lock.
            Ok(false) => continue,
            Err(UserFilesError::CannotRestoreRunning { instance }) => {
                warnings.push(format!(
                    "the user-files session of instance {instance} ({}/{}) was left alone: it may \
                     still be going",
                    journal.game, journal.store
                ));
                continue;
            }
            Err(e) => {
                warnings.push(e.to_string());
                continue;
            }
        }
        match run_check(&journal, &*view) {
            process_identity::RunLiveness::Over => {}
            process_identity::RunLiveness::Running(_)
            | process_identity::RunLiveness::IndeterminateRunning(_) => {
                warnings.push(format!(
                    "the user-files session of instance {} ({}/{}) was left alone: it may still \
                     be going",
                    journal.instance_id, journal.game, journal.store
                ));
                continue;
            }
            process_identity::RunLiveness::NeedsHand(why) => {
                let msg = if liveness_unknown(&journal) {
                    needs_hand_message(&journal_path, &journal)
                } else if spawning_without_dead_process_with(&journal, &*view) {
                    spawning_needs_hand_message(&journal_path, &journal)
                } else {
                    uncertain_liveness_message(&journal_path, &journal, &why)
                };
                warnings.push(msg);
                continue;
            }
        }
        match restore_locked_recovery(ctx, &lock, definition, &journal.store) {
            Ok(report) => {
                actions.push(format!(
                    "Put back the user files of {} ({}) after the interrupted session of instance \
                     {} ({} file(s) restored).",
                    report.game,
                    report.store,
                    report.instance_id,
                    report.files.len()
                ));
                warnings.extend(report.kept);
            }
            // Another process finished the session between the directory scan and the lock.
            Err(UserFilesError::NoSession { .. }) => {}
            Err(UserFilesError::CannotRestoreRunning { instance }) => warnings.push(format!(
                "the user-files session of instance {instance} ({}/{}) was left alone: the game is still running",
                journal.game, journal.store
            )),
            Err(e) => warnings.push(format!(
                "the user-files session of instance {} ({}/{}) could not be put back: {e}",
                journal.instance_id, journal.game, journal.store
            )),
        }
    }
    (actions, warnings)
}

/// Restore user files, retrying while the game is still leaving the process table. A game that
/// stays alive for the whole `timeout` gets the normal `CannotRestoreRunning` refusal, so a
/// journal is never silently left swapped in. A Windows sharing violation is retried too: the
/// crashing game or a crash handler can still hold a file after its process is gone.
pub fn restore_retrying_while_running(
    ctx: &Ctx,
    definition: &GameDefinition,
    store: &StoreId,
    timeout: std::time::Duration,
) -> Result<RestoreReport, UserFilesError> {
    retry_while_running(timeout, || restore(ctx, definition, store))
}

/// The exact command that finishes a restore a launch or catch-up could not run.
pub fn restore_instruction(game: &str, store: &str) -> String {
    format!("agora games user-files restore {game} {store}")
}

/// The explicit restore command with its override flag, for a conflict that refuses without it
/// (both sides changed since the swap). Automatic startup recovery never forces.
pub fn restore_instruction_forced(game: &str, store: &str) -> String {
    format!("agora games user-files restore {game} {store} --force")
}

/// What a person is told when a restore did not finish. It names the error, says the files are
/// still the instance's, and gives the exact command. Never success.
pub fn restore_failure_message(reason: &str, game: &str, store: &str) -> String {
    format!(
        "the per-user files could not be restored ({reason}); they are still swapped in. Run `{}` once the game has closed.",
        restore_instruction(game, store)
    )
}

/// How many times a sharing violation is retried before the file is called locked for good. The
/// deadline still bounds the whole wait; this keeps a permanently held file from using all of it.
const SHARING_RETRIES: u32 = 50;

fn retry_while_running<T>(
    timeout: std::time::Duration,
    mut attempt: impl FnMut() -> Result<T, UserFilesError>,
) -> Result<T, UserFilesError> {
    let deadline = std::time::Instant::now() + timeout;
    let mut sharing_retries = 0;
    loop {
        match attempt() {
            Err(error) if std::time::Instant::now() < deadline && retryable_restore(&error) => {
                if sharing_violation(&error) {
                    sharing_retries += 1;
                    if sharing_retries > SHARING_RETRIES {
                        return Err(error);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            other => return other,
        }
    }
}

/// A session still being torn down can answer "running"; a file still held can answer with a
/// Windows sharing violation. Both are worth another look before the restore is called failed.
fn retryable_restore(error: &UserFilesError) -> bool {
    matches!(error, UserFilesError::CannotRestoreRunning { .. }) || sharing_violation(error)
}

fn sharing_violation(error: &UserFilesError) -> bool {
    let source = match error {
        UserFilesError::Io(source)
        | UserFilesError::Write { source, .. }
        | UserFilesError::Read { source, .. } => source,
        _ => return false,
    };
    is_sharing_violation(source)
}

#[cfg(windows)]
fn is_sharing_violation(error: &std::io::Error) -> bool {
    // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
    matches!(error.raw_os_error(), Some(32) | Some(33))
}

#[cfg(not(windows))]
fn is_sharing_violation(_error: &std::io::Error) -> bool {
    false
}

/// Clear the "starting" mark of a launch that will never spawn. The caller then restores its
/// files; a launch that failed must not leave the session counting as running.
///
/// This is for a caller that is not the launch itself (tests and recovery). A launch clears only
/// its own start with [`finish_starting_launch`].
pub fn finish_starting(ctx: &Ctx, game: &GameId, store: &StoreId) -> Result<(), UserFilesError> {
    let _lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(game.clone(), store.clone()),
        "finish-starting",
    )?;
    finish_starting_locked(ctx, game, store)
}

/// [`finish_starting`] for a caller that already holds the game/store user-files lock.
pub fn finish_starting_locked(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
) -> Result<(), UserFilesError> {
    let journal_path = ctx
        .paths
        .user_files_journal_path(game.as_str(), store.as_str());
    if !may_exist(&journal_path) {
        return Ok(());
    }
    let text = std::fs::read_to_string(&journal_path)?;
    let mut journal = parse_journal(&text, &journal_path)?;
    if journal.starting_launcher.is_some() || journal.spawning {
        journal.starting_launcher = None;
        journal.spawning = false;
        write_journal(&ctx.test_seams, &journal_path, &journal)?;
    }
    Ok(())
}

/// Clear the "starting" mark of `launch_id`, and only that launch. A launch whose spawn failed may
/// give up its own start; another launch's restore must not touch it. A journal that belongs to a
/// different launch, or has no matching id, is left exactly as it is.
pub fn finish_starting_launch(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
    launch_id: &str,
) -> Result<(), UserFilesError> {
    let _lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(game.clone(), store.clone()),
        "finish-starting-launch",
    )?;
    finish_starting_launch_locked(ctx, game, store, launch_id)
}

/// What [`clear_spawning_for_instance`] found and cleared.
pub(crate) struct ClearedUserFilesLaunch {
    pub cleared_spawning: bool,
    pub swapped_files: bool,
}

/// Outcome of [`clear_spawning_for_instance`].
pub(crate) enum ClearSpawningOutcome {
    Cleared(ClearedUserFilesLaunch),
    /// Positive live evidence was found, naming which process or job proved it.
    Live(String),
}

/// Clear an instance's stuck `spawning` / `starting_launcher` mark when the user vouches the game
/// is closed (`agora instance clear-launch`), refusing if there is positive live evidence in either
/// the user-files journal or the sibling tool-swap journal.
pub(crate) fn clear_spawning_for_instance(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
    instance_id: &str,
) -> Result<ClearSpawningOutcome, UserFilesError> {
    let _lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(game.clone(), store.clone()),
        "clear-launch",
    )?;
    let journal_path = ctx
        .paths
        .user_files_journal_path(game.as_str(), store.as_str());
    let Some(text) = read_journal(&journal_path)? else {
        return Ok(ClearSpawningOutcome::Cleared(ClearedUserFilesLaunch {
            cleared_spawning: false,
            swapped_files: false,
        }));
    };
    let mut journal = parse_journal(&text, &journal_path)?;
    if journal.instance_id != instance_id {
        return Ok(ClearSpawningOutcome::Cleared(ClearedUserFilesLaunch {
            cleared_spawning: false,
            swapped_files: false,
        }));
    }
    let view = ctx.process_view();
    if let Some(reason) = positive_live_evidence_reason(&journal, &*view) {
        return Ok(ClearSpawningOutcome::Live(format!(
            "the user-files session for '{instance_id}' ({game}/{store}) still has a live \
             process ({reason}); close it before clearing the launch state"
        )));
    }
    if let crate::game_tool_swap::SiblingSwapRun::Running(tool_instance) =
        crate::game_tool_swap::sibling_run_state(ctx, game, store)
    {
        return Ok(ClearSpawningOutcome::Live(format!(
            "a tool run for '{tool_instance}' ({game}/{store}) still has a running process; \
             close it before clearing the launch state"
        )));
    }
    let cleared_spawning = if journal.spawning || journal.starting_launcher.is_some() {
        journal.spawning = false;
        journal.starting_launcher = None;
        write_journal(&ctx.test_seams, &journal_path, &journal)?;
        true
    } else {
        false
    };
    Ok(ClearSpawningOutcome::Cleared(ClearedUserFilesLaunch {
        cleared_spawning,
        swapped_files: !journal.files.is_empty(),
    }))
}

/// [`restore_finished_for_instance`] / `keep_unverified_launch` helper...
pub fn finish_starting_launch_locked(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
    launch_id: &str,
) -> Result<(), UserFilesError> {
    let journal_path = ctx
        .paths
        .user_files_journal_path(game.as_str(), store.as_str());
    if !may_exist(&journal_path) {
        return Ok(());
    }
    let text = std::fs::read_to_string(&journal_path)?;
    let mut journal = parse_journal(&text, &journal_path)?;
    if journal.starting_launcher.is_none() && !journal.spawning {
        return Ok(());
    }
    if journal.launch_id.as_deref() != Some(launch_id) {
        return Err(UserFilesError::Other(
            "the per-user files were swapped in by a different launch, so this launch left them \
             in place"
                .to_string(),
        ));
    }
    journal.starting_launcher = None;
    journal.spawning = false;
    write_journal(&ctx.test_seams, &journal_path, &journal)?;
    Ok(())
}

/// A launch that started its game but could not record which process it is: the game may be
/// running on the swapped files, so they must not go back under it. Under the lock, the launch's
/// own "starting" mark (and only that launch's) becomes the spawning state, in one write: recovery
/// then needs a hand, and only the forced restore, where a person vouches nothing runs, puts the
/// files back. `Ok(false)` when there is no session (the game swaps no files).
pub fn keep_unverified_launch(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
    launch_id: &str,
) -> Result<bool, UserFilesError> {
    let _lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(game.clone(), store.clone()),
        "keep-unverified-launch",
    )?;
    let journal_path = ctx
        .paths
        .user_files_journal_path(game.as_str(), store.as_str());
    let text = match std::fs::read_to_string(&journal_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut journal = parse_journal(&text, &journal_path)?;
    if journal.launch_id.as_deref() != Some(launch_id) {
        return Err(UserFilesError::Other(
            "the per-user files were swapped in by a different launch, so this launch left them \
             in place"
                .to_string(),
        ));
    }
    journal.starting_launcher = None;
    journal.spawning = true;
    write_journal(&ctx.test_seams, &journal_path, &journal)?;
    Ok(true)
}

fn restore_journal_internal(
    ctx: &Ctx,
    definition: &GameDefinition,
    store: &StoreId,
    journal: &Journal,
    strict: bool,
    force: bool,
) -> Result<RestoreReport, UserFilesError> {
    // The journal was read from the requested game and store's place, under their lock. Its
    // payload and envelope must name the same game, store and lock before anything is touched:
    // every path below comes from the request, and a journal that disagrees is not this session's.
    let lock_name =
        LockResource::GameUserFiles(definition.id.clone(), store.clone()).lock_name()?;
    if journal.game != definition.id
        || journal.store != *store
        || journal.envelope.lock != lock_name
    {
        return Err(UserFilesError::Other(format!(
            "the user-files journal of {}/{} names the game '{}', the store '{}' and the lock '{}', \
             which do not all agree with it, so it was left as it is and nothing was changed. \
             Check it by hand",
            definition.id, store, journal.game, journal.store, journal.envelope.lock
        )));
    }

    let session_dir = ctx
        .paths
        .user_files_dir(definition.id.as_str(), store.as_str());
    let journal_path = ctx
        .paths
        .user_files_journal_path(definition.id.as_str(), store.as_str());
    let backup_dir = ctx
        .paths
        .user_files_backup_dir(definition.id.as_str(), store.as_str());

    // 1. Validate instance_id the way AppPaths does
    let instance_dir = ctx
        .paths
        .instance_dir(&journal.instance_id)
        .map_err(|e| UserFilesError::Other(e.to_string()))?;

    // 2. Applicable mappings for this store
    let applicable_mappings: Vec<&UserFileMapping> = definition
        .user_files
        .iter()
        .filter(|m| m.strategy == UserFileStrategy::JournaledSwap && m.applies_to_store(store))
        .collect();
    // A session that journaled no files has nothing whose real path needs resolving, so ending it
    // must not fail just because the Proton prefix (and its base record) is unavailable.
    let prefix = if journal.files.is_empty() {
        None
    } else {
        crate::game_instance::proton_prefix_for_store_checked(
            ctx,
            &journal.instance_id,
            &journal.store,
        )
        .map_err(|e| UserFilesError::Other(e.to_string()))?
    };

    // 3. Pre-validate all journal entries BEFORE modifying or deleting any file on disk.
    // "A journal entry whose instance_path matches no mapping for that store,
    // or whose recorded real_path differs from the derived one (case-insensitive),
    // makes restore refuse, keep the journal and change nothing."
    struct ValidatedEntry {
        index: usize,
        file: JournaledFile,
        instance_path: RelPath,
        original_sha256: Option<String>,
        destination: RestoreDestination,
        state: FileState,
        existed: bool,
    }

    let mut journal = journal.clone();
    let mut validated_entries = Vec::with_capacity(journal.files.len());

    for (i, file) in journal.files.iter().enumerate() {
        let mapping = applicable_mappings
            .iter()
            .find(|m| m.instance_path == file.instance_path);
        let Some(mapping) = mapping else {
            return Err(UserFilesError::Other(format!(
                "journal entry instance_path '{}' matches no mapping for store '{}'",
                file.instance_path.as_str(),
                journal.store
            )));
        };

        let destination = restore_destination(
            file,
            mapping,
            prefix.as_deref(),
            &instance_dir,
            &backup_dir,
            i,
        )?;

        if let Some(ref bp) = file.backup_path {
            if !paths_eq_case_insensitive(bp, &destination.backup) {
                return Err(UserFilesError::Other(format!(
                    "journal backup path '{:?}' does not match expected backup index path '{:?}'",
                    bp, destination.backup
                )));
            }
        }
        if let Some(ref tp) = file.temp_backup_path {
            let expected_tmp = destination.backup.with_extension("tmp");
            if !paths_eq_case_insensitive(tp, &expected_tmp) {
                return Err(UserFilesError::Other(format!(
                    "journal temp backup path '{:?}' does not match expected temp backup path '{:?}'",
                    tp, expected_tmp
                )));
            }
        }

        // A backup on disk only counts when this entry actually recorded an original file
        // (existed, original_sha256, or backup_path); an unrelated file sitting at backup/<index>
        // for an originally-absent entry must never flip `existed` to true or block restore.
        let may_have_backup =
            file.existed || file.original_sha256.is_some() || file.backup_path.is_some();
        let has_backup = may_have_backup && file_presence(&destination.backup, "the backup")?;
        let existed = file.existed || has_backup || file.original_sha256.is_some();
        // Resolving the present destinations also proves their parents resolve. An absent backup
        // has nothing to resolve and is harmless.
        if has_backup {
            resolved_destination(&destination.backup, "the backup")?;
        }
        if file_presence(&destination.instance_copy, "the instance copy")? {
            resolved_destination(&destination.instance_copy, "the instance copy")?;
        }

        let real_bytes = read_recovery_file(&destination.real, "user file")?;
        let real_hash = real_bytes.as_ref().map(|bytes| hash_bytes(bytes));
        let backup_hash = if has_backup {
            read_recovery_file(&destination.backup, "backup")?.map(|bytes| hash_bytes(&bytes))
        } else {
            None
        };
        // The restore moves no bytes for this entry when the real file already holds the
        // original or the backup's bytes: the entry is then only marked restored.
        let real_is_original = file.original_sha256.as_deref().is_some()
            && real_hash.as_deref() == file.original_sha256.as_deref();
        let real_matches_backup = real_hash.is_some() && real_hash == backup_hash;

        // The one destination is compared fully resolved against where it resolved at swap time.
        // `destination.real_resolved` never appends names onto an unresolved parent: a missing
        // parent was can't-tell and already stopped above. A final link that no longer resolves is
        // a changed (or broken) link, not a deleted file.
        let resolution_ok = match &file.real_resolved_path {
            Some(recorded) => {
                let full_resolves = std::fs::canonicalize(&destination.real).is_ok();
                if symlink_target(&destination.real).is_some() && !full_resolves {
                    false
                } else {
                    paths_eq_exact(recorded, &destination.real_resolved)
                }
            }
            None => {
                // A legacy journal recorded no resolved path, so nothing proves the real path
                // still resolves where the swap read it — an ancestor could have been replaced
                // by a link while the final component stays an ordinary file. Fail closed on
                // any entry whose restore would write; only entries that move no bytes (already
                // restored, the real file already holding the original or the backup's bytes,
                // or a not-swapped entry with nothing to remove) may proceed.
                if symlink_target(&file.real_path).is_some() {
                    false
                } else {
                    file.restored
                        || real_is_original
                        || real_matches_backup
                        || (file_state(file) != FileState::Swapped
                            && !has_backup
                            && !(real_hash.as_deref() == Some(file.written_sha256.as_str())
                                && !file.written_sha256.is_empty()))
                }
            }
        };
        if !resolution_ok {
            let recorded = match &file.real_resolved_path {
                Some(recorded) => format!(
                    "resolved to '{}' at the swap and to '{}' now",
                    recorded.display(),
                    destination.real_resolved.display()
                ),
                None => "the journal records no resolved path for it (a journal from before \
                         resolved paths were recorded)"
                    .to_string(),
            };
            // A legacy journal that cannot prove the resolution refuses any write; name the
            // backup too, so the report says where every copy is.
            let backup_note = if file.real_resolved_path.is_none() && has_backup {
                format!(
                    "; its backup '{}' was left in place",
                    destination.backup.display()
                )
            } else {
                String::new()
            };
            return Err(UserFilesError::Other(format!(
                "the user file '{}' cannot be verified to still resolve where the journal records \
                 ({}{}); Agora did not write through it and changed nothing. Check the links by \
                 hand, then put the files back with `{}`",
                file.real_path.display(),
                recorded,
                backup_note,
                restore_instruction(journal.game.as_str(), journal.store.as_str())
            )));
        }

        // Three-way check, before anything is modified: when the journal records the swap as
        // done, both the real file and the instance's copy are compared against what the
        // session wrote. When BOTH changed since the swap, recovery cannot tell whose bytes are
        // the ones to keep, so it overwrites neither: the real file's current bytes are kept as
        // a clearly named conflict copy next to the instance's copy, and the restore stops and
        // asks for a hand. Only when at most one side changed may bytes move — and equal bytes
        // on both sides count as unambiguous only when the two paths are provably DIFFERENT
        // files: if the instance copy is a link to the real file (or a hard link to it), both
        // sides read the same changed bytes, and putting the backup over the shared target
        // would lose the edit, so that is a needs-a-hand case too.
        //
        // For an originally-absent entry (`!existed`), this check applies only when Agora created
        // the real file during this session and it is not a symlink: otherwise the player's own
        // file or link is left in place.
        if !file.restored
            && file_state(file) == FileState::Swapped
            && !real_is_original
            && !real_matches_backup
            && (existed || (file.created && symlink_target(&destination.real).is_none()))
        {
            let real_changed = real_hash
                .as_deref()
                .is_some_and(|hash| hash != file.written_sha256.as_str());
            let instance_bytes = read_recovery_file(&destination.instance_copy, "instance copy")?;
            let instance_hash = instance_bytes.as_ref().map(|bytes| hash_bytes(bytes));
            let instance_changed = instance_hash
                .as_deref()
                .is_some_and(|hash| hash != file.written_sha256.as_str());
            if real_changed
                && instance_changed
                && (real_hash != instance_hash
                    || !provably_distinct_files(&destination.real, &destination.instance_copy))
            {
                let real_bytes = real_bytes.clone().expect("read changed bytes above");
                let real_hash = real_hash.expect("hashed above");
                // The forced restore is about to overwrite the instance's independently edited
                // copy, so that is the version to archive. Without the override nothing is
                // overwritten and the real file's current bytes are the ones worth naming.
                let (archived_bytes, archive_hash) = if force {
                    // Force may overwrite only after archiving the displaced bytes. Those bytes
                    // were read above; if they could not be read we already stopped.
                    let instance_bytes = instance_bytes.expect("read changed instance bytes above");
                    let instance_hash = hash_bytes(&instance_bytes);
                    (instance_bytes, instance_hash)
                } else {
                    (real_bytes.to_vec(), real_hash.clone())
                };
                let conflict_path = destination.instance_copy.with_file_name(format!(
                    "{}.agora-conflict-{}",
                    destination
                        .instance_copy
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("file"),
                    &archive_hash[..8]
                ));
                let conflict_path = write_conflict_file(&conflict_path, &archived_bytes)?;
                // The explicit restore command's override (`--force`) writes the conflict
                // copy first (done above) and then restores; automatic recovery never does.
                if !force {
                    return Err(UserFilesError::Conflict(format!(
                        "the user file '{}' and the instance's copy '{}' both changed since \
                         the swap, so neither was overwritten: the real file's current bytes \
                         were kept as '{}'. Check both by hand, then put the files back \
                         with `{}`",
                        destination.real.display(),
                        destination.instance_copy.display(),
                        conflict_path.display(),
                        restore_instruction_forced(journal.game.as_str(), journal.store.as_str())
                    )));
                }
            }
        }

        // Strict mode is crash recovery, not a human at the restore command: a file Agora
        // created during the session (no original existed) is deleted only when both its
        // recorded identity and its content still match what the session created and wrote. If
        // either its identity or its bytes changed, recovery leaves the file and the instance's
        // copy untouched, keeps the journal, and asks for a hand (the explicit ordinary restore
        // command is the override).
        if strict
            && !existed
            && file.created
            && file_state(file) == FileState::Swapped
            && symlink_target(&destination.real).is_none()
        {
            if let Some(bytes) = &real_bytes {
                if !proven_created_by_agora(file, &destination.real)
                    || hash_bytes(bytes) != file.written_sha256
                {
                    return Err(UserFilesError::Other(format!(
                        "the user file '{}' changed since the swap (it does not match what the \
                         session wrote), so recovery left it and the instance's copy '{}' exactly \
                         as they are and changed nothing. Check the file by hand, then run `{}`",
                        destination.real.display(),
                        destination.instance_copy.display(),
                        restore_instruction(journal.game.as_str(), journal.store.as_str())
                    )));
                }
            }
        }

        // Every backup this restore will need is proven now, before the first file goes back, so
        // a bad backup for a later file cannot stop the restore after an earlier one moved.
        if !file.restored && !real_is_original && !real_matches_backup {
            if file_state(file) == FileState::Swapped {
                if existed {
                    prove_backup(
                        &destination,
                        file.original_sha256.as_deref(),
                        backup_hash.as_deref(),
                    )?;
                }
            } else if has_backup {
                return Err(unmatched_backup(&destination));
            }
        }

        validated_entries.push(ValidatedEntry {
            index: i,
            file: file.clone(),
            instance_path: mapping.instance_path.clone(),
            original_sha256: file.original_sha256.clone(),
            destination,
            state: file_state(file),
            existed,
        });
    }

    // Everything is validated and nothing is changed yet: the journal says the files are going
    // back, under the lock this restore holds, before the first one moves. The restore is this
    // process's work from here on, so the record names it as the writer: a session swapped in by
    // a desktop that is still open must not read as that desktop's restore if this one dies.
    journal.envelope.state = SessionState::Restoring;
    journal.envelope.writer = process_identity::capture_self();
    write_journal(&ctx.test_seams, &journal_path, &journal)?;
    let mut kept = Vec::new();

    // 4. Restore trusts only what it can prove. A backup is written only when its hash equals the
    // journal's recorded original. A real file that still holds that original never changed (or was
    // already put back): it and the instance copy are left alone. A torn or unverifiable backup is
    // never written over anything; the entry is reported with both paths and everything is kept.
    let mut restored_files = Vec::new();

    for entry in &validated_entries {
        if entry.file.restored {
            continue;
        }

        let real_bytes = read_recovery_file(&entry.destination.real, "user file")?;
        let real_hash = real_bytes.as_ref().map(|bytes| hash_bytes(bytes));
        let backup_bytes = if entry.existed || entry.file.backup_path.is_some() {
            read_recovery_file(&entry.destination.backup, "backup")?
        } else {
            None
        };
        let backup_hash = backup_bytes.as_ref().map(|bytes| hash_bytes(bytes));
        let fallback_backup =
            (entry.existed && entry.original_sha256.is_some() && entry.file.backup_path.is_none())
                .then_some(entry.destination.backup.as_path());

        // The real file still holding the recorded original means the swap never changed it (or an
        // earlier run already restored it). With no recorded hash, a backup byte-identical to the
        // real file proves the same thing.
        let real_is_original = entry.original_sha256.is_some()
            && real_hash.as_deref() == entry.original_sha256.as_deref();
        let real_matches_backup =
            real_hash.is_some() && backup_hash.is_some() && real_hash == backup_hash;

        // By design: a session that ends on exactly the player's original bytes has no changed
        // bytes to save, so the instance copy is left as it was.
        if real_is_original || real_matches_backup {
            let mut scratch = Vec::new();
            let _ = cleanup_entry_backups(&entry.file, fallback_backup, &mut scratch);
            journal.files[entry.index].restored = true;
            write_journal(&ctx.test_seams, &journal_path, &journal)?;
            restored_files.push(RestoredFile {
                real_path: entry.destination.real.clone(),
                instance_path: entry.instance_path.clone(),
                changed: false,
                original_sha256: entry.original_sha256.clone(),
                final_sha256: real_hash,
            });
            continue;
        }

        if entry.state != FileState::Swapped {
            // The journal records that no write reached the real file. A backup that matches it was
            // already handled; one that does not may be the only copy of the player's file, so it
            // is kept and reported instead of removed.
            if (entry.existed || entry.file.backup_path.is_some())
                && file_presence(&entry.destination.backup, "the backup")?
            {
                return Err(unmatched_backup(&entry.destination));
            }
            // A stop between Agora's write and the "swapped" mark leaves a file with the bytes
            // Agora meant to write under a journal that says no swap happened. Nothing proves
            // Agora made it: the player or the game may have made the same bytes before Agora's
            // write. It is kept where it is, and the restore says so.
            if file_presence(&entry.destination.real, "the user file")?
                && !entry.file.written_sha256.is_empty()
                && real_hash.as_deref() == Some(entry.file.written_sha256.as_str())
            {
                kept.push(format!(
                    "'{}' holds the bytes Agora meant to write, but the journal never recorded \
                     Agora writing it, so it may be the player's or the game's; it was left in place",
                    entry.destination.real.display()
                ));
            }
            let mut scratch = Vec::new();
            let _ = cleanup_entry_backups(&entry.file, fallback_backup, &mut scratch);
            journal.files[entry.index].restored = true;
            write_journal(&ctx.test_seams, &journal_path, &journal)?;
            continue;
        }

        // Agora's own writes are atomic (a temp file renamed over the target), so a real file that
        // differs from what Agora wrote is a real change by the game, including a shorter file the
        // game emptied or trimmed. It is kept as the instance's copy; a torn write cannot be told
        // from a game edit by looking at a prefix, and guessing wrongly throws the game's change away.

        if entry.existed {
            // Proven before the first put-back; read again here under the same lock.
            prove_backup(
                &entry.destination,
                entry.original_sha256.as_deref(),
                backup_hash.as_deref(),
            )?;

            // The session's saved copy is the game's changed file, and only when the game changed
            // it from what Agora wrote.
            if let Some(current) = &real_bytes {
                if real_hash.as_deref() != Some(entry.file.written_sha256.as_str()) {
                    if let Some(parent) = entry.destination.instance_copy.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    write_user_file(&entry.destination.instance_copy, current)?;
                }
            }

            let backup_bytes = backup_bytes.expect("checked above");
            if let Some(parent) = entry.destination.real.parent() {
                std::fs::create_dir_all(parent)?;
            }
            write_user_file(&entry.destination.real, &backup_bytes)?;
        } else if symlink_target(&entry.destination.real).is_some() {
            kept.push(format!(
                "'{}' is a symbolic link rather than a file created by Agora, so it was left in place",
                entry.destination.real.display()
            ));
            journal.files[entry.index].restored = true;
            write_journal(&ctx.test_seams, &journal_path, &journal)?;
            continue;
        } else if let Some(current) = &real_bytes {
            if !entry.file.created {
                kept.push(format!(
                    "'{}' was not created by Agora, so it was left in place",
                    entry.destination.real.display()
                ));
                journal.files[entry.index].restored = true;
                write_journal(&ctx.test_seams, &journal_path, &journal)?;
                continue;
            }
            if strict
                && (!proven_created_by_agora(&entry.file, &entry.destination.real)
                    || real_hash.as_deref() != Some(entry.file.written_sha256.as_str()))
            {
                return Err(UserFilesError::Other(format!(
                    "the user file '{}' changed since the swap (it does not match what the \
                     session wrote), so recovery left it and the instance's copy '{}' exactly \
                     as they are and changed nothing. Check the file by hand, then run `{}`",
                    entry.destination.real.display(),
                    entry.destination.instance_copy.display(),
                    restore_instruction(journal.game.as_str(), journal.store.as_str())
                )));
            }
            // Agora created the file during this session: save changed bytes to the instance copy
            // first (even if the game replaced the file via an atomic save with a new identity),
            // then remove the real file. Strict recovery only reaches here when identity and bytes
            // still match what Agora created.
            if real_hash.as_deref() != Some(entry.file.written_sha256.as_str()) {
                if let Some(parent) = entry.destination.instance_copy.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                write_user_file(&entry.destination.instance_copy, current)?;
            }
            std::fs::remove_file(&entry.destination.real)?;
        }

        let final_sha256 = read_recovery_file(&entry.destination.real, "user file")?
            .map(|bytes| hash_bytes(&bytes));

        // Record the entry before its backup can go, so a stop from here on does not restore it a
        // second time.
        journal.files[entry.index].restored = true;
        write_journal(&ctx.test_seams, &journal_path, &journal)?;
        let mut scratch = Vec::new();
        let _ = cleanup_entry_backups(&entry.file, fallback_backup, &mut scratch);

        restored_files.push(RestoredFile {
            real_path: entry.destination.real.clone(),
            instance_path: entry.instance_path.clone(),
            changed: real_hash != entry.original_sha256,
            original_sha256: entry.original_sha256.clone(),
            final_sha256,
        });
    }

    // Every file is back. Only the backups the journal records as created go, proven by identity
    // (or original hash for legacy entries); anything else in the folder is not Agora's to remove.
    // The journal goes only once every recorded backup is removed: one that fails to remove keeps
    // the journal, so the next restore finishes the cleanup.
    let mut cleanup_failed = false;
    for entry in &validated_entries {
        let fallback_backup =
            (entry.existed && entry.original_sha256.is_some() && entry.file.backup_path.is_none())
                .then_some(entry.destination.backup.as_path());
        if cleanup_entry_backups(&entry.file, fallback_backup, &mut kept) {
            cleanup_failed = true;
        }
    }
    let _ = std::fs::remove_dir(&backup_dir);
    if !matches!(probe(&backup_dir), Probe::Absent) && !cleanup_failed {
        kept.push(format!(
            "'{}' holds files the journal does not list; they were left in place",
            backup_dir.display()
        ));
    }
    if cleanup_failed {
        kept.push(format!(
            "the journal '{}' was kept so the next restore finishes the cleanup",
            journal_path.display()
        ));
    } else {
        match std::fs::remove_file(&journal_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => kept.push(format!(
                "the journal '{}' could not be removed ({error}); the next restore removes it",
                journal_path.display()
            )),
        }
        let _ = std::fs::remove_dir(&session_dir);
    }

    Ok(RestoreReport {
        game: journal.game.clone(),
        store: journal.store.clone(),
        instance_id: journal.instance_id.clone(),
        files: restored_files,
        kept,
    })
}

/// A backup the restore will write back is proven first: the journal recorded the original's
/// hash, the backup is there, and its bytes hash to that original. Anything else stops the restore
/// with every copy where it is.
fn prove_backup(
    destination: &RestoreDestination,
    original: Option<&str>,
    backup_hash: Option<&str>,
) -> Result<(), UserFilesError> {
    let Some(original) = original else {
        return Err(UserFilesError::Other(format!(
            "the backup '{}' of the user file '{}' cannot be verified: the journal has no original hash; both were left in place",
            destination.backup.display(),
            destination.real.display()
        )));
    };
    let Some(backup_hash) = backup_hash else {
        return Err(UserFilesError::Other(format!(
            "the backup '{}' of the user file '{}' is missing; the file and the journal were left in place",
            destination.backup.display(),
            destination.real.display()
        )));
    };
    if backup_hash != original {
        return Err(UserFilesError::HashMismatch {
            path: destination.backup.clone(),
            real_path: destination.real.clone(),
            expected: original.to_string(),
            actual: backup_hash.to_string(),
        });
    }
    Ok(())
}

/// A backup of a file the journal records no swap for, that does not match the real file: it may
/// be the only copy of the player's file, so the restore stops and keeps both.
fn unmatched_backup(destination: &RestoreDestination) -> UserFilesError {
    UserFilesError::Other(format!(
        "the user file '{}' does not match its backup '{}', and the journal records no swap; both were left in place",
        destination.real.display(),
        destination.backup.display()
    ))
}

fn proven_created_by_agora(file: &JournaledFile, real_path: &Path) -> bool {
    if !file.created {
        return false;
    }
    let Some(expected) = file.created_identity else {
        return false;
    };
    if symlink_target(real_path).is_some() {
        return false;
    }
    crate::game_base::get_file_identity(real_path) == Some(expected)
}

/// Remove the backup files this journal entry actually recorded (`backup_path` / `temp_backup_path`,
/// or `fallback_backup` for an entry whose swap crashed after renaming its verified backup and
/// before writing `backup_path`). Returns `true` if a removal failed with an I/O error so the
/// journal must be kept for retry.
fn cleanup_entry_backups(
    file: &JournaledFile,
    fallback_backup: Option<&Path>,
    kept: &mut Vec<String>,
) -> bool {
    let mut failed = false;
    if let Some(ref bp) = file.backup_path {
        if remove_recorded_backup(
            bp,
            file.backup_identity,
            file.original_sha256.as_deref(),
            kept,
        ) {
            failed = true;
        }
    } else if let Some(bp) = fallback_backup {
        if remove_recorded_backup(bp, None, file.original_sha256.as_deref(), kept) {
            failed = true;
        }
    }
    if let Some(ref tp) = file.temp_backup_path {
        if remove_recorded_backup(tp, file.temp_backup_identity, None, kept) {
            failed = true;
        }
    }
    failed
}

/// Remove one recorded backup file only if it is a plain file whose identity matches
/// `recorded_identity` (or for a legacy entry without `recorded_identity`, whose bytes match
/// `original_sha256`). Returns `true` when an OS error prevents removal so cleanup keeps the
/// journal.
fn remove_recorded_backup(
    path: &Path,
    recorded_identity: Option<crate::game_base::FileIdentity>,
    original_sha256: Option<&str>,
    kept: &mut Vec<String>,
) -> bool {
    match probe(path) {
        Probe::Absent => false,
        Probe::CantTell(error) => {
            kept.push(format!(
                "the backup '{}' could not be examined ({error}), so it was left in place",
                path.display()
            ));
            true
        }
        Probe::Present(kind) if kind != agora_game_api::PresentKind::File => {
            kept.push(format!(
                "'{}' is not a plain backup file created by Agora, so it was left in place",
                path.display()
            ));
            false
        }
        Probe::Present(_) => {
            let proven = match recorded_identity {
                Some(expected) => crate::game_base::get_file_identity(path) == Some(expected),
                None => match original_sha256 {
                    Some(expected_hash) => match std::fs::read(path) {
                        Ok(bytes) => hash_bytes(&bytes) == expected_hash,
                        Err(_) => false,
                    },
                    None => false,
                },
            };
            if !proven {
                kept.push(format!(
                    "'{}' could not be proven to be a backup Agora created, so it was left in place",
                    path.display()
                ));
                return false;
            }
            match std::fs::remove_file(path) {
                Ok(()) => false,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => {
                    kept.push(format!(
                        "the backup '{}' could not be removed ({error})",
                        path.display()
                    ));
                    true
                }
            }
        }
    }
}

/// Record a launched process identity into the session journal.
pub fn record_process(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
    identity: ProcessIdentity,
) -> Result<(), UserFilesError> {
    let _lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(game.clone(), store.clone()),
        "record-process",
    )?;
    record_process_locked(ctx, game, store, identity)
}

/// A direct launch's process and, on Unix, the group its children may still run in.
pub(crate) fn record_launched_process(
    ctx: &Ctx,
    instance_id: &str,
    game: &GameId,
    store: &StoreId,
    launched: &crate::game_launch::LaunchedGame,
) {
    let record = || -> Result<(), UserFilesError> {
        let _lock = ctx.lock_manager.acquire(
            LockResource::GameUserFiles(game.clone(), store.clone()),
            "record-process",
        )?;
        record_process_with_group_locked(
            ctx,
            game,
            store,
            launched.identity.clone(),
            launched.own_group,
        )
    };
    if let Err(error) = record() {
        let line = format!("Could not record the game in the user-files journal: {error}");
        if let Err(error) = crate::game_instance::append_launch_log(ctx, instance_id, &line) {
            eprintln!("{line}. Could not write the launch log: {error}");
        }
    }
}

/// [`record_process`] for a caller that already holds the game/store user-files lock.
pub fn record_process_locked(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
    identity: ProcessIdentity,
) -> Result<(), UserFilesError> {
    record_process_with_group_locked(ctx, game, store, identity, None)
}

/// Record a launched process identity and its optional Unix process group (`LaunchedGame.own_group`)
/// under the game/store user-files lock.
pub(crate) fn record_process_with_group_locked(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
    identity: ProcessIdentity,
    process_group: Option<u32>,
) -> Result<(), UserFilesError> {
    let journal_path = ctx
        .paths
        .user_files_journal_path(game.as_str(), store.as_str());
    if !journal_path.exists() {
        // A launch that swapped files in must have a journal. A missing one means the launch this
        // record belongs to never swapped anything: that is not a success, it is a session nobody
        // can account for.
        return Err(UserFilesError::NoSession {
            game: game.clone(),
            store: store.clone(),
        });
    }

    let text = std::fs::read_to_string(&journal_path)?;
    let mut journal = parse_journal(&text, &journal_path)?;
    journal.processes.push(identity);
    if let Some(group) = process_group {
        if !journal.process_groups.contains(&group) {
            journal.process_groups.push(group);
        }
    }
    // The game now has an identity that says whether it is alive; the launcher mark is done, and
    // the spawn is recorded, so the spawning window is over.
    journal.starting_launcher = None;
    journal.spawning = false;
    write_journal(&ctx.test_seams, &journal_path, &journal)?;
    Ok(())
}

/// Mark a launch's own journal as about to spawn its child, written durably before spawning.
/// `Ok(false)` when there is no session (no user-file mappings).
pub fn mark_spawning_for_launch(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
    launch_id: &str,
) -> Result<bool, UserFilesError> {
    let _lock = ctx.lock_manager.acquire(
        LockResource::GameUserFiles(game.clone(), store.clone()),
        "mark-spawning-launch",
    )?;
    let journal_path = ctx
        .paths
        .user_files_journal_path(game.as_str(), store.as_str());
    let text = match std::fs::read_to_string(&journal_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut journal = parse_journal(&text, &journal_path)?;
    if journal.launch_id.as_deref() != Some(launch_id) {
        return Err(UserFilesError::Other(
            "the per-user files were swapped in by a different launch, so this launch could not \
             record its spawn intent"
                .to_string(),
        ));
    }
    if !journal.spawning {
        journal.spawning = true;
        // A VFS fallback cleared the previous intent before re-deploying.
        if journal.starting_launcher.is_none() {
            journal.starting_launcher = process_identity::capture_self();
        }
        write_journal(&ctx.test_seams, &journal_path, &journal)?;
    }
    Ok(true)
}

/// Mark the session as spawning a tool, written (durably) before the spawn. For a caller that
/// already holds the game/store user-files lock. While the mark is set and no recorded process
/// is provably dead, automatic recovery treats the session as needing a hand (see
/// [`spawning_without_dead_process`]); [`record_process_locked`] clears it.
pub fn mark_spawning_locked(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
) -> Result<(), UserFilesError> {
    let journal_path = ctx
        .paths
        .user_files_journal_path(game.as_str(), store.as_str());
    // Only "not found" means there is no session to mark (§32.13): a journal that cannot be
    // examined is an error, never a reason to skip the mark recovery relies on.
    let text = match std::fs::read_to_string(&journal_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut journal = parse_journal(&text, &journal_path)?;
    if !journal.spawning {
        journal.spawning = true;
        write_journal(&ctx.test_seams, &journal_path, &journal)?;
    }
    Ok(())
}

/// Inspect the status of a user-file session for a game and store. An unreadable journal is an
/// error, never "no session": launching over it would have to guess what it holds.
pub fn status(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
) -> Result<Option<SessionStatus>, UserFilesError> {
    let journal_path = ctx
        .paths
        .user_files_journal_path(game.as_str(), store.as_str());
    if !may_exist(&journal_path) {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&journal_path).map_err(|e| {
        UserFilesError::Other(format!(
            "the user-files journal {} cannot be read: {e}",
            journal_path.display()
        ))
    })?;
    let journal = parse_journal(&text, &journal_path)?;
    let running = is_session_running_with(&journal, &*ctx.process_view());
    Ok(Some(SessionStatus {
        instance: journal.instance_id,
        running,
        files: journal.files,
    }))
}

/// The parts of a session a stop needs: when it began, where the game runs from, and the process
/// identities the launch recorded. Reading is the same fail-closed read `status` does.
#[derive(Debug, Clone)]
pub struct SessionDetails {
    pub instance: String,
    pub running: bool,
    /// The launcher that swapped these files in is alive and has not recorded the game's process:
    /// a launch that never finished starting. Something holds the session, but nothing proves a
    /// game is running, so a refusal must not tell the player to close one.
    pub starting: bool,
    pub created_at: String,
    pub running_from: PathBuf,
    pub processes: Vec<ProcessIdentity>,
    pub process_groups: Vec<u32>,
    pub starting_launcher: Option<ProcessIdentity>,
    pub spawning: bool,
}

/// Read a session's details. An unreadable journal is an error, never "no session".
pub fn details(
    ctx: &Ctx,
    game: &GameId,
    store: &StoreId,
) -> Result<Option<SessionDetails>, UserFilesError> {
    let journal_path = ctx
        .paths
        .user_files_journal_path(game.as_str(), store.as_str());
    let Some(text) = read_journal(&journal_path)? else {
        return Ok(None);
    };
    let journal = parse_journal(&text, &journal_path)?;
    let view = ctx.process_view();
    let running_apart_from_starting = session_running_apart_from_starting_with(&journal, &*view);
    // A launch the player cannot close: only the launcher that was about to spawn the game is still
    // alive, or the session recorded an unresolved spawn intent (`spawning` with no provably dead
    // process), and nothing in the journal records the game itself.
    let starting = !running_apart_from_starting
        && (starting_launcher_verifies_with(&journal, &*view)
            || spawning_without_dead_process_with(&journal, &*view));
    Ok(Some(SessionDetails {
        instance: journal.instance_id,
        running: running_apart_from_starting || starting,
        starting,
        created_at: journal.created_at,
        running_from: journal.running_from,
        processes: journal.processes,
        process_groups: journal.process_groups,
        starting_launcher: journal.starting_launcher,
        spawning: journal.spawning,
    }))
}

/// The journal's text, when there is one.
///
/// [`probe`] decides, not `Path::exists`: `exists()` is false for an access denial or a Windows
/// sharing violation too, and reading that as "no journal" is what let the activity answer say
/// `Idle` — and a mutation proceed — while a session's records could not be examined
/// (MASTER_SPEC §32.13).
fn read_journal(path: &Path) -> Result<Option<String>, UserFilesError> {
    journal_text(probe(path), path)
}

/// What a probe of the journal path means: absent, or the journal's text. Only `Absent` is "no
/// session"; `CantTell` is an error, because whether a session is running is then unknown.
fn journal_text(probe_answer: Probe, path: &Path) -> Result<Option<String>, UserFilesError> {
    match probe_answer {
        Probe::Absent => Ok(None),
        Probe::Present(_) => match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            // A competing restore can remove the journal between the probe and the read.
            // Check again so a dangling link still reports a read error.
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && probe(path).is_absent() =>
            {
                Ok(None)
            }
            Err(error) => Err(UserFilesError::Other(format!(
                "the user-files journal {} cannot be read: {error}",
                path.display()
            ))),
        },
        Probe::CantTell(error) => Err(UserFilesError::Other(format!(
            "the user-files journal {} cannot be examined ({error}), so whether a session is \
             running cannot be told",
            path.display()
        ))),
    }
}

/// List active/recoverable user-file sessions across all games, optionally filtered.
pub fn list_statuses(
    ctx: &Ctx,
    filter_game: Option<&GameId>,
) -> Result<Vec<(GameId, StoreId, SessionStatus)>, UserFilesError> {
    let root = ctx.paths.user_files_root();
    let mut results = Vec::new();
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(results),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if !std::fs::metadata(&path)?.is_dir() {
            continue;
        }
        let journal_path = path.join("journal.json");
        let Some(text) = read_journal(&journal_path)? else {
            continue;
        };
        let journal = parse_journal(&text, &journal_path)?;
        if let Some(filter) = filter_game {
            if &journal.game != filter {
                continue;
            }
        }
        let view = ctx.process_view();
        let running = is_session_running_with(&journal, &*view)
            || spawning_without_dead_process_with(&journal, &*view);
        results.push((
            journal.game,
            journal.store,
            SessionStatus {
                instance: journal.instance_id,
                running,
                files: journal.files,
            },
        ));
    }

    results.sort_by(|a, b| (a.0.as_str(), a.1.as_str()).cmp(&(b.0.as_str(), b.1.as_str())));
    Ok(results)
}

/// Whether `path` is there (following links, as `exists()` does). Only "the OS said not found" is
/// "no" (§32.13): a path that cannot be examined is an error, so a player's file that could not be
/// checked is never treated as absent and overwritten without a backup.
fn present(path: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// What is at `path`, following links as `metadata` does.
enum Presence {
    Absent,
    Present(std::fs::Metadata),
    /// Something may be there, but what cannot be told: an error other than "not found", or a
    /// link whose target is gone.
    CantTell(String),
}

/// [`Presence`] of `path` (§32.13): only "not found", with no link left at the name, is absent.
fn presence_following(path: &Path) -> Presence {
    match std::fs::metadata(path) {
        Ok(metadata) => Presence::Present(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(path) {
                Ok(_) => Presence::CantTell("it is a link whose target is not there".into()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Presence::Absent,
                Err(error) => Presence::CantTell(error.to_string()),
            }
        }
        Err(error) => Presence::CantTell(error.to_string()),
    }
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
    use super::{write_user_file, JournaledFile};
    use std::path::{Path, PathBuf};

    use agora_game_api::RelPath;

    /// The one destination comes from the journal, never from a case-insensitive filesystem lookup.
    /// A mapping whose spelling differs in case must not change which path recovery writes.
    #[test]
    fn the_restore_destination_is_the_journal_path() {
        use agora_game_api::{GamePath, UserDataLocation, UserFileMapping, UserFileStrategy};

        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path();
        let mapping = UserFileMapping::new(
            GamePath::UserData {
                location: UserDataLocation::LocalAppData,
                path: RelPath::new("My Games/Plugins.txt").unwrap(),
            },
            RelPath::new("user/Plugins.txt").unwrap(),
            UserFileStrategy::JournaledSwap,
        );
        let recorded = super::user_data_root_in_prefix(prefix, &UserDataLocation::LocalAppData)
            .join("My Games/plugins.txt");
        let file = JournaledFile {
            real_path: recorded.clone(),
            instance_path: RelPath::new("user/Plugins.txt").unwrap(),
            instance_copy_path: tmp.path().join("instance/Plugins.txt"),
            existed: true,
            backup_path: None,
            original_sha256: None,
            written_sha256: String::new(),
            swapped: true,
            state: None,
            restored: false,
            real_resolved_path: Some(recorded.clone()),
            created: false,
            created_identity: None,
            backup_identity: None,
            temp_backup_path: None,
            temp_backup_identity: None,
        };
        let destination = super::restore_destination(
            &file,
            &mapping,
            Some(prefix),
            &tmp.path().join("instances"),
            &tmp.path().join("backup"),
            0,
        )
        .expect("the destination resolves");
        assert_eq!(
            destination.real, recorded,
            "recovery must write the exact journal path"
        );
    }

    /// A metadata error on the backup path is can't-tell, never "no backup". An invalid path gives
    /// a metadata error on every platform, so this mechanism test runs everywhere.
    #[test]
    fn metadata_errors_are_never_absence() {
        let error = super::file_presence(Path::new("invalid\0path"), "the backup").unwrap_err();
        assert!(
            error.to_string().contains("could not be read"),
            "a metadata error must be reported, not swallowed: {error}"
        );
    }

    /// An unresolvable destination is can't-tell; recovery must not substitute a rebuilt path.
    #[test]
    fn an_unresolvable_destination_is_cant_tell() {
        let error =
            super::resolved_destination(Path::new("invalid\0path"), "the user file").unwrap_err();
        assert!(
            error.to_string().contains("could not be read"),
            "an unresolvable path must be reported: {error}"
        );
    }

    /// Distinct non-UTF-8 file names must never compare equal. Lossy string conversion turns both
    /// of these into the same replacement character, which would let recovery accept a retarget.
    #[cfg(unix)]
    #[test]
    fn the_exact_comparator_is_lossless_for_non_utf8_names() {
        use std::os::unix::ffi::OsStrExt;

        let one = Path::new(std::ffi::OsStr::from_bytes(b"Plugins\xff.txt"));
        let two = Path::new(std::ffi::OsStr::from_bytes(b"Plugins\xfe.txt"));
        assert!(
            !super::paths_eq_exact(one, two),
            "two distinct targets compared equal after lossy conversion"
        );
        assert!(super::paths_eq_exact(one, one));
    }

    /// The same rule on Windows: unpaired UTF-16 surrogates are not valid text, and lossy
    /// conversion collapses different ones to the same replacement character.
    #[cfg(windows)]
    #[test]
    fn the_exact_comparator_is_lossless_for_non_utf8_names() {
        use std::os::windows::ffi::OsStringExt;

        let one = PathBuf::from(std::ffi::OsString::from_wide(&[
            b'P' as u16,
            0xD800,
            b'.' as u16,
        ]));
        let two = PathBuf::from(std::ffi::OsString::from_wide(&[
            b'P' as u16,
            0xD801,
            b'.' as u16,
        ]));
        assert!(
            !super::paths_eq_exact(&one, &two),
            "two distinct targets compared equal after lossy conversion"
        );
        assert!(super::paths_eq_exact(&one, &one));
    }

    /// Canonical paths are compared exactly: a case-only retarget is a different resolved file.
    /// The case-insensitive comparator stays for user-data folder matching, not for this guard.
    #[test]
    fn the_canonical_path_guard_does_not_fold_case() {
        let recorded = Path::new("/home/Player/Documents/My Games/Plugins.txt");
        let retargeted = Path::new("/home/player/documents/my games/Plugins.txt");

        assert!(
            !super::paths_eq_exact(recorded, retargeted),
            "a case-only change must not compare equal"
        );
        assert!(super::paths_eq_exact(recorded, recorded));
        assert!(
            super::paths_eq_case_insensitive(recorded, retargeted),
            "the other comparator is deliberately case-insensitive for user-data folders"
        );
    }

    #[test]
    fn the_recorded_resolved_path_round_trips_and_old_journals_have_none() {
        let file = JournaledFile {
            real_path: PathBuf::from("/home/player/.local/share/Test/Plugins.txt"),
            instance_path: RelPath::new("user/Plugins.txt").unwrap(),
            instance_copy_path: PathBuf::from("/data/inst/user/Plugins.txt"),
            existed: true,
            backup_path: None,
            original_sha256: Some("ab".into()),
            written_sha256: "cd".into(),
            swapped: true,
            state: None,
            restored: false,
            real_resolved_path: Some(PathBuf::from("/home/player/elsewhere/Plugins.txt")),
            created: false,
            created_identity: None,
            backup_identity: None,
            temp_backup_path: None,
            temp_backup_identity: None,
        };
        let text = serde_json::to_string(&file).unwrap();
        assert!(text.contains("real_resolved_path"), "{text}");
        let back: JournaledFile = serde_json::from_str(&text).unwrap();
        assert_eq!(
            back.real_resolved_path,
            Some(PathBuf::from("/home/player/elsewhere/Plugins.txt"))
        );
        // A journal written before the field existed — including one that recorded the old
        // link-text field — parses with no resolved path: unknown, which recovery treats as
        // "cannot prove the path still resolves where the swap read it".
        let old = r#"{
            "real_path": "/home/player/.local/share/Test/Plugins.txt",
            "instance_path": "user/Plugins.txt",
            "instance_copy_path": "/data/inst/user/Plugins.txt",
            "existed": true,
            "written_sha256": "cd",
            "swapped": true,
            "real_link_target": "/home/player/elsewhere/Plugins.txt"
        }"#;
        let parsed: JournaledFile = serde_json::from_str(old).unwrap();
        assert_eq!(parsed.real_resolved_path, None);
    }

    fn make_read_writable(path: &std::path::Path) {
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn a_read_only_target_is_refused_and_left_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Plugins.txt");
        std::fs::write(&path, b"the player's list").unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).unwrap();

        let error = write_user_file(&path, b"the instance's list").unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("Plugins.txt") && text.contains("read-only"),
            "the error names the file and says why: {text}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"the player's list",
            "a refused write left different bytes"
        );
        assert!(
            std::fs::metadata(&path).unwrap().permissions().readonly(),
            "a refused write removed the read-only mode"
        );

        make_read_writable(&path);
    }

    #[test]
    fn a_replace_keeps_the_targets_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Skyrim.ini");
        std::fs::write(&path, b"the player's ini").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let before = std::fs::metadata(&path).unwrap().permissions();

        write_user_file(&path, b"the instance's ini").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"the instance's ini");
        let after = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(after.readonly(), before.readonly());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                after.mode() & 0o777,
                before.mode() & 0o777,
                "the replaced file did not keep its mode"
            );
        }
    }

    /// `exists()` is false for an access denial and a Windows sharing violation too, so a journal
    /// that cannot be examined used to read as "no session" and the activity answer said `Idle`.
    /// The decision itself is tested with the probe value, so every platform covers it without
    /// needing a filesystem that lies.
    #[test]
    fn a_journal_that_cannot_be_examined_is_an_error_not_an_absent_journal() {
        let path = Path::new("user-files/skyrim-se_steam/journal.json");
        let error = super::journal_text(
            agora_game_api::Probe::CantTell(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied,
            )),
            path,
        )
        .expect_err("a journal that cannot be examined must be an error");
        assert!(
            error.to_string().contains("cannot be examined"),
            "the error must say the journal could not be examined: {error}"
        );
        assert!(
            matches!(
                super::journal_text(agora_game_api::Probe::Absent, path),
                Ok(None)
            ),
            "only an absent journal is no session"
        );
    }
}
