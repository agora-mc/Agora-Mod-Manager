//! Temporary LogPixels overrides for curated Proton tool runs.

use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{ToolError, LINUX_TOOL_SCALE_SETTING};
use crate::ctx::Ctx;
use crate::game_instance;
use crate::lock_manager::LockResource;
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
            .and_then(|value| value.parse().ok())
            .unwrap_or(fallback))
    }
}

const JOURNAL_FILE: &str = "tool-dpi.json";
const CONTROL_PANEL_KEY: &str = r"HKEY_CURRENT_USER\Control Panel";
const DESKTOP_KEY: &str = r"HKEY_CURRENT_USER\Control Panel\Desktop";
const REG_EXE: &str = r"C:\windows\system32\reg.exe";
const LOG_PIXELS: &str = "LogPixels";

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

pub(super) struct RegOutput {
    success: bool,
    stdout: Vec<u8>,
}

// A validated runner's literal argv, with a fixed executable and arguments. No shell, inherited
// launch options, tool-controlled paths, or command taken from the DPI journal.
pub(super) fn runner<'a>(
    template: &'a ToolRunnerTemplate,
    install: &'a Path,
) -> impl FnMut(&[&str]) -> Result<RegOutput, String> + 'a {
    let environment = super::linux::tool_environment(std::env::vars_os(), template, None);
    move |args| {
        let mut command = Command::new(&template.command_prefix[0]);
        command
            .args(&template.command_prefix[1..])
            .args(args)
            .current_dir(install)
            .env_clear()
            .envs(environment.iter().cloned())
            .env("WINEDLLOVERRIDES", "reg.exe=b");
        run_reg(command).map_err(|error| format!("reg.exe {} failed: {error}", args[1]))
    }
}

fn run_reg(mut command: Command) -> std::io::Result<RegOutput> {
    let mut stdout = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    // A recorded waitforexitandrun may wait for a Wine process outside Agora. Bound that wait
    // so a failed recovery does not hold up the wrapper indefinitely.
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            #[cfg(target_os = "linux")]
            // This child's process group was created at spawn. Signal the group before reaping.
            unsafe {
                libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL)
            };
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for Proton",
            ));
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    stdout.rewind()?;
    let mut bytes = Vec::new();
    stdout.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err(std::io::Error::other("registry reply exceeded 1 MiB"));
    }
    Ok(RegOutput {
        success: status.success(),
        stdout: bytes,
    })
}

fn query(
    reg: &mut impl FnMut(&[&str]) -> Result<RegOutput, String>,
) -> Result<RegistryValue, String> {
    // A missing /v result and a failed query both exit 1. Query the key and only accept absence
    // from a successful listing. Wine emits a newline even if the key is empty.
    let output = reg(&[REG_EXE, "query", DESKTOP_KEY])?;
    if !output.success {
        let parent = reg(&[REG_EXE, "query", CONTROL_PANEL_KEY])?;
        let listing = registry_listing(&parent, CONTROL_PANEL_KEY)?;
        if !listing
            .lines()
            .any(|line| line.eq_ignore_ascii_case(DESKTOP_KEY))
        {
            return Ok(RegistryValue::Absent);
        }
        return Err("reg.exe query did not return the Desktop registry key".into());
    }
    let listing = registry_listing(&output, DESKTOP_KEY)?;
    let mut value = RegistryValue::Absent;
    for line in listing.lines().filter(|line| line.starts_with([' ', '\t'])) {
        let mut fields = line.split_whitespace();
        if !fields
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(LOG_PIXELS))
        {
            continue;
        }
        if value != RegistryValue::Absent || fields.next() != Some("REG_DWORD") {
            return Err("reg.exe query returned an unexpected LogPixels value or type".into());
        }
        let data = fields.next().filter(|_| fields.next().is_none());
        let dpi = data
            .and_then(|data| {
                if let Some(hex) = data.strip_prefix("0x").or_else(|| data.strip_prefix("0X")) {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    data.parse().ok()
                }
            })
            .ok_or("reg.exe query returned an invalid LogPixels DWORD")?;
        value = RegistryValue::Dword(dpi);
    }
    Ok(value)
}

fn registry_listing<'a>(
    output: &'a RegOutput,
    key: &str,
) -> Result<std::borrow::Cow<'a, str>, String> {
    let listing = String::from_utf8_lossy(&output.stdout);
    let empty_key = matches!(listing.as_ref(), "\r\n" | "\n");
    let named_key = listing.lines().any(|line| {
        line == key
            || line
                .strip_prefix(key)
                .is_some_and(|suffix| suffix.starts_with('\\'))
    });
    if output.success && (empty_key || named_key) {
        Ok(listing)
    } else {
        Err(format!("reg.exe query did not identify '{key}'"))
    }
}

fn set_dword(
    reg: &mut impl FnMut(&[&str]) -> Result<RegOutput, String>,
    dpi: u32,
) -> Result<(), String> {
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
    ])?;
    result
        .success
        .then_some(())
        .ok_or_else(|| format!("reg.exe add could not set LogPixels to {dpi}"))
}

fn restore(
    path: &Path,
    original: RegistryValue,
    reg: &mut impl FnMut(&[&str]) -> Result<RegOutput, String>,
) -> Result<(), String> {
    match original {
        RegistryValue::Dword(dpi) => set_dword(reg, dpi)?,
        RegistryValue::Absent => {
            let deleted = reg(&[REG_EXE, "delete", DESKTOP_KEY, "/v", LOG_PIXELS, "/f"])?;
            if !deleted.success && query(reg)? != RegistryValue::Absent {
                return Err("reg.exe delete could not remove LogPixels".into());
            }
        }
    }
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

/// The caller holds the prefix lock through recovery, the override, the run, and restore.
pub(super) fn with_scale<T>(
    path: &Path,
    prefix: &Path,
    percent: u16,
    mut reg: impl FnMut(&[&str]) -> Result<RegOutput, String>,
    run: impl FnOnce() -> Result<T, ToolError>,
    mut warn: impl FnMut(&str),
) -> Result<(T, Option<String>), ToolError> {
    if percent == 100 {
        return run().map(|result| (result, None));
    }
    let apply_error =
        |error| ToolError::Other(format!("Could not apply Windows tool scale. {error}"));
    let original = query(&mut reg).map_err(apply_error)?;
    write_journal(
        path,
        &Journal {
            prefix: prefix.to_owned(),
            original,
        },
    )
    .map_err(|error| {
        apply_error(format!(
            "Cannot journal '{}' before setting LogPixels: {error}",
            path.display()
        ))
    })?;
    let result = set_dword(&mut reg, 96 * u32::from(percent) / 100)
        .map_err(apply_error)
        .and_then(|()| run());
    let warning = restore(path, original, &mut reg).err().map(|error| {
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
    restore(path, journal.original, &mut runner(&template, &install))?;
    Ok(true)
}

/// Recover this prefix even when another instance using it wrote the journal.
pub(crate) fn recover_prefix(
    ctx: &Ctx,
    instance: &str,
    prefix: &Path,
    current_runner: Option<&ToolRunnerTemplate>,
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
                recover_one(ctx, id, &prefix, &path, current_runner)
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
            let _lock = ctx
                .lock_manager
                .acquire_with_timeout(
                    LockResource::ProtonPrefix(prefix.clone()),
                    "restore Windows tool DPI",
                    Duration::ZERO,
                    None,
                )
                .map_err(|error| error.to_string())?;
            recover_one(ctx, id, &prefix, &path, None)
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

    struct FakeReg {
        args: RefCell<Vec<Vec<String>>>,
        value: Cell<RegistryValue>,
        refuse: Cell<Option<RegistryValue>>,
    }

    impl FakeReg {
        fn new(value: RegistryValue) -> Self {
            Self {
                args: RefCell::default(),
                value: Cell::new(value),
                refuse: Cell::new(None),
            }
        }

        fn run(&self, args: &[&str]) -> Result<RegOutput, String> {
            self.args
                .borrow_mut()
                .push(args.iter().map(|arg| (*arg).into()).collect());
            let stdout = match args {
                [REG_EXE, "query", DESKTOP_KEY] => {
                    let row = match self.value.get() {
                        RegistryValue::Absent => "    OtherSetting    REG_SZ    example".into(),
                        RegistryValue::Dword(dpi) => {
                            format!("    LogPixels    REG_DWORD    0x{dpi:x}")
                        }
                    };
                    return Ok(RegOutput {
                        success: true,
                        stdout: format!("\r\n{DESKTOP_KEY}\r\n{row}\r\n").into_bytes(),
                    });
                }
                [REG_EXE, "add", DESKTOP_KEY, "/v", LOG_PIXELS, "/t", "REG_DWORD", "/d", dpi, "/f"] => {
                    RegistryValue::Dword(dpi.parse().unwrap())
                }
                [REG_EXE, "delete", DESKTOP_KEY, "/v", LOG_PIXELS, "/f"] => RegistryValue::Absent,
                _ => panic!("unexpected argv: {args:?}"),
            };
            let success = self.refuse.get() != Some(stdout);
            if success {
                self.value.set(stdout);
            }
            Ok(RegOutput {
                success,
                stdout: vec![],
            })
        }

        fn operations(&self) -> Vec<String> {
            self.args
                .borrow()
                .iter()
                .map(|args| args[1].clone())
                .collect()
        }
    }

    #[test]
    fn journals_the_original_before_running_at_144_and_restores_it_or_deletes_it() {
        for (original, last_op) in [
            (RegistryValue::Dword(110), "add"),
            (RegistryValue::Absent, "delete"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join(JOURNAL_FILE);
            let reg = FakeReg::new(original);
            let (_, warning) = with_scale(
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
                    assert_eq!(reg.value.get(), RegistryValue::Dword(144));
                    Ok(())
                },
                |message| panic!("{message}"),
            )
            .unwrap();
            assert_eq!(reg.operations(), ["query", "add", last_op]);
            assert_eq!(reg.value.get(), original);
            assert!(warning.is_none());
            assert!(!path.exists());
        }
    }

    #[test]
    fn one_hundred_percent_runs_without_a_registry_command() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        let (ran, warning) = with_scale(
            &path,
            directory.path(),
            100,
            |args| panic!("{args:?}"),
            || Ok(true),
            |message| panic!("{message}"),
        )
        .unwrap();
        assert!(ran);
        assert!(warning.is_none());
        assert!(!path.exists());
    }

    #[test]
    fn a_crash_leaves_the_original_for_the_next_run_to_restore_first() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        let reg = FakeReg::new(RegistryValue::Dword(120));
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
        assert_eq!(reg.value.get(), RegistryValue::Dword(144));
        reg.args.borrow_mut().clear();
        let journal = read_journal(&path).unwrap().unwrap();
        restore(&path, journal.original, &mut |args| reg.run(args)).unwrap();
        with_scale(
            &path,
            directory.path(),
            175,
            |args| reg.run(args),
            || Ok(()),
            |message| panic!("{message}"),
        )
        .unwrap();
        assert_eq!(reg.operations(), ["add", "query", "add", "add"]);
        assert_eq!(reg.args.borrow()[0][8], "120");
        assert_eq!(reg.value.get(), RegistryValue::Dword(120));
    }

    #[test]
    fn a_failed_restore_is_reported_and_the_journal_survives() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        let reg = FakeReg::new(RegistryValue::Dword(120));
        reg.refuse.set(Some(reg.value.get()));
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

    #[test]
    fn malformed_registry_output_or_the_wrong_value_type_refuses_to_write_or_launch() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(JOURNAL_FILE);
        for response in ["", "unrelated output", "    LogPixels    REG_SZ    120"] {
            assert!(with_scale::<()>(
                &path,
                directory.path(),
                150,
                |args| {
                    assert_eq!(args, [REG_EXE, "query", DESKTOP_KEY]);
                    Ok(RegOutput {
                        success: true,
                        stdout: response.as_bytes().to_vec(),
                    })
                },
                || panic!("a failed query must not start the tool"),
                |message| panic!("{message}"),
            )
            .is_err());
            assert!(!path.exists());
        }
    }
}
