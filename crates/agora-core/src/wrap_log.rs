//! What `agora games wrap` did, in a file the player can read (MASTER_SPEC §26.5).
//!
//! Steam throws a game's standard error away, so every decision the wrapper makes — which
//! instance it played, whether the view mounted, which loader replaced which executable, why it ran
//! the game untouched — used to be invisible. Each run appends one entry to
//! `<data>/logs/wrap.log`: a timestamped header, then one indented line per fact. The file is
//! rotated once at [`ROTATE_AT_BYTES`] so a wrapper run in a loop cannot fill the disk.
//!
//! An entry is written as it goes rather than at the end, so a run Steam stops still leaves what it
//! had decided. Failing to write the log never stops a launch: it says so once on standard error
//! and carries on.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::io::Write;
use std::path::{Path, PathBuf};

use agora_game_api::path::{absolute_host_path, compare_folder, is_inside, PathRelation};
use serde::{Deserialize, Serialize};

use crate::app_paths::AppPaths;
use crate::ctx::Ctx;

/// The size at which the current log becomes `wrap.log.1` and a new file is started.
pub const ROTATE_AT_BYTES: u64 = 1024 * 1024;

/// The words every entry's header carries after its timestamp. A line that starts with them
/// begins an entry; every other line belongs to the entry above.
pub const ENTRY_TITLE: &str = "agora games wrap";

/// Longest single line written. The command Steam passed is written out in full, but one enormous
/// argument cannot turn an entry into a megabyte.
pub const MAX_LINE_CHARS: usize = 2_000;

/// The wrap log of one data folder: where entries go and how large the file may grow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrapLog {
    path: PathBuf,
    rotate_at: u64,
}

impl WrapLog {
    /// The log at `path`, rotated at the production limit.
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            rotate_at: ROTATE_AT_BYTES,
        }
    }

    /// The log at `path`, rotated once it passes `rotate_at` bytes.
    pub fn with_rotate_at(path: PathBuf, rotate_at: u64) -> Self {
        Self { path, rotate_at }
    }

    /// This data folder's log. The one location: [`AppPaths::wrap_log_path`].
    pub fn for_paths(paths: &AppPaths) -> Self {
        Self::at(paths.wrap_log_path())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Start one entry at `at` (RFC 3339), rotating the file first when it is over its limit.
    ///
    /// The entry is written to the file line by line, and kept in memory so the caller can store
    /// the same text beside the instance the run belonged to.
    pub fn start(&self, at: &str) -> Entry {
        rotate_if_needed(&self.path, self.rotate_at);
        let mut entry = Entry {
            path: self.path.clone(),
            text: String::new(),
            reported_failure: false,
        };
        entry.line_text(&format!("{at} {ENTRY_TITLE}"));
        entry
    }
}

/// One entry being written. Dropping it is fine: everything appended so far is already on disk.
#[derive(Debug, Clone)]
pub struct Entry {
    path: PathBuf,
    text: String,
    reported_failure: bool,
}

impl Entry {
    /// Add `key: value`. A newline in either half becomes a visible escape, so one fact cannot
    /// forge another line.
    pub fn line(&mut self, key: &str, value: impl Display) {
        let value = value.to_string();
        self.line_text(&format!("  {key}: {value}"));
    }

    /// Add a sentence of narration, such as a warning: `  <text>`.
    pub fn say(&mut self, text: impl Display) {
        self.line_text(&format!("  {}", text));
    }

    /// Everything written so far, for the record kept beside the instance.
    pub fn text(&self) -> &str {
        &self.text
    }

    fn line_text(&mut self, line: &str) {
        let single = one_line(line);
        self.text.push_str(&single);
        self.text.push('\n');
        append(&self.path, &single, &mut self.reported_failure);
    }
}

/// One entry read back from the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedEntry {
    /// The entry's RFC 3339 timestamp, as written.
    pub at: String,
    /// The whole entry, header included.
    pub text: String,
}

/// The last `max` entries of the log at `path`, oldest first.
///
/// A missing file is an empty list: nothing has been wrapped yet. A file that cannot be read is
/// also an empty list, because the CLI has nothing better to say than "none" — the path it prints
/// lets the player check their own permissions.
pub fn entries(path: &Path, max: usize) -> Vec<LoggedEntry> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut all = parse(&text);
    let start = all.len().saturating_sub(max);
    all.drain(..start);
    all
}

/// How many entries the log at `path` holds.
pub fn entry_count(path: &Path) -> usize {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).len(),
        Err(_) => 0,
    }
}

/// Split a log file into entries. A header is a line starting with a timestamp and
/// [`ENTRY_TITLE`]; anything before the first header (a hand-edited file, a truncated first line)
/// is not an entry.
fn parse(text: &str) -> Vec<LoggedEntry> {
    let mut entries: Vec<LoggedEntry> = Vec::new();
    for line in text.lines() {
        if is_header(line) {
            let at = line
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            entries.push(LoggedEntry {
                at,
                text: format!("{line}\n"),
            });
        } else if let Some(entry) = entries.last_mut() {
            entry.text.push_str(line);
            entry.text.push('\n');
        }
    }
    entries
}

fn is_header(line: &str) -> bool {
    let mut words = line.split_whitespace();
    let Some(stamp) = words.next() else {
        return false;
    };
    // RFC 3339 starts with a full date, so this rejects an indented continuation line without
    // needing a date parser here.
    stamp.len() >= 19
        && stamp.as_bytes().get(4) == Some(&b'-')
        && stamp.as_bytes().get(10) == Some(&b'T')
        && line.contains(ENTRY_TITLE)
}

fn one_line(line: &str) -> String {
    let trimmed: String = if line.chars().count() > MAX_LINE_CHARS {
        let mut text: String = line.chars().take(MAX_LINE_CHARS).collect();
        text.push_str(" … (truncated)");
        text
    } else {
        line.to_string()
    };
    trimmed.replace('\r', "").replace('\n', "\\n")
}

/// Append one line, rotating nothing: the caller rotated when it started the entry.
fn append(path: &Path, line: &str, reported_failure: &mut bool) {
    let written = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(file, "{line}")
    })();
    if let Err(error) = written {
        if !*reported_failure {
            *reported_failure = true;
            eprintln!(
                "agora games wrap: the wrap log at '{}' could not be written: {error}. This launch continues.",
                path.display()
            );
        }
    }
}

fn rotate_if_needed(path: &Path, rotate_at: u64) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if metadata.len() < rotate_at {
        return;
    }
    let rotated = path.with_extension("log.1");
    let _ = std::fs::remove_file(&rotated);
    let _ = std::fs::rename(path, &rotated);
}

/// The RFC 3339 timestamp this context's clock reads, which is what an entry header carries.
pub fn timestamp(ctx: &Ctx) -> String {
    chrono::DateTime::<chrono::Utc>::from(ctx.clock.now()).to_rfc3339()
}

/// Start this data folder's entry for one wrapper run.
pub fn start(ctx: &Ctx) -> Entry {
    WrapLog::for_paths(&ctx.paths).start(&timestamp(ctx))
}

// ---------------------------------------------------------------------------
// What the last run did, per instance
// ---------------------------------------------------------------------------

/// The outcome of the last wrapper run for one instance, read by the desktop's instance page.
///
/// It is a file beside the instance (`logs/last-wrap.json`) rather than a session-ledger column
/// because a wrap outcome is not always a session: a run that chose no instance, one that failed
/// before the session opened, and one Steam stopped mid-run have no row to attach to, and the note
/// plus the entry text are display data the ledger has no place for. Living in the instance's
/// folder also means deleting the instance deletes this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastLaunch {
    /// When the run started, the stamp its log entry's header carries.
    pub at: String,
    /// True while the run is in progress: the record was written when the session opened, and no
    /// end has been recorded for it. The wrapper writes one before it runs anything, so a launch
    /// Steam stops leaves this record instead of an older run's line, and rewrites it as ended when
    /// the game's exit is known. A record written before this field existed lacks it and reads as
    /// an ended run (`false`, the safe reading: nothing is shown as still running).
    #[serde(default)]
    pub started_only: bool,
    /// True when the game saw the instance's content, through the view or a step-down.
    pub mods_applied: bool,
    /// How it ran: the view's mechanism, the step-down rung, or `untouched`.
    pub mechanism: String,
    /// Why the content was not shown, or why the view stepped down. Shown to the player as-is.
    pub note: Option<String>,
    /// The run's log entry, so "Show details" still works after the log rotates.
    pub entry: String,
    /// The prefix selected for the last Steam session. Save and per-user file resolution follow
    /// it, including when Steam passed a custom `STEAM_COMPAT_DATA_PATH`. Older records without
    /// this field still resolve the library's prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_prefix: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<LaunchRetry>,
}

/// The explicit answer the desktop can offer after a wrapper refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchRetry {
    pub reason: LaunchRetryReason,
    pub via_launcher: bool,
    pub alongside: bool,
    pub skip_redirected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LaunchRetryReason {
    RedirectedFolder,
    AnotherInstanceRunning,
}

/// The file's name inside an instance's `logs/` folder.
pub const LAST_LAUNCH_FILE: &str = "last-wrap.json";

const TOOL_RUNNER_FILE: &str = "tool-runner.json";
const STEAM_DIRECTORY_LISTS: &[&str] = &[
    "STEAM_COMPAT_TOOL_PATHS",
    "STEAM_COMPAT_LIBRARY_PATHS",
    "STEAM_COMPAT_MOUNTS",
];
const STEAM_RUNNER_ENV: &[&str] = &[
    "STEAM_COMPAT_CLIENT_INSTALL_PATH",
    "STEAM_COMPAT_CONFIG",
    "STEAM_COMPAT_FLAGS",
];

/// A Steam compatibility command without Steam's process trackers or the game's own arguments.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolRunnerTemplate {
    pub(crate) command_prefix: Vec<String>,
    pub(crate) environment: BTreeMap<String, String>,
}

impl ToolRunnerTemplate {
    pub(crate) fn from_steam(
        command: &[String],
        game: &Path,
        prefix: &Path,
        app_id: &str,
        environment: impl IntoIterator<Item = (String, String)>,
    ) -> Option<Self> {
        let end = command.windows(3).position(|part| {
            is_proton(&part[0]) && is_proton_verb(&part[1]) && Path::new(&part[2]) == game
        })? + 2;
        let proton = end - 2;
        let start = if proton >= 3 && is_runtime(&command[proton - 3..proton]) {
            proton - 3
        } else {
            // A runtime elsewhere in argv means a shape we do not know how to replay.
            if command[..proton]
                .iter()
                .any(|arg| has_name(arg, "_v2-entry-point"))
            {
                return None;
            }
            proton
        };
        let mut environment: BTreeMap<_, _> = environment
            .into_iter()
            .filter(|(key, _)| {
                STEAM_RUNNER_ENV.contains(&key.as_str())
                    || STEAM_DIRECTORY_LISTS.contains(&key.as_str())
            })
            .collect();
        for (key, value) in [
            ("STEAM_COMPAT_DATA_PATH", prefix.parent()?.to_str()?),
            ("STEAM_COMPAT_INSTALL_PATH", game.parent()?.to_str()?),
            ("STEAM_COMPAT_APP_ID", app_id),
            ("SteamAppId", app_id),
            ("SteamGameId", app_id),
        ] {
            environment.insert(key.into(), value.into());
        }
        Some(Self {
            command_prefix: command[start..end].to_vec(),
            environment,
        })
    }

    pub(crate) fn validate(
        &mut self,
        ctx: &Ctx,
        install: &Path,
        game: &str,
    ) -> Result<PathBuf, String> {
        let argv = &self.command_prefix;
        let proton_index = match argv.as_slice() {
            [_, _] => 0,
            [_, _, _, _, _] if is_runtime(&argv[..3]) => 3,
            _ => return Err("Steam's recorded Proton command has an unknown shape".into()),
        };
        let proton = &argv[proton_index];
        if !is_proton(proton) || !is_proton_verb(&argv[proton_index + 1]) {
            return Err("Steam's recorded command does not name a Proton script and verb".into());
        }
        let locations = SteamRunnerLocations::discover(ctx)?;
        let canonical_proton = check_runner_path(Path::new(proton), false)?;
        if !locations.is_proton_install(&canonical_proton) {
            return Err(outside_steam(proton, game));
        }
        if proton_index != 0 {
            let runtime = &argv[0];
            let canonical_runtime = check_runner_path(Path::new(runtime), false)?;
            if !locations.is_runtime_install(&canonical_runtime) {
                return Err(outside_steam(runtime, game));
            }
            self.command_prefix[0] = runner_path_text(&canonical_runtime)?.to_owned();
        }
        self.command_prefix[proton_index] = runner_path_text(&canonical_proton)?.to_owned();

        let install_recorded = self.directory("STEAM_COMPAT_INSTALL_PATH")?;
        match compare_folder(install, &install_recorded) {
            PathRelation::Same => {}
            PathRelation::Different => {
                return Err("Steam's recorded Proton command is for a different game folder".into())
            }
            PathRelation::CantTell(reason) => return Err(reason),
        }
        self.directory("STEAM_COMPAT_CLIENT_INSTALL_PATH")?;
        for key in STEAM_DIRECTORY_LISTS {
            if let Some(paths) = self.environment.get_mut(*key) {
                let canonical = std::env::split_paths(paths.as_str())
                    .filter(|path| !path.as_os_str().is_empty())
                    .map(|path| check_runner_path(&path, true))
                    .collect::<Result<Vec<_>, _>>()?;
                let joined =
                    std::env::join_paths(canonical).map_err(|error| format!("{key}: {error}"))?;
                *paths = runner_path_text(Path::new(&joined))?.to_owned();
            }
        }
        let prefix =
            check_runner_path(&self.directory("STEAM_COMPAT_DATA_PATH")?.join("pfx"), true)?;
        check_runner_path(&prefix.join("drive_c"), true)?;
        Ok(prefix)
    }

    fn directory(&mut self, key: &str) -> Result<PathBuf, String> {
        let path = self
            .environment
            .get_mut(key)
            .ok_or_else(|| format!("Steam's recorded Proton environment has no {key}"))?;
        let canonical = check_runner_path(Path::new(path.as_str()), true)?;
        *path = runner_path_text(&canonical)?.to_owned();
        Ok(canonical)
    }

    pub(crate) fn launch_environment(&self) -> impl Iterator<Item = (&str, &str)> {
        self.environment.iter().filter_map(|(key, value)| {
            let key = key.as_str();
            (STEAM_RUNNER_ENV.contains(&key)
                || STEAM_DIRECTORY_LISTS.contains(&key)
                || matches!(
                    key,
                    "STEAM_COMPAT_DATA_PATH"
                        | "STEAM_COMPAT_INSTALL_PATH"
                        | "STEAM_COMPAT_APP_ID"
                        | "SteamAppId"
                        | "SteamGameId"
                ))
            .then_some((key, value.as_str()))
        })
    }
}

struct SteamRunnerLocations {
    common: Vec<PathBuf>,
    custom: Vec<PathBuf>,
}

impl SteamRunnerLocations {
    fn discover(ctx: &Ctx) -> Result<Self, String> {
        use crate::game_discovery::steam::{adapter, roots};
        let clients = roots::active(&ctx.paths).map_err(|error| error.to_string())?;
        let libraries = clients
            .iter()
            .flat_map(|client| adapter::read_library_folders(client).1);
        let homes = dirs::home_dir()
            .into_iter()
            .flat_map(|home| [home.join(".steam/root"), home.join(".local/share/Steam")]);
        Ok(Self {
            common: steam_subdirectories(libraries, "steamapps/common")?,
            custom: steam_subdirectories(
                clients.iter().cloned().chain(homes),
                "compatibilitytools.d",
            )?,
        })
    }

    fn is_proton_install(&self, path: &Path) -> bool {
        self.common
            .iter()
            .chain(&self.custom)
            .any(|root| is_inside(path, root))
    }

    fn is_runtime_install(&self, path: &Path) -> bool {
        let Some(parent) = path.parent() else {
            return false;
        };
        self.common.iter().any(|root| {
            is_inside(parent, root)
                && path
                    .iter()
                    .nth(root.iter().count())
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("SteamLinuxRuntime"))
        })
    }
}

fn steam_subdirectories(
    roots: impl IntoIterator<Item = PathBuf>,
    directory: &str,
) -> Result<Vec<PathBuf>, String> {
    let mut folders = Vec::new();
    for root in roots {
        match root.canonicalize() {
            // Canonicalize the library or client root, keeping the trusted subdirectory
            // boundary even if a link inside it points elsewhere.
            Ok(root) => folders.push(root.join(directory)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "Cannot resolve Steam directory '{}': {error}",
                    root.display()
                ))
            }
        }
    }
    Ok(folders)
}

fn outside_steam(path: &str, game: &str) -> String {
    format!("The recorded Proton command is not inside a Steam install ({path}). Start {game} from Steam once more with Agora's launch options.")
}

fn runner_path_text(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("Steam's recorded path '{}' is not UTF-8", path.display()))
}

fn has_name(path: &str, name: &str) -> bool {
    Path::new(path).file_name().is_some_and(|part| part == name)
}

fn is_proton(path: &str) -> bool {
    absolute_host_path(Path::new(path)).is_some() && has_name(path, "proton")
}

fn is_proton_verb(verb: &str) -> bool {
    matches!(verb, "waitforexitandrun" | "run")
}

fn is_runtime(args: &[String]) -> bool {
    absolute_host_path(Path::new(&args[0])).is_some()
        && has_name(&args[0], "_v2-entry-point")
        && args[1] == "--verb=waitforexitandrun"
        && args[2] == "--"
}

fn check_runner_path(path: &Path, directory: bool) -> Result<PathBuf, String> {
    if absolute_host_path(path).is_none() {
        return Err(format!(
            "Steam recorded a path that is not absolute: '{}'",
            path.display()
        ));
    }
    let invalid = |error| {
        format!(
            "Steam's recorded path '{}' cannot be used: {error}",
            path.display()
        )
    };
    let canonical = path.canonicalize().map_err(invalid)?;
    let meta = std::fs::metadata(&canonical).map_err(invalid)?;
    if (directory && meta.is_dir()) || (!directory && meta.is_file()) {
        return Ok(canonical);
    }
    let kind = if directory {
        "directory"
    } else {
        "regular file"
    };
    Err(format!(
        "Steam's recorded path '{}' is not a {kind}",
        path.display()
    ))
}

pub(crate) fn read_tool_runner(
    ctx: &Ctx,
    instance_id: &str,
) -> Result<Option<ToolRunnerTemplate>, String> {
    let path = last_launch_path(ctx, instance_id)
        .map_err(|error| error.to_string())?
        .with_file_name(TOOL_RUNNER_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("Cannot read '{}': {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Cannot read '{}': {error}", path.display())),
    }
}

pub(crate) fn write_tool_runner(
    ctx: &Ctx,
    instance_id: &str,
    record: Option<&ToolRunnerTemplate>,
) -> Result<(), String> {
    let path = last_launch_path(ctx, instance_id)
        .map_err(|error| error.to_string())?
        .with_file_name(TOOL_RUNNER_FILE);
    let Some(record) = record else {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        };
    };
    let parent = path
        .parent()
        .expect("the tool runner is in the instance logs directory");
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    serde_json::to_writer_pretty(temporary.as_file_mut(), record)
        .map_err(|error| error.to_string())?;
    temporary.persist(path).map_err(|error| error.to_string())?;
    Ok(())
}

/// Where an instance's last wrapper run is recorded.
pub fn last_launch_path(
    ctx: &Ctx,
    instance_id: &str,
) -> Result<PathBuf, crate::error::LauncherError> {
    Ok(ctx
        .paths
        .instance_dir(instance_id)?
        .join("logs")
        .join(LAST_LAUNCH_FILE))
}

/// The last wrapper run recorded for an instance, or `None` when there is none or it cannot be
/// read. A missing record is "the wrapper has not run this instance", which is what the page
/// shows: it says nothing rather than inventing an outcome.
pub fn read_last_launch(ctx: &Ctx, instance_id: &str) -> Option<LastLaunch> {
    let path = last_launch_path(ctx, instance_id).ok()?;
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// The last run recorded at `path`, for a caller that acts on what it says: `Ok(None)` when there is
/// no record, an error when there is one that cannot be read, so a broken record is never mistaken
/// for "the wrapper has not run".
pub(crate) fn read_last_launch_at(path: &Path) -> Result<Option<LastLaunch>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|error| {
            format!(
                "the last-run record {} cannot be read: {error}",
                path.display()
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "the last-run record {} cannot be read: {error}",
            path.display()
        )),
    }
}

/// Record the last wrapper run for an instance. Best effort: the page loses a line, the launch is
/// not affected.
pub fn write_last_launch(ctx: &Ctx, instance_id: &str, record: &LastLaunch) {
    let _ = write_last_launch_checked(ctx, instance_id, record);
}

pub(crate) fn write_last_launch_checked(
    ctx: &Ctx,
    instance_id: &str,
    record: &LastLaunch,
) -> Result<(), String> {
    let path = last_launch_path(ctx, instance_id).map_err(|error| error.to_string())?;
    let parent = path.parent().expect("last launch is in the logs directory");
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    serde_json::to_writer_pretty(temporary.as_file_mut(), record)
        .map_err(|error| error.to_string())?;
    temporary.persist(path).map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record from before the prefix was kept reads as "the library's prefix", and one that kept
    /// it reads back the same path. The strict reader tells "no record" from "a broken one".
    #[test]
    fn save_review_the_recorded_prefix_round_trips_and_a_broken_record_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_testing(tmp.path().join("agora"));
        let prefix = tmp.path().join("compatdata/999/pfx");

        assert!(read_last_launch_at(&tmp.path().join("nothing.json"))
            .unwrap()
            .is_none());

        let older = crate::wrap_log::LastLaunch {
            at: "2026-12-02T18:00:00Z".into(),
            started_only: false,
            mods_applied: true,
            mechanism: "kernel overlayfs".into(),
            note: None,
            entry: "2026-12-02T18:00:00Z agora games wrap\n".into(),
            steam_prefix: None,
            retry: None,
        };
        write_last_launch(&ctx, "older-run", &older);
        let path = last_launch_path(&ctx, "older-run").unwrap();
        let read = read_last_launch_at(&path)
            .unwrap()
            .expect("the record is there");
        assert_eq!(read.steam_prefix, None);

        let with_prefix = LastLaunch {
            steam_prefix: Some(prefix.clone()),
            ..older
        };
        write_last_launch(&ctx, "custom-prefix", &with_prefix);
        let path = last_launch_path(&ctx, "custom-prefix").unwrap();
        assert_eq!(
            read_last_launch_at(&path).unwrap().unwrap().steam_prefix,
            Some(prefix)
        );

        std::fs::write(&path, b"{ not json").unwrap();
        let error = read_last_launch_at(&path).unwrap_err();
        assert!(error.contains("cannot be read"), "{error}");
    }

    #[test]
    fn linux_tool_hardening_refuses_an_executable_outside_steam() {
        let tmp = tempfile::tempdir().unwrap();
        let steam = tmp.path().join("Steam");
        let game = steam.join("steamapps/common/Game");
        let prefix = steam.join("steamapps/compatdata/42/pfx");
        let proton = tmp.path().join("outside/proton");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::create_dir_all(prefix.join("drive_c")).unwrap();
        std::fs::create_dir_all(proton.parent().unwrap()).unwrap();
        std::fs::write(&proton, b"outside Steam").unwrap();
        let mut template = ToolRunnerTemplate::from_steam(
            &[
                proton.display().to_string(),
                "waitforexitandrun".into(),
                game.join("Game.exe").display().to_string(),
            ],
            &game.join("Game.exe"),
            &prefix,
            "42",
            [(
                "STEAM_COMPAT_CLIENT_INSTALL_PATH".into(),
                steam.display().to_string(),
            )],
        )
        .unwrap();
        let ctx = Ctx::for_testing(tmp.path().join("agora"));
        let library = tmp.path().join("Other Library");
        let runtime = library.join("steamapps/common/SteamLinuxRuntime_sniper/_v2-entry-point");
        let custom = steam.join("compatibilitytools.d/Custom Proton/proton");
        for path in [&runtime, &custom] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"inside Steam").unwrap();
        }
        std::fs::create_dir_all(steam.join("config")).unwrap();
        std::fs::write(
            steam.join("steamapps/libraryfolders.vdf"),
            format!(
                r#""libraryfolders" {{ "1" {{ "path" "{}" }} }}"#,
                library.display().to_string().replace('\\', "/"),
            ),
        )
        .unwrap();
        crate::game_discovery::steam::roots::connect(&ctx.paths, &steam).unwrap();
        let error = template.validate(&ctx, &game, "Test Game").unwrap_err();
        assert_eq!(
            error,
            outside_steam(&proton.display().to_string(), "Test Game")
        );

        // The client and the runtime can be installed in different Steam libraries.
        template.command_prefix = vec![
            runtime.display().to_string(),
            "--verb=waitforexitandrun".into(),
            "--".into(),
            custom.display().to_string(),
            "waitforexitandrun".into(),
        ];
        assert_eq!(
            template.validate(&ctx, &game, "Test Game").unwrap(),
            prefix.canonicalize().unwrap()
        );
        assert_eq!(
            Path::new(&template.command_prefix[0]),
            runtime.canonicalize().unwrap()
        );
        assert_eq!(
            Path::new(&template.command_prefix[3]),
            custom.canonicalize().unwrap()
        );
        assert_eq!(
            Path::new(&template.environment["STEAM_COMPAT_DATA_PATH"]),
            prefix.parent().unwrap().canonicalize().unwrap(),
        );

        let wrong_runtime = library.join("steamapps/common/Unrelated/_v2-entry-point");
        std::fs::create_dir_all(wrong_runtime.parent().unwrap()).unwrap();
        std::fs::write(&wrong_runtime, b"not under a runtime directory").unwrap();
        template.command_prefix[0] = wrong_runtime.display().to_string();
        assert_eq!(
            template.validate(&ctx, &game, "Test Game").unwrap_err(),
            outside_steam(&wrong_runtime.display().to_string(), "Test Game"),
        );
    }

    #[test]
    fn linux_steam_tool_runner_template_keeps_only_the_runtime_and_proton() {
        let root = std::env::temp_dir();
        let proton = root.join("Proton/proton");
        let runtime = root.join("SLR/_v2-entry-point");
        let game = root.join("Skyrim/SkyrimSE.exe");
        let command = [
            "steam-launch-wrapper".into(),
            "--".into(),
            "reaper".into(),
            "SteamLaunch".into(),
            "AppId=489830".into(),
            "--".into(),
            runtime.display().to_string(),
            "--verb=waitforexitandrun".into(),
            "--".into(),
            proton.display().to_string(),
            "waitforexitandrun".into(),
            game.display().to_string(),
            "game-only-flag".into(),
        ];
        let mut template = ToolRunnerTemplate::from_steam(
            &command,
            &game,
            &root.join("compatdata/489830/pfx"),
            "489830",
            [
                (
                    "STEAM_COMPAT_CLIENT_INSTALL_PATH".into(),
                    root.display().to_string(),
                ),
                ("SECRET_TOKEN".into(), "not recorded".into()),
            ],
        )
        .unwrap();
        assert_eq!(template.command_prefix, command[6..11]);
        assert_eq!(template.environment["SteamAppId"], "489830");
        assert_eq!(template.environment["SteamGameId"], "489830");
        assert!(!template.environment.contains_key("SECRET_TOKEN"));
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_testing(tmp.path().join("agora"));
        assert!(template
            .validate(&ctx, game.parent().unwrap(), "Skyrim")
            .is_err());
    }

    fn log(dir: &Path, rotate_at: u64) -> WrapLog {
        WrapLog::with_rotate_at(dir.join("logs/wrap.log"), rotate_at)
    }

    #[test]
    fn an_entry_is_built_from_a_header_and_one_line_per_fact() {
        let tmp = tempfile::tempdir().unwrap();
        let log = log(tmp.path(), ROTATE_AT_BYTES);
        let mut entry = log.start("2026-12-03T19:10:11Z");
        entry.line("command", "SkyrimSE.exe, 3 argument(s)");
        entry.line("instance", "none");
        entry.say("Warning: the plugin list could not be synced");

        let read = entries(log.path(), 3);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].at, "2026-12-03T19:10:11Z");
        assert_eq!(
            read[0].text,
            "2026-12-03T19:10:11Z agora games wrap\n  \
             command: SkyrimSE.exe, 3 argument(s)\n  \
             instance: none\n  \
             Warning: the plugin list could not be synced\n"
        );
        assert_eq!(read[0].text, entry.text());
    }

    #[test]
    fn a_fact_cannot_forge_another_line() {
        let tmp = tempfile::tempdir().unwrap();
        let log = log(tmp.path(), ROTATE_AT_BYTES);
        let mut entry = log.start("2026-12-03T19:10:11Z");
        entry.line(
            "result",
            "ran untouched\n2026-12-03T19:10:12Z agora games wrap\n  result: mounted",
        );
        let read = entries(log.path(), 3);
        assert_eq!(read.len(), 1, "{:?}", read);
        assert!(!read[0].text.contains("\n  result: mounted"));
    }

    #[test]
    fn entries_are_read_oldest_first_and_only_the_last_ones_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let log = log(tmp.path(), ROTATE_AT_BYTES);
        for minute in 1..=3 {
            let mut entry = log.start(&format!("2026-12-03T19:1{minute}:00Z"));
            entry.line("instance", format!("instance-{minute}"));
        }
        assert_eq!(entry_count(log.path()), 3);
        let last = entries(log.path(), 2);
        assert_eq!(last.len(), 2);
        assert!(last[0].text.contains("instance-2"), "{}", last[0].text);
        assert!(last[1].text.contains("instance-3"), "{}", last[1].text);
    }

    #[test]
    fn a_line_before_the_first_header_is_not_an_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("wrap.log");
        std::fs::write(
            &path,
            "a half-written line\n2026-12-03T19:10:11Z agora games wrap\n  instance: one\n",
        )
        .unwrap();
        let read = entries(&path, 10);
        assert_eq!(read.len(), 1);
        assert!(read[0].text.contains("instance: one"));
    }

    #[test]
    fn the_log_rotates_once_it_passes_its_limit() {
        let tmp = tempfile::tempdir().unwrap();
        // Smaller than one entry: the file is over its limit as soon as the first entry is
        // written, so the next entry starts a new file.
        let log = log(tmp.path(), 40);
        let mut first = log.start("2026-12-03T19:10:11Z");
        first.line("instance", "the first entry");
        let rotated = log.path().with_extension("log.1");
        assert!(!rotated.exists(), "nothing rotates before the limit");

        let mut second = log.start("2026-12-03T19:11:00Z");
        second.line("instance", "the second entry");

        let kept = std::fs::read_to_string(&rotated).expect("the old file is kept as wrap.log.1");
        assert!(kept.contains("the first entry"), "{kept}");
        assert!(!kept.contains("the second entry"), "{kept}");
        let current = std::fs::read_to_string(log.path()).unwrap();
        assert!(current.contains("the second entry"), "{current}");
        assert!(!current.contains("the first entry"), "{current}");
        // The newer file is the one `wrap-log` reads.
        assert_eq!(entries(log.path(), 5).len(), 1);
    }

    #[test]
    fn rotating_a_second_time_replaces_the_older_file_rather_than_piling_up() {
        let tmp = tempfile::tempdir().unwrap();
        // One entry passes the limit on its own, so every entry after the first rotates.
        let log = log(tmp.path(), 50);
        let mut first = log.start("2026-12-03T19:10:11Z");
        first.line(
            "instance",
            "first, long enough to pass the limit on its own",
        );
        let mut second = log.start("2026-12-03T19:11:00Z");
        second.line(
            "instance",
            "second, long enough to pass the limit on its own",
        );
        let mut third = log.start("2026-12-03T19:12:00Z");
        third.line("instance", "third");
        let rotated = std::fs::read_to_string(log.path().with_extension("log.1")).unwrap();
        assert!(rotated.contains("second"), "{rotated}");
        assert!(!rotated.contains("first"), "{rotated}");
    }

    #[test]
    fn a_log_that_cannot_be_written_does_not_stop_the_run() {
        let tmp = tempfile::tempdir().unwrap();
        // A file where the log's folder would be: creating the folder fails on every platform.
        let blocked = tmp.path().join("blocked");
        std::fs::write(&blocked, b"not a folder").unwrap();
        let log = WrapLog::at(blocked.join("wrap.log"));
        let mut entry = log.start("2026-12-03T19:10:11Z");
        entry.line("instance", "none");
        entry.line("result", "ran untouched");
        // It still collected the text, so the instance's own record keeps it.
        assert!(entry.text().contains("instance: none"));
        assert!(!log.path().exists());
    }

    #[test]
    fn a_missing_log_reads_as_no_entries() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(entries(&tmp.path().join("logs/wrap.log"), 3).is_empty());
        assert_eq!(entry_count(&tmp.path().join("logs/wrap.log")), 0);
    }

    #[test]
    fn an_enormous_line_is_truncated_rather_than_written_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let log = log(tmp.path(), ROTATE_AT_BYTES);
        let mut entry = log.start("2026-12-03T19:10:11Z");
        entry.line("command", "x".repeat(MAX_LINE_CHARS * 2));
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("(truncated)"));
        assert!(text.len() < MAX_LINE_CHARS * 2);
    }
}
