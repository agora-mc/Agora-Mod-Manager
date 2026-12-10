//! Temporary LogPixels overrides for curated Proton tool runs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{ToolError, LINUX_TOOL_SCALE_SETTING};
use crate::ctx::Ctx;
use crate::event_sink::CancellationToken;
use crate::game_instance;
use crate::linux_view::{self, CommandSpec};
use crate::lock_manager::{LockGuard, LockResource};
use crate::wrap_log::{self, ToolRunnerTemplate};

/// The adapter's request. Screen scale is the fallback for a saved Auto setting.
#[derive(Clone, Copy, Debug)]
pub enum ToolScale {
    Auto,
    Screen(u16),
    Explicit(u16),
}

impl ToolScale {
    pub(super) fn validate(self) -> Result<(), ToolError> {
        if let Self::Screen(percent) | Self::Explicit(percent) = self {
            if !(100..=300).contains(&percent) {
                return Err(ToolError::Invalid(
                    "Windows tool scale must be 100–300 percent.".into(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn resolve(self, ctx: &Ctx) -> Result<u16, ToolError> {
        self.validate()?;
        if let Self::Explicit(percent) = self {
            return Ok(percent);
        }
        let conn = ctx
            .db()
            .map_err(|error| ToolError::Other(error.to_string()))?;
        let setting = crate::settings_registry::read(&conn, LINUX_TOOL_SCALE_SETTING)
            .map_err(|error| ToolError::Other(error.to_string()))?;
        let fallback = match self {
            Self::Screen(percent) => percent,
            _ => 100,
        };
        Ok(setting
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|percent| (100..=300).contains(percent))
            .unwrap_or(fallback))
    }
}

const JOURNAL_FILE: &str = "tool-dpi.json";
const DESKTOP_KEY: &str = r"HKEY_CURRENT_USER\Control Panel\Desktop";
const REG_EXE: &str = r"C:\windows\system32\reg.exe";
const LOG_PIXELS: &str = "LogPixels";
/// The same key in Wine's own text registry, which spells the separator twice.
const DESKTOP_SUBKEY: &str = r"Control Panel\Desktop";
/// Wine's saved HKCU hive, beside `system.reg` in the prefix.
const USER_REG: &str = "user.reg";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum RegistryValue {
    Absent,
    Dword(u32),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    prefix: PathBuf,
    original: RegistryValue,
}

pub(super) fn journal_path(ctx: &Ctx, instance: &str) -> Result<PathBuf, String> {
    Ok(wrap_log::last_launch_path(ctx, instance)
        .map_err(|error| error.to_string())?
        .with_file_name(JOURNAL_FILE))
}

fn read_journal(path: &Path) -> Result<Option<Journal>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn write_journal(path: &Path, journal: &Journal) -> Result<(), String> {
    // The runner record already made this directory. Commit the original before calling reg add.
    let mut file = tempfile::NamedTempFile::new_in(path.parent().expect("journal directory"))
        .map_err(|error| error.to_string())?;
    serde_json::to_writer(file.as_file_mut(), journal).map_err(|error| error.to_string())?;
    file.as_file()
        .sync_all()
        .map_err(|error| error.to_string())?;
    file.persist_noclobber(path)
        .map_err(|error| error.to_string())?;
    crate::recovery::sync_parent(path).map_err(|error| error.to_string())
}

/// reg.exe's verdict on one command. Only the exit status is consulted: Proton does not reliably
/// forward reg.exe's standard output through the Steam runtime, so nothing is read from it.
pub(super) struct RegExit {
    success: bool,
}

// A validated runner's literal argv, with a fixed executable and arguments. No shell, inherited
// launch options, tool-controlled paths, or command taken from the DPI journal.
pub(super) fn runner<'a>(
    template: &'a ToolRunnerTemplate,
    install: &'a Path,
    prefix_lock: &'a LockGuard,
    mut cancel_setup: Option<&'a CancellationToken>,
) -> impl FnMut(&[&str]) -> Result<RegExit, String> + 'a {
    let mut environment = super::linux::tool_environment(std::env::vars_os(), template, None);
    environment.push(("WINEDLLOVERRIDES".into(), "reg.exe=b".into()));
    move |args| {
        let mut command_args = template.command_prefix[1..].to_vec();
        command_args.extend(args.iter().map(|arg| (*arg).to_string()));
        let spec = CommandSpec {
            program: PathBuf::from(&template.command_prefix[0]),
            args: command_args,
            environment: Some(environment.clone()),
            working_directory: Some(install.to_owned()),
        };
        // The first command sets the new size. A later restore must put it back even on cancel.
        linux_view::run_proton_command(&spec, prefix_lock, cancel_setup.take())
            .map(|status| RegExit {
                success: status.success(),
            })
            .map_err(|error| format!("reg.exe {} failed: {error}", args[1]))
    }
}

/// What the prefix's own registry file says `LogPixels` is.
///
/// Wine keeps HKCU in memory in the wineserver and saves it to `<prefix>/user.reg` on exit and
/// every 30 seconds (`save_period` in Wine's `server/registry.c`), so the file is the last saved
/// value and is never written to or confirmed against here: a stale read cannot fail a run.
fn read_scale(prefix: &Path) -> Result<RegistryValue, String> {
    let path = prefix.join(USER_REG);
    match std::fs::read(&path) {
        Ok(bytes) => parse_user_reg(&bytes).map_err(|error| {
            format!(
                "could not tell the tool scale from '{}'. {error}",
                path.display()
            )
        }),
        // A prefix Wine has never saved has no user hive, so the value really is unset.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(RegistryValue::Absent),
        Err(error) => Err(format!("could not read '{}'. {error}", path.display())),
    }
}

/// Read `LogPixels` out of Wine's text registry, format v2.
///
/// The file is `WINE REGISTRY Version 2`, then one `[Control Panel\\Desktop] 1700000000` header per
/// key — the escaped key name, then the optional time it was last written — then one
/// `"LogPixels"=dword:000000c0` line per value. Wine names the escapes it uses itself: `\\`, an
/// escape for each of the characters that would end the name or string, `\0` and octal for other
/// control characters, and `\xNNNN` for anything above ASCII (`dump_strW` in Wine's
/// `server/unicode.c`; the format note in `server/registry.c` says the same). This is similar to,
/// but not the same as, regedit's `.reg` files, which is why nothing here accepts them.
///
/// A file this cannot follow is "cannot tell", never "not set": guessing would journal a wrong
/// original and leave the prefix at the tool's scale.
fn parse_user_reg(bytes: &[u8]) -> Result<RegistryValue, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| format!("It is not the text Wine writes ({error})."))?;
    let mut lines = text.lines().peekable();
    if !lines
        .peek()
        .is_some_and(|line| line.starts_with("WINE REGISTRY Version "))
    {
        return Err("It does not start with Wine's registry header.".into());
    }
    let mut desktop = false;
    let mut value = RegistryValue::Absent;
    let mut seen = false;
    while let Some(line) = lines.next() {
        if line.starts_with('[') {
            desktop = section_name(line)?.eq_ignore_ascii_case(DESKTOP_SUBKEY);
            continue;
        }
        if !desktop || line.starts_with(';') || line.starts_with('#') || line.is_empty() {
            continue;
        }
        // A long value wraps: it ends in `\` and continues on indented lines.
        if line.ends_with('\\') {
            while lines.peek().is_some_and(|next| next.starts_with(' ')) {
                lines.next();
            }
        }
        let (name, data) = value_line(line)?;
        if !name.eq_ignore_ascii_case(LOG_PIXELS) {
            continue;
        }
        if seen {
            return Err("The Desktop key sets LogPixels more than once.".into());
        }
        seen = true;
        value = RegistryValue::Dword(
            data.strip_prefix("dword:")
                .filter(|hex| hex.len() == 8 && hex.chars().all(|c| c.is_ascii_hexdigit()))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .ok_or_else(|| format!("LogPixels is not a DWORD ('{data}')."))?,
        );
    }
    Ok(value)
}

/// `[Control Panel\\Desktop] 1700000000`: the escaped key name, then an optional save time.
fn section_name(line: &str) -> Result<String, String> {
    let header = format!("The section header '{line}' is not in Wine's format.");
    let rest = line.strip_prefix('[').ok_or_else(|| header.clone())?;
    let (name, tail) = rest.rsplit_once(']').ok_or_else(|| header.clone())?;
    let tail = tail.trim();
    if !tail.is_empty() && !tail.chars().all(|digit| digit.is_ascii_digit()) {
        return Err(header);
    }
    unescape(name)
}

/// `"LogPixels"=dword:000000c0`, or `@=...` for a key's own value.
fn value_line(line: &str) -> Result<(String, &str), String> {
    if let Some(rest) = line.strip_prefix('@') {
        let data = rest.strip_prefix('=').ok_or_else(|| {
            format!("The value line '{line}' has no '=' after the key's own name.")
        })?;
        return Ok((String::new(), data));
    }
    let rest = line
        .strip_prefix('"')
        .ok_or_else(|| format!("The line '{line}' in the Desktop key is not a value."))?;
    let mut closing = None;
    let mut escaped = false;
    for (index, character) in rest.char_indices() {
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '"' {
            closing = Some(index);
            break;
        }
    }
    let closing =
        closing.ok_or_else(|| format!("The value name in '{line}' has no closing quote."))?;
    let name = unescape(&rest[..closing])?;
    let data = rest[closing + 1..]
        .strip_prefix('=')
        .ok_or_else(|| format!("The value line '{line}' has no '=' after the name."))?;
    Ok((name, data))
}

/// Undo the escapes Wine's `dump_strW` writes. Anything else is a file this cannot follow.
///
/// Wine escapes UTF-16 code units, not characters: a character outside the Basic Multilingual
/// Plane (an emoji, which Proton's own prefix has in a key name under
/// `Control Panel\International`) is two `\x` escapes, a surrogate pair. So the text is rebuilt
/// as UTF-16 and decoded at the end; a lone surrogate becomes U+FFFD, which no name this looks for
/// contains.
fn unescape(escaped: &str) -> Result<String, String> {
    fn push(out: &mut Vec<u16>, character: char) {
        let mut units = [0u16; 2];
        out.extend_from_slice(character.encode_utf16(&mut units));
    }
    let mut out: Vec<u16> = Vec::with_capacity(escaped.len());
    let mut characters = escaped.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            push(&mut out, character);
            continue;
        }
        let Some(next) = characters.next() else {
            return Err(format!("'{escaped}' ends in a lone backslash."));
        };
        match next {
            'a' => push(&mut out, '\u{7}'),
            'b' => push(&mut out, '\u{8}'),
            't' => push(&mut out, '\t'),
            'n' => push(&mut out, '\n'),
            'v' => push(&mut out, '\u{b}'),
            'f' => push(&mut out, '\u{c}'),
            'r' => push(&mut out, '\r'),
            'e' => push(&mut out, '\u{1b}'),
            '\\' | '[' | ']' | '"' => push(&mut out, next),
            'x' => {
                let mut digits = String::new();
                while digits.len() < 4 {
                    match characters.clone().next() {
                        Some(digit) if digit.is_ascii_hexdigit() => {
                            digits.push(digit);
                            characters.next();
                        }
                        _ => break,
                    }
                }
                let unit = u16::from_str_radix(&digits, 16)
                    .map_err(|_| format!("'{escaped}' has a broken '\\x' escape."))?;
                out.push(unit);
            }
            '0'..='7' => {
                let mut digits = String::from(next);
                while digits.len() < 3 {
                    match characters.clone().next() {
                        Some(digit @ '0'..='7') => {
                            digits.push(digit);
                            characters.next();
                        }
                        _ => break,
                    }
                }
                let unit = u16::from_str_radix(&digits, 8)
                    .map_err(|_| format!("'{escaped}' has a broken octal escape."))?;
                out.push(unit);
            }
            other => return Err(format!("'{escaped}' has an unknown escape '\\{other}'.")),
        }
    }
    Ok(String::from_utf16_lossy(&out))
}

/// Why reg.exe did not set the value.
enum SetFailure {
    /// reg.exe ran and answered with a failure status, so the value did not change.
    Refused(String),
    /// reg.exe could not be followed to the end, so the value may or may not have changed.
    Unknown(String),
}

impl SetFailure {
    fn reason(self) -> String {
        match self {
            Self::Refused(reason) | Self::Unknown(reason) => reason,
        }
    }
}

fn set_dword(
    reg: &mut impl FnMut(&[&str]) -> Result<RegExit, String>,
    dpi: u32,
) -> Result<(), SetFailure> {
    let reason = || format!("reg.exe add could not set LogPixels to {dpi}");
    let result = reg(&[
        REG_EXE,
        "add",
        DESKTOP_KEY,
        "/v",
        LOG_PIXELS,
        "/t",
        "REG_DWORD",
        "/d",
        &dpi.to_string(),
        "/f",
    ])
    .map_err(SetFailure::Unknown)?;
    if result.success {
        Ok(())
    } else {
        Err(SetFailure::Refused(reason()))
    }
}

fn restore(
    path: &Path,
    prefix: &Path,
    original: RegistryValue,
    reg: &mut impl FnMut(&[&str]) -> Result<RegExit, String>,
) -> Result<(), String> {
    match original {
        RegistryValue::Dword(dpi) => set_dword(reg, dpi).map_err(SetFailure::reason)?,
        RegistryValue::Absent => {
            let deleted = reg(&[REG_EXE, "delete", DESKTOP_KEY, "/v", LOG_PIXELS, "/f"])?;
            // reg.exe fails to delete a value that is not there, which is what an interrupted
            // restore leaves (it removed the value, then lost the journal's removal). Proton has
            // waited for Wine to exit, and Wine saves the hive on exit, so the saved file is
            // current here: when it says the value is gone, the original is back.
            if !deleted.success && read_scale(prefix) != Ok(RegistryValue::Absent) {
                return Err("reg.exe delete could not remove LogPixels".into());
            }
        }
    }
    discard_journal(path)
}

/// Forget the override, after the original value is back or when reg.exe refused to set one.
fn discard_journal(path: &Path) -> Result<(), String> {
    std::fs::remove_file(path)
        .and_then(|()| crate::recovery::sync_parent(path))
        .map_err(|error| error.to_string())
}

fn restore_failure(path: &Path, error: String) -> String {
    format!(
        "Could not restore Windows tool DPI from '{}'. {error}",
        path.display()
    )
}

/// A run that could not be scaled still runs at the prefix's current scale, and its result says why.
fn unscaled<T>(
    result: Result<T, ToolError>,
    reason: impl std::fmt::Display,
) -> Result<(T, Option<String>), ToolError> {
    let note = format!("Ran at normal size: {reason}");
    match result {
        Ok(value) => Ok((value, Some(note))),
        Err(error) => Err(ToolError::Other(format!("{error}\n{note}"))),
    }
}

/// The caller holds the prefix lock through recovery, the override, the run, and restore.
pub(super) fn with_scale<T>(
    path: &Path,
    prefix: &Path,
    percent: u16,
    mut reg: impl FnMut(&[&str]) -> Result<RegExit, String>,
    run: impl FnOnce() -> Result<T, ToolError>,
    mut warn: impl FnMut(&str),
) -> Result<(T, Option<String>), ToolError> {
    if percent == 100 {
        return run().map(|result| (result, None));
    }
    // The override is a courtesy. If Agora cannot read, journal or set it, the tool still runs at
    // the prefix's current scale and the run's result says why, once, as a note. Only a failed
    // restore is worth an error: it leaves the prefix changed, and its journal keeps the original
    // for the next recovery.
    let original = match read_scale(prefix) {
        Ok(original) => original,
        Err(reason) => return unscaled(run(), reason),
    };
    if let Err(error) = write_journal(
        path,
        &Journal {
            prefix: prefix.to_owned(),
            original,
        },
    ) {
        return unscaled(
            run(),
            format!(
                "could not journal '{}' before setting LogPixels: {error}",
                path.display()
            ),
        );
    }
    match set_dword(&mut reg, 96 * u32::from(percent) / 100) {
        Ok(()) => {}
        Err(SetFailure::Refused(reason)) => {
            // Nothing was written, so the journal must not send a later run to rewrite a value
            // that is already there.
            let reason = match discard_journal(path) {
                Ok(()) => reason,
                Err(error) => {
                    format!(
                        "{reason}, and the journal '{}' stays: {error}",
                        path.display()
                    )
                }
            };
            return unscaled(run(), reason);
        }
        Err(SetFailure::Unknown(reason)) => {
            let reason = match restore(path, prefix, original, &mut reg) {
                Ok(()) => reason,
                Err(error) => {
                    let message = restore_failure(path, error);
                    warn(&message);
                    format!("{reason}\n{message}")
                }
            };
            return unscaled(run(), reason);
        }
    }
    let result = run();
    let warning = restore(path, prefix, original, &mut reg)
        .err()
        .map(|error| {
            let message = restore_failure(path, error);
            warn(&message);
            message
        });
    match (result, warning) {
        (Ok(result), warning) => Ok((result, warning)),
        (Err(error), None) => Err(error),
        (Err(error), Some(warning)) => Err(ToolError::Other(format!("{error}\n{warning}"))),
    }
}

fn recover_one(
    ctx: &Ctx,
    instance: &str,
    prefix: &Path,
    path: &Path,
    current_runner: Option<&ToolRunnerTemplate>,
    prefix_lock: &LockGuard,
) -> Result<bool, String> {
    // Read under the prefix lock. A writer that finished while we acquired it cleared the file.
    let Some(journal) = read_journal(path)? else {
        return Ok(false);
    };
    if journal.prefix != prefix {
        return Err("the journal is for a different Wine prefix".into());
    }
    let manifest = game_instance::get_manifest(ctx, instance).map_err(|error| error.to_string())?;
    let (install, _) =
        crate::game_wrap::instance_install(ctx, &manifest).map_err(|error| error.to_string())?;
    let validate = |mut template: ToolRunnerTemplate| {
        let validated = template.validate(ctx, &install, manifest.game.as_str())?;
        if validated != prefix {
            return Err("the Proton command opens a different Wine prefix".into());
        }
        Ok(template)
    };
    let recorded = wrap_log::read_tool_runner(ctx, instance)
        .and_then(|template| {
            template.ok_or_else(|| "the recorded Proton command is missing".into())
        })
        .and_then(validate);
    // Steam may have removed the recorded Proton version. The wrapper can recover with its
    // current command after the same validation, then refresh the record as usual.
    let template = recorded.or_else(|error| match current_runner {
        Some(template) => validate(template.clone()),
        None => Err(error),
    })?;
    restore(
        path,
        prefix,
        journal.original,
        &mut runner(&template, &install, prefix_lock, None),
    )?;
    Ok(true)
}

/// Recover this prefix even when another instance using it wrote the journal.
pub(crate) fn recover_prefix(
    ctx: &Ctx,
    instance: &str,
    prefix: &Path,
    current_runner: Option<&ToolRunnerTemplate>,
    prefix_lock: &LockGuard,
) -> Result<(), String> {
    let prefix = prefix.canonicalize().map_err(|error| {
        format!(
            "Could not resolve Wine prefix '{}' for Windows tool DPI recovery. {error}",
            prefix.display()
        )
    })?;
    let instances = game_instance::list(ctx).map_err(|error| error.to_string())?;
    let mut failures = Vec::new();
    for id in std::iter::once(instance).chain(
        instances
            .iter()
            .map(|record| record.instance_id.as_str())
            .filter(|&id| id != instance),
    ) {
        let path = journal_path(ctx, id)?;
        let result = match read_journal(&path) {
            Ok(Some(journal)) if journal.prefix == prefix => {
                recover_one(ctx, id, &prefix, &path, current_runner, prefix_lock)
            }
            Ok(Some(_)) if id == instance => {
                Err("this instance's recorded Wine prefix changed".into())
            }
            Err(error) if id == instance => Err(error),
            _ => continue,
        };
        if let Err(error) = result {
            failures.push(restore_failure(&path, error));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

/// Keep the recorded command available while there is a pending restore.
pub(crate) fn has_journal(ctx: &Ctx, instance: &str) -> Result<bool, String> {
    let path = journal_path(ctx, instance)?;
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn recover_at_startup(
    ctx: &Ctx,
    report: &mut crate::startup_recovery::StartupRecoveryReport,
) {
    let instances = match game_instance::list(ctx) {
        Ok(instances) => instances,
        Err(error) => {
            report.warnings.push(format!(
                "Could not look for Windows tool DPI journals. {error}"
            ));
            return;
        }
    };
    for instance in instances {
        let id = &instance.instance_id;
        let path = match journal_path(ctx, id) {
            Ok(path) => path,
            Err(error) => {
                report.warnings.push(format!(
                    "Could not look for the Windows tool DPI journal for {id}. {error}"
                ));
                continue;
            }
        };
        let result = (|| {
            let Some(journal) = read_journal(&path)? else {
                return Ok(false);
            };
            let prefix = journal
                .prefix
                .canonicalize()
                .map_err(|error| error.to_string())?;
            let lock = ctx
                .lock_manager
                .acquire_with_timeout(
                    LockResource::ProtonPrefix(prefix.clone()),
                    "restore Windows tool DPI",
                    Duration::ZERO,
                    None,
                )
                .map_err(|error| error.to_string())?;
            #[cfg(target_os = "linux")]
            if super::prefix::is_busy(&prefix).map_err(|error| error.to_string())? {
                return Err("Wait for the programs in this Proton prefix to close.".into());
            }
            recover_one(ctx, id, &prefix, &path, None, &lock)
        })();
        let line = match result {
            Ok(false) => continue,
            Ok(true) => {
                let line = format!("Restored Windows tool DPI after an interrupted run for {id}.");
                report.actions.push(line.clone());
                line
            }
            Err(error) => {
                let line = restore_failure(&path, error);
                report.warnings.push(line.clone());
                line
            }
        };
        log(ctx, &line);
    }
}

pub(super) fn log(ctx: &Ctx, message: &str) {
    wrap_log::WrapLog::for_paths(&ctx.paths)
        .start_tool(&wrap_log::timestamp(ctx))
        .say(message);
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// The Desktop key as Wine saves it, with the value or without it.
    fn user_reg(value: RegistryValue) -> Vec<u8> {
        let value = match value {
            RegistryValue::Dword(dpi) => format!("\"LogPixels\"=dword:{dpi:08x}\n"),
            RegistryValue::Absent => String::new(),
        };
        format!(
            "WINE REGISTRY Version 2\n\
             ;; All keys relative to \\\\User\\\\S-1-5-21-0-0-0-1000\n\n\
             #arch=win64\n\
             [Control Panel\\\\Desktop] 1700000000\n\
             #time=1d00000000000000\n\
             {value}"
        )
        .into_bytes()
    }

    /// A prefix whose `user.reg` holds one value, and a reg.exe stand-in that edits that file.
    struct FakeReg {
        prefix: PathBuf,
        args: RefCell<Vec<Vec<String>>>,
        /// The value the stand-in answers with a failure status, leaving the file alone.
        refuse: Cell<Option<RegistryValue>>,
    }

    impl FakeReg {
        fn new(prefix: &Path, value: RegistryValue) -> Self {
            std::fs::write(prefix.join(USER_REG), user_reg(value)).unwrap();
            Self {
                prefix: prefix.to_owned(),
                args: RefCell::default(),
                refuse: Cell::new(None),
            }
        }

        fn value(&self) -> RegistryValue {
            parse_user_reg(&std::fs::read(self.prefix.join(USER_REG)).unwrap()).unwrap()
        }

        fn operations(&self) -> Vec<String> {
            self.args
                .borrow()
                .iter()
                .map(|args| args[1].clone())
                .collect()
        }

        fn run(&self, args: &[&str]) -> Result<RegExit, String> {
            self.args
                .borrow_mut()
                .push(args.iter().map(|arg| (*arg).into()).collect());
            let target = match args {
                [REG_EXE, "add", DESKTOP_KEY, "/v", LOG_PIXELS, "/t", "REG_DWORD", "/d", dpi, "/f"] => {
                    RegistryValue::Dword(dpi.parse().unwrap())
                }
                [REG_EXE, "delete", DESKTOP_KEY, "/v", LOG_PIXELS, "/f"] => RegistryValue::Absent,
                _ => panic!("unexpected argv: {args:?}"),
            };
            let success = self.refuse.get() != Some(target);
            if success {
                std::fs::write(self.prefix.join(USER_REG), user_reg(target)).unwrap();
            }
            Ok(RegExit { success })
        }
    }

    /// Proton's default prefix has a key named with three globe emoji under
    /// `Control Panel\International`, which Wine saves as UTF-16 surrogate pairs (seen on a real
    /// Proton Experimental prefix, 2026-12-08). Reading it must not fail the whole file.
    #[test]
    fn a_key_named_with_emoji_does_not_stop_the_read() {
        let emoji = "[Control Panel\\\\International\\\\\\xd83c\\xdf0e\\xd83c\\xdf0f\\xd83c\\xdf0d] 1700000000\n\
                     #time=1d00000000000000\n\
                     \"Default\"=\"\\xd83c\\xdf0e\"\n";
        for value in [RegistryValue::Dword(144), RegistryValue::Absent] {
            let mut body = String::from_utf8(user_reg(value)).unwrap();
            let header = body.find("[Control Panel").unwrap();
            body.insert_str(header, emoji);
            assert_eq!(parse_user_reg(body.as_bytes()), Ok(value), "{body}");
            body.push('\n');
            body.push_str(emoji);
            assert_eq!(parse_user_reg(body.as_bytes()), Ok(value), "{body}");
        }
        assert_eq!(
            unescape("\\xd83c\\xdf0e\\xd83c\\xdf0f\\xd83c\\xdf0d").as_deref(),
            Ok("\u{1F30E}\u{1F30F}\u{1F30D}")
        );
        // A lone surrogate is not a character; it reads as U+FFFD instead of failing.
        assert_eq!(unescape("a\\xd83cb").as_deref(), Ok("a\u{FFFD}b"));
        // `\x` with no hex digit after it is still a file this cannot follow.
        assert!(unescape("\\xg").is_err());
    }

    #[test]
    fn the_saved_prefix_registry_is_read_without_reg_exe() {
        for (body, expected) in [
            // The value and its section, as Wine saves them: the name's backslashes doubled and
            // the DWORD in eight hex digits.
            (
                "[Control Panel\\\\Desktop] 1700000000\n#time=1d1\n\"LogPixels\"=dword:000000c0\n",
                RegistryValue::Dword(192),
            ),
            // A section without the value: the value really is unset.
            (
                "[Control Panel\\\\Desktop] 1700000000\n\"Other\"=dword:00000001\n",
                RegistryValue::Absent,
            ),
            // No Desktop section at all.
            (
                "[Software\\\\Wine] 1700000000\n\"LogPixels\"=dword:000000c0\n",
                RegistryValue::Absent,
            ),
            // A key that only starts with the Desktop key is a different key.
            (
                "[Control Panel\\\\Desktop\\\\Extras] 1700000000\n\"LogPixels\"=dword:000000c0\n",
                RegistryValue::Absent,
            ),
            (
                "[Control Panel\\\\Desktop2] 1700000000\n\"LogPixels\"=dword:000000c0\n",
                RegistryValue::Absent,
            ),
            // Escaped backslashes inside the name, and a header with no save time.
            (
                "[Control Panel\\\\Desk\\\\top]\n\"LogPixels\"=dword:000000c0\n",
                RegistryValue::Absent,
            ),
            (
                "[Control Panel\\\\Desktop]\n\"LogPixels\"=dword:00000064\n",
                RegistryValue::Dword(100),
            ),
            // A long value Wine wrapped, then LogPixels.
            (
                "[Control Panel\\\\Desktop] 1700000000\n\"Long\"=hex:00,01,02,03,\\\n  04,05\n\"LogPixels\"=dword:00000084\n",
                RegistryValue::Dword(132),
            ),
        ] {
            let file = format!("WINE REGISTRY Version 2\n\n{body}");
            assert_eq!(parse_user_reg(file.as_bytes()).unwrap(), expected, "{body}");
            let crlf = file.replace('\n', "\r\n");
            assert_eq!(parse_user_reg(crlf.as_bytes()).unwrap(), expected, "{body}");
        }
    }

    #[test]
    fn a_prefix_registry_that_cannot_be_followed_is_cannot_tell() {
        for body in [
            // Not Wine's file at all.
            "LogPixels=dword:000000c0\n",
            "",
            // The right key, but a value this could not put back as it was.
            "WINE REGISTRY Version 2\n[Control Panel\\\\Desktop] 1\n\"LogPixels\"=\"96\"\n",
            "WINE REGISTRY Version 2\n[Control Panel\\\\Desktop] 1\n\"LogPixels\"=hex:00,00,00,00\n",
            "WINE REGISTRY Version 2\n[Control Panel\\\\Desktop] 1\n\"LogPixels\"=dword:0000060\n",
            // The same value twice.
            "WINE REGISTRY Version 2\n[Control Panel\\\\Desktop] 1\n\"LogPixels\"=dword:00000060\n\"LogPixels\"=dword:00000060\n",
            // A header or a value that does not parse.
            "WINE REGISTRY Version 2\n[Control Panel\\\\Desktop\n",
            "WINE REGISTRY Version 2\n[Control Panel\\\\Desktop] soon\n",
            "WINE REGISTRY Version 2\n[Control Panel\\\\Desktop] 1\n\"LogPixels=dword:00000060\n",
            "WINE REGISTRY Version 2\n[Control Panel\\\\Desktop] 1\n\"Log\\qPixels\"=dword:00000060\n",
        ] {
            assert!(parse_user_reg(body.as_bytes()).is_err(), "{body}");
        }
        assert!(
            parse_user_reg(b"WINE REGISTRY Version 2\n[Control Panel\\Desktop] 1\n\xff").is_err()
        );
    }

    #[test]
    fn journals_the_original_before_running_at_144_and_restores_it_or_deletes_it() {
        for (original, last_op) in [
            (RegistryValue::Dword(120), "add"),
            (RegistryValue::Absent, "delete"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(JOURNAL_FILE);
            let reg = FakeReg::new(directory.path(), original);
            let (_, note) = with_scale(
                &path,
                directory.path(),
                150,
                |args| {
                    if args[1] == "add" {
                        let journal = read_journal(&path).unwrap().unwrap();
                        assert_eq!(journal.original, original);
                    }
                    reg.run(args)
                },
                || {
                    assert_eq!(reg.value(), RegistryValue::Dword(144));
                    Ok(())
                },
                |message| panic!("{message}"),
            )
            .unwrap();
            assert_eq!(reg.operations(), ["add", last_op]);
            assert_eq!(reg.value(), original);
            assert!(note.is_none());
            assert!(!path.exists());
        }
    }

    #[test]
    fn one_hundred_percent_runs_without_a_registry_command() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        let (ran, note) = with_scale(
            &path,
            directory.path(),
            100,
            |args| panic!("{args:?}"),
            || Ok(true),
            |message| panic!("{message}"),
        )
        .unwrap();
        assert!(ran);
        assert!(note.is_none());
        assert!(!path.exists());
    }

    #[test]
    fn a_crash_leaves_the_original_for_the_next_run_to_restore_first() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        let reg = FakeReg::new(directory.path(), RegistryValue::Dword(120));
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = with_scale::<()>(
                &path,
                directory.path(),
                150,
                |args| reg.run(args),
                || panic!("simulated crash"),
                |message| panic!("{message}"),
            );
        }));
        assert!(crashed.is_err());
        assert_eq!(reg.value(), RegistryValue::Dword(144));
        reg.args.borrow_mut().clear();
        let journal = read_journal(&path).unwrap().unwrap();
        restore(&path, directory.path(), journal.original, &mut |args| {
            reg.run(args)
        })
        .unwrap();
        with_scale(
            &path,
            directory.path(),
            175,
            |args| reg.run(args),
            || Ok(()),
            |message| panic!("{message}"),
        )
        .unwrap();
        assert_eq!(reg.operations(), ["add", "add", "add"]);
        assert_eq!(reg.args.borrow()[0][8], "120");
        assert_eq!(reg.value(), RegistryValue::Dword(120));
    }

    #[test]
    fn a_failed_restore_is_reported_and_the_journal_survives() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        let reg = FakeReg::new(directory.path(), RegistryValue::Dword(120));
        reg.refuse.set(Some(RegistryValue::Dword(120)));
        let mut logged = String::new();
        let (_, warning) = with_scale(
            &path,
            directory.path(),
            150,
            |args| reg.run(args),
            || Ok(()),
            |message| logged = message.to_owned(),
        )
        .unwrap();
        assert_eq!(warning.as_deref(), Some(logged.as_str()));
        assert!(logged.contains("Could not restore Windows tool DPI"));
        assert!(logged.contains("reg.exe add"));
        assert_eq!(
            read_journal(&path).unwrap().unwrap().original,
            RegistryValue::Dword(120)
        );
        assert_eq!(reg.value(), RegistryValue::Dword(144));
    }

    /// reg.exe fails to delete a value that is already gone. An interrupted restore removes the
    /// value and leaves the journal (2026-12-08, Ubuntu: every later tool then failed with
    /// "reg.exe delete could not remove LogPixels"). Gone is what the restore wanted.
    #[test]
    fn deleting_a_value_that_is_already_gone_completes_the_restore() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        std::fs::write(&path, b"journal").unwrap();
        let reg = FakeReg::new(directory.path(), RegistryValue::Absent);
        reg.refuse.set(Some(RegistryValue::Absent));
        restore(
            &path,
            directory.path(),
            RegistryValue::Absent,
            &mut |args| reg.run(args),
        )
        .unwrap();
        assert!(!path.exists());

        // Still there and refused: the restore did not happen, and the journal stays.
        std::fs::write(&path, b"journal").unwrap();
        let reg = FakeReg::new(directory.path(), RegistryValue::Dword(192));
        reg.refuse.set(Some(RegistryValue::Absent));
        let error = restore(
            &path,
            directory.path(),
            RegistryValue::Absent,
            &mut |args| reg.run(args),
        )
        .unwrap_err();
        assert!(error.contains("could not remove LogPixels"), "{error}");
        assert!(path.exists());
        assert_eq!(reg.value(), RegistryValue::Dword(192));
    }

    #[test]
    fn a_refused_reg_add_runs_the_tool_at_the_current_scale_and_says_so() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        let reg = FakeReg::new(directory.path(), RegistryValue::Dword(120));
        reg.refuse.set(Some(RegistryValue::Dword(144)));
        let mut ran = false;
        let (_, note) = with_scale(
            &path,
            directory.path(),
            150,
            |args| reg.run(args),
            || {
                ran = true;
                Ok(())
            },
            |message| panic!("{message}"),
        )
        .unwrap();
        assert!(ran);
        let note = note.unwrap();
        assert!(note.starts_with("Ran at normal size: "), "{note}");
        assert!(note.contains("144"), "{note}");
        assert_eq!(reg.operations(), ["add"]);
        assert_eq!(reg.value(), RegistryValue::Dword(120));
        assert!(!path.exists());
    }

    #[test]
    fn a_registry_file_that_cannot_be_read_runs_the_tool_without_touching_the_registry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        // A prefix Wine has never saved: the value really is unset.
        assert_eq!(read_scale(directory.path()).unwrap(), RegistryValue::Absent);
        std::fs::write(directory.path().join(USER_REG), "not Wine's registry").unwrap();
        let (ran, note) = with_scale(
            &path,
            directory.path(),
            150,
            |args| panic!("unexpected argv: {args:?}"),
            || Ok(true),
            |message| panic!("{message}"),
        )
        .unwrap();
        assert!(ran);
        let note = note.unwrap();
        assert!(note.starts_with("Ran at normal size: "), "{note}");
        assert!(note.contains(USER_REG), "{note}");
        assert!(!path.exists());
    }

    #[test]
    fn a_journal_that_cannot_be_written_runs_the_tool_without_touching_the_registry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gone").join(JOURNAL_FILE);
        let reg = FakeReg::new(directory.path(), RegistryValue::Dword(120));
        let (ran, note) = with_scale(
            &path,
            directory.path(),
            150,
            |args| reg.run(args),
            || Ok(true),
            |message| panic!("{message}"),
        )
        .unwrap();
        assert!(ran);
        let note = note.unwrap();
        assert!(note.starts_with("Ran at normal size: "), "{note}");
        assert!(note.contains("could not journal"), "{note}");
        assert!(reg.operations().is_empty());
        assert_eq!(reg.value(), RegistryValue::Dword(120));
    }

    #[test]
    fn a_reg_exe_that_never_answers_keeps_the_journal_and_the_run_says_so() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        std::fs::write(
            directory.path().join(USER_REG),
            user_reg(RegistryValue::Dword(120)),
        )
        .unwrap();
        let mut logged = String::new();
        let (ran, note) = with_scale(
            &path,
            directory.path(),
            150,
            |args| Err(format!("reg.exe {} failed: the Proton prefix", args[1])),
            || Ok(true),
            |message| logged = message.to_owned(),
        )
        .unwrap();
        assert!(ran);
        let note = note.unwrap();
        assert!(note.starts_with("Ran at normal size: "), "{note}");
        assert!(note.contains("the Proton prefix"), "{note}");
        assert!(
            logged.contains("Could not restore Windows tool DPI"),
            "{logged}"
        );
        assert_eq!(
            read_journal(&path).unwrap().unwrap().original,
            RegistryValue::Dword(120)
        );
    }

    #[test]
    fn a_tool_that_fails_after_an_unreadable_scale_still_reports_the_note() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        std::fs::write(directory.path().join(USER_REG), "").unwrap();
        let error = with_scale::<()>(
            &path,
            directory.path(),
            150,
            |args| panic!("unexpected argv: {args:?}"),
            || Err(ToolError::Invalid("the tool refused to start".into())),
            |message| panic!("{message}"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("the tool refused to start"), "{error}");
        assert!(error.contains("Ran at normal size: "), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn only_a_fixed_setting_overrides_the_screen_and_an_explicit_flag_overrides_the_setting() {
        let directory = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_testing(directory.path().into());
        crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        assert_eq!(ToolScale::Screen(190).resolve(&ctx).unwrap(), 190);
        assert_eq!(ToolScale::Auto.resolve(&ctx).unwrap(), 100);
        let settings = crate::settings::SettingsService::new(ctx.clone());
        settings
            .set_registered(LINUX_TOOL_SCALE_SETTING, &serde_json::json!("125"))
            .unwrap();
        assert_eq!(ToolScale::Screen(190).resolve(&ctx).unwrap(), 125);
        assert_eq!(ToolScale::Auto.resolve(&ctx).unwrap(), 125);
        assert_eq!(ToolScale::Explicit(225).resolve(&ctx).unwrap(), 225);
        for percent in [99, 301] {
            assert!(ToolScale::Screen(percent).resolve(&ctx).is_err());
            assert!(ToolScale::Explicit(percent).resolve(&ctx).is_err());
        }
    }
}
