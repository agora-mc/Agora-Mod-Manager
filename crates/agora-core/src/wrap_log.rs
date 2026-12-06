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

    pub(crate) fn validate(&self, install: &Path) -> Result<PathBuf, String> {
        let argv = &self.command_prefix;
        let (runtime, proton, verb) = match argv.as_slice() {
            [proton, verb] => (None, proton, verb),
            [runtime, _, _, proton, verb] if is_runtime(&argv[..3]) => {
                (Some(runtime), proton, verb)
            }
            _ => return Err("Steam's recorded Proton command has an unknown shape".into()),
        };
        if !is_proton(proton) || !is_proton_verb(verb) {
            return Err("Steam's recorded command does not name a Proton script and verb".into());
        }
        check_runner_path(Path::new(proton), false)?;
        if let Some(runtime) = runtime {
            check_runner_path(Path::new(runtime), false)?;
        }
        let install_recorded = self.directory("STEAM_COMPAT_INSTALL_PATH")?;
        if std::fs::canonicalize(install).map_err(|error| error.to_string())?
            != std::fs::canonicalize(install_recorded).map_err(|error| error.to_string())?
        {
            return Err("Steam's recorded Proton command is for a different game folder".into());
        }
        self.directory("STEAM_COMPAT_CLIENT_INSTALL_PATH")?;
        for key in STEAM_DIRECTORY_LISTS {
            if let Some(paths) = self.environment.get(*key) {
                for path in std::env::split_paths(paths).filter(|path| !path.as_os_str().is_empty())
                {
                    check_runner_path(&path, true)?;
                }
            }
        }
        let prefix = self.directory("STEAM_COMPAT_DATA_PATH")?.join("pfx");
        check_runner_path(&prefix.join("drive_c"), true)?;
        Ok(prefix)
    }

    fn directory(&self, key: &str) -> Result<&Path, String> {
        let path = self
            .environment
            .get(key)
            .map(Path::new)
            .ok_or_else(|| format!("Steam's recorded Proton environment has no {key}"))?;
        check_runner_path(path, true)?;
        Ok(path)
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

fn has_name(path: &str, name: &str) -> bool {
    Path::new(path).file_name().is_some_and(|part| part == name)
}

fn is_proton(path: &str) -> bool {
    Path::new(path).is_absolute() && has_name(path, "proton")
}

fn is_proton_verb(verb: &str) -> bool {
    matches!(verb, "waitforexitandrun" | "run")
}

fn is_runtime(args: &[String]) -> bool {
    Path::new(&args[0]).is_absolute()
        && has_name(&args[0], "_v2-entry-point")
        && args[1] == "--verb=waitforexitandrun"
        && args[2] == "--"
}

fn check_runner_path(path: &Path, directory: bool) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!(
            "Steam recorded a path that is not absolute: '{}'",
            path.display()
        ));
    }
    let meta = std::fs::metadata(path).map_err(|error| {
        format!(
            "Steam's recorded path '{}' cannot be used: {error}",
            path.display()
        )
    })?;
    if (directory && meta.is_dir()) || (!directory && meta.is_file()) {
        return Ok(());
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

/// Record the last wrapper run for an instance. Best effort: the page loses a line, the launch is
/// not affected.
pub fn write_last_launch(ctx: &Ctx, instance_id: &str, record: &LastLaunch) {
    let Ok(path) = last_launch_path(ctx, instance_id) else {
        return;
    };
    let Some(parent) = path.parent() else {
        return;
    };
    let Ok(bytes) = serde_json::to_vec_pretty(record) else {
        return;
    };
    let _ = std::fs::create_dir_all(parent);
    // Written beside and renamed into place: a page reading it never sees half a record.
    let temporary = parent.join(format!("{LAST_LAUNCH_FILE}.{}.tmp", std::process::id()));
    if std::fs::write(&temporary, bytes).is_ok() {
        let _ = std::fs::rename(&temporary, &path);
    }
    let _ = std::fs::remove_file(&temporary);
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let template = ToolRunnerTemplate::from_steam(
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
        assert!(template.validate(game.parent().unwrap()).is_err());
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
