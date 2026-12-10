//! Build a curated tool's output with the Steam command recorded by the wrapper.

use std::ffi::OsString;

use agora_game_api::{LaunchValue, LinuxToolBuild};

use super::*;
use crate::linux_view::{self, CommandSpec, ViewOutcome, ViewRequest};
use crate::lock_manager::{LockRefusal, LockResource};
use crate::wrap_log;

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    ctx: &Ctx,
    guard: &InstanceGuard,
    definition: &GameDefinition,
    tool: &ToolDefinition,
    base: &BaseManifest,
    declared: &LaunchRecipe,
    cancel: &CancellationToken,
    scope_item: Option<&str>,
    options: ToolRunOptions,
) -> Result<RunOutcome, ToolError> {
    let instance_id = guard.instance_id();
    let build = tool.linux_build.as_ref().ok_or_else(|| {
        ToolError::Invalid(format!(
            "{} does not have a Linux build recipe yet.",
            tool.name
        ))
    })?;
    // Linux never runs a tool in the same prefix as a live wrapper. An explicit Windows-style
    // "run while playing" answer cannot override this check.
    crate::instance_runtime::ensure_game_not_running(ctx, instance_id, "building tool output")
        .map_err(ToolError::Invalid)?;
    let mut runner = wrap_log::read_tool_runner(ctx, instance_id).map_err(ToolError::Invalid)?
        .ok_or_else(|| ToolError::Invalid(format!(
            "Start {} once from Steam with Agora's launch options, so Agora can see which Proton it uses. Then build {} again.",
            definition.name, tool.name,
        )))?;
    let install = &base.source_location;
    let prefix = runner
        .validate(ctx, install, &definition.name)
        .map_err(ToolError::Invalid)?;
    // Folders Steam listed for the game's container or as libraries that this run will not use.
    // They are said once each, here and in the wrap log beside the launch that recorded them: the
    // player can see what the tool is missing, and the build goes on.
    if !runner.left_out().is_empty() {
        let at = wrap_log::timestamp(ctx);
        let mut entry = wrap_log::WrapLog::for_paths(&ctx.paths).start_tool(&at);
        for notice in runner.left_out() {
            eprintln!("{notice}");
            entry.say(notice);
        }
    }
    let prefix_lock = ctx
        .lock_manager
        .acquire_with_timeout_typed(
            LockResource::ProtonPrefix(prefix.clone()),
            "use Wine prefix",
            Duration::ZERO,
            Some(cancel),
        )
        .map_err(|error| match error {
            LockRefusal::Held(_) => ToolError::Invalid(format!(
                "Another Agora run is using the {} Proton prefix.",
                definition.name
            )),
            LockRefusal::Unavailable(error) => ToolError::Other(error.to_string()),
        })?;
    if cancel.is_cancelled() {
        return Err(ToolError::Invalid("The tool build was cancelled.".into()));
    }
    let instance_dir = ctx.paths.instance_dir(instance_id)?;
    // The instance guard excludes other tool runs. The prefix lock also outlives a killed
    // tool owner until its supervisor stops the process tree.
    #[cfg(target_os = "linux")]
    linux_view::work_dirs::sweep(&instance_dir, true, |warning| {
        eprintln!("{warning}");
        wrap_log::WrapLog::for_paths(&ctx.paths)
            .start_tool(&wrap_log::timestamp(ctx))
            .say(warning);
    });
    let normal_size = !tool.scales_with_screen && !matches!(options.scale, ToolScale::Explicit(_));
    let mut percent = if normal_size {
        100
    } else {
        options.scale.resolve(ctx)?
    };
    let z_drive = prefix.join("dosdevices/z:");
    let z_root = std::fs::canonicalize(&z_drive).map_err(|error| {
        ToolError::Invalid(format!(
            "The Proton Z: drive '{}' could not be read: {error}",
            z_drive.display()
        ))
    })?;
    if z_root != Path::new("/") {
        return Err(ToolError::Invalid(
            "The Proton prefix needs Z: mapped to the Linux filesystem root.".into(),
        ));
    }
    #[cfg(target_os = "linux")]
    prefix::check(&prefix, definition, options.end_running)?;
    // A scale an earlier run left behind that cannot be put back never stops a tool. This run
    // leaves the prefix's scale alone instead: scaling on top would journal the leftover value as
    // the original, and the next run tries the restore again.
    let recovery_note = dpi::recover_prefix(ctx, instance_id, &prefix, Some(&runner), &prefix_lock)
        .err()
        .map(|message| {
            dpi::log(ctx, &message);
            percent = 100;
            format!("Ran without changing the tool scale: {message}")
        });
    if cancel.is_cancelled() {
        return Err(ToolError::Invalid("The tool build was cancelled.".into()));
    }

    game_tool_swap::recover_game(ctx, definition)?;
    let deployed = deploy_locked(ctx, guard, definition, DeployMode::Virtual)?;
    crate::game_wrap::narrate_plugin_warnings(&deployed, &mut |line| eprintln!("{line}"));
    let farm = deployment_folder(base, instance_id)?;
    let roots = LaunchRoots {
        runtime: farm.clone(),
        install: Some(farm.clone()),
        base: Some(farm.clone()),
    };
    let launch = resolve_tool_launch(tool, &roots, None, declared, true)?;
    let exe = mounted_path(&launch.program, &farm, install)?;
    let cwd = mounted_path(&launch.cwd, &farm, install)?;
    let temporary = tempfile::Builder::new()
        .prefix("tool-view-")
        .tempdir_in(&instance_dir)?;
    let upper = temporary.path().join("upper");
    let work = temporary.path().join("work");
    let staging = temporary.path().join("output");
    let writable = instance_dir.join("writable");
    for directory in [&upper, &work, &staging, &writable] {
        std::fs::create_dir_all(directory)?;
    }
    let fingerprint = input_fingerprint_scoped(ctx, instance_id, definition, tool, scope_item)?;
    let mut args = runner.command_prefix[1..].to_vec();
    args.push(path_text(&exe)?.into());
    let mut tool_args = translated_args(&tool.launch, &launch.args, &farm, install)?;
    let mod_output = match build {
        LinuxToolBuild::Argument { flag, mount } => {
            let output = staging.join(mount.as_str());
            std::fs::create_dir_all(&output)?;
            let position = tool_args
                .iter()
                .position(|arg| arg == flag)
                .and_then(|index| tool_args.get_mut(index + 1))
                .ok_or_else(|| {
                    ToolError::Invalid(format!("{} needs an output path after {flag}.", tool.name))
                })?;
            *position = windows_path(&output)?;
            None
        }
        LinuxToolBuild::Json { path, game, output } => {
            let exe = launch
                .program
                .strip_prefix(&farm)
                .map_err(|error| ToolError::Invalid(error.to_string()))?;
            let settings_path =
                RelPath::strict(path).map_err(|error| ToolError::Invalid(error.to_string()))?;
            let relative = exe
                .parent()
                .expect("the tool executable has a parent")
                .join(settings_path.as_str());
            let mut settings = read_settings(&writable, &farm, &relative)?;
            set_string(&mut settings, game, windows_path(install)?)?;
            set_string(&mut settings, output, windows_path(&staging)?)?;
            let destination = upper.join(relative);
            std::fs::create_dir_all(destination.parent().expect("the settings have a parent"))?;
            std::fs::write(destination, serde_json::to_vec_pretty(&settings)?)?;
            Some(staging.as_path())
        }
    };
    args.extend(tool_args);
    // The wrapper binds the instance copy over an existing prefix file. Use a disposable copy for
    // tool runs, so writes to plugin lists and INIs are discarded along with the game overlay.
    let mut mounts = crate::game_wrap::per_user_mounts(
        ctx,
        instance_id,
        definition,
        &StoreId::steam(),
        Some(&prefix),
    )
    .map_err(|error| ToolError::Other(error.to_string()))?;
    for (index, mount) in mounts.iter_mut().enumerate() {
        let copy = temporary.path().join(format!("user-{index}"));
        std::fs::copy(&mount.instance_copy, &copy)?;
        mount.instance_copy = copy;
    }
    let environment = tool_environment(std::env::vars_os(), &runner, Some(&staging));
    let request = ViewRequest {
        redirects: crate::game_deploy::RedirectedFolders::Refuse,
        instance_id: instance_id.into(),
        target: install.clone(),
        command: CommandSpec {
            program: PathBuf::from(&runner.command_prefix[0]),
            args,
            environment: Some(environment),
            working_directory: Some(cwd),
        },
        per_user_files: mounts,
    };
    let (result, dpi_warning) = dpi::with_scale(
        &dpi::journal_path(ctx, instance_id).map_err(ToolError::Other)?,
        &prefix,
        percent,
        dpi::runner(&runner, install, &prefix_lock, Some(cancel)),
        || {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            // Check again just before launch. Steam can start a game without Agora's lock.
            #[cfg(target_os = "linux")]
            prefix::check(&prefix, definition, false)?;
            match linux_view::run_tool_view(
                ctx,
                &request,
                &[&writable, &farm],
                &upper,
                &work,
                cancel,
                &prefix_lock,
            ) {
                Ok(ViewOutcome::Ran(ran)) => Ok(ran.status.code()),
                Ok(ViewOutcome::SteppedDown(step)) => Err(ToolError::Other(step.reason)),
                Err(linux_view::ViewError::Cancelled) => Ok(None),
                Err(error) => Err(ToolError::Other(error.to_string())),
            }
        },
        |message| dpi::log(ctx, message),
    )?;
    let cancelled = cancel.is_cancelled();
    let dpi_warning = dpi_warning
        .filter(|warning| !cancelled || warning.contains("Could not restore Windows tool DPI"))
        .or(recovery_note)
        .or_else(|| {
            (!cancelled && normal_size).then(|| {
                format!(
                    "{} runs at normal size: it does not draw correctly when scaled under Proton.",
                    tool.name
                )
            })
        });
    let report_error = |error: ToolError| match &dpi_warning {
        Some(warning) => ToolError::Other(format!("{error}\n{warning}")),
        None => error,
    };
    let exit = TreeExit {
        code: result,
        cancelled: cancel.is_cancelled(),
        output: game_launch::CapturedOutput::default(),
    };
    // The output directory itself can be replaced by the process. Only admit regular files in
    // the original location, even on a failed build kept for diagnostics.
    let empty_staging;
    let staging = match check_output_tree(&staging) {
        Ok(()) => staging.as_path(),
        Err(_) if exit.cancelled => {
            // The cancelled run can leave arbitrary entries. Discard the original with the
            // temporary view and settle against an empty directory we created.
            empty_staging = tempfile::tempdir_in(temporary.path())
                .map_err(|error| report_error(error.into()))?;
            empty_staging.path()
        }
        Err(error) => return Err(report_error(error)),
    };
    // A tool that does not use the output folder it was given writes into the game folder it was
    // started in, which here is the view's upper layer. Pandora does: its `--output` is parsed but
    // never reaches the path it exports to (2026-12-08). What it wrote there under its declared
    // output patterns is its output, as the Windows capture would take it; the output folder wins
    // where both have the file.
    if mod_output.is_none() && !exit.cancelled {
        collect_declared_writes(&upper, staging, &tool.output_patterns)
            .map_err(|error| report_error(error.into()))?;
    }
    let run = new_run_id();
    let dir = tool_dir(&instance_dir, tool.id.as_str());
    std::fs::create_dir_all(&dir).map_err(|error| report_error(error.into()))?;
    let settled = settle_run(
        ctx,
        instance_id,
        definition,
        tool,
        &dir,
        staging,
        &run,
        &fingerprint,
        &exit,
        mod_output,
    )
    .map_err(report_error)?;
    let mut outcome = outcome(
        &tool.id,
        tool,
        run,
        &exit,
        settled,
        CaptureMethod::LinuxView,
        None,
    );
    outcome.dpi_warning = dpi_warning;
    // A discarded run keeps the rest of what it wrote into the game view (its log, a settings
    // file) beside the output it kept, so the player can see why it failed. Best effort: the
    // run's result does not depend on it.
    if let Some(folder) = &outcome.failed_folder {
        let _ = keep_view_writes(&upper, &folder.join("view-writes"));
    }
    Ok(outcome)
}

/// The regular files under `root`, as `/`-separated paths relative to it. Links, overlay
/// whiteouts and other special files are skipped, and a link to a folder is never followed.
fn regular_files(root: &Path) -> std::io::Result<Vec<String>> {
    let mut files = Vec::new();
    let mut folders = vec![String::new()];
    while let Some(relative) = folders.pop() {
        for entry in std::fs::read_dir(root.join(&relative))? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let path = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Move what the tool wrote into the game view under its declared output patterns into the
/// output folder. Both trees are inside the run's temporary folder, so each move is a rename.
fn collect_declared_writes(
    upper: &Path,
    staging: &Path,
    patterns: &[String],
) -> std::io::Result<usize> {
    if patterns.is_empty() {
        return Ok(0);
    }
    let patterns: Vec<String> = patterns.iter().map(|p| fold_path_case(p)).collect();
    let mut existing: std::collections::HashSet<String> = regular_files(staging)?
        .into_iter()
        .map(|relative| fold_path_case(&relative))
        .collect();
    let mut moved = 0;
    for relative in regular_files(upper)? {
        let folded = fold_path_case(&relative);
        if !patterns.iter().any(|pattern| glob_match(pattern, &folded)) {
            continue;
        }
        let destination = staging.join(&relative);
        if existing.contains(&folded) || destination.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(upper.join(&relative), destination)?;
        existing.insert(folded);
        moved += 1;
    }
    Ok(moved)
}

/// Move the regular files left in the view's upper layer into `kept`.
fn keep_view_writes(upper: &Path, kept: &Path) -> std::io::Result<()> {
    for relative in regular_files(upper)? {
        let destination = kept.join(&relative);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(upper.join(&relative), destination)?;
    }
    Ok(())
}

/// The PATH a Linux tool build runs with: the standard system directories only.
const TOOL_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub(super) fn tool_environment(
    session: impl IntoIterator<Item = (OsString, OsString)>,
    runner: &wrap_log::ToolRunnerTemplate,
    staging: Option<&Path>,
) -> Vec<(OsString, OsString)> {
    const SESSION_VARIABLES: &[&str] = &[
        "HOME",
        "USER",
        "LOGNAME",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_CONFIG_DIRS",
        "XDG_DATA_HOME",
        "XDG_DATA_DIRS",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "DBUS_SESSION_BUS_ADDRESS",
        "PULSE_SERVER",
        "LANG",
        "TZ",
        "TERM",
    ];
    let mut environment: BTreeMap<OsString, OsString> = session
        .into_iter()
        .filter(|(key, _)| {
            key.to_str()
                .is_some_and(|key| SESSION_VARIABLES.contains(&key) || key.starts_with("LC_"))
        })
        .collect();
    // Proton starts through `/usr/bin/env python3`, so PATH must reach the system's python3 wherever
    // the distribution puts it. The standard system directories, never the user's own PATH entries;
    // Steam Runtime sets up its own libraries and helpers inside its container.
    environment.insert("PATH".into(), TOOL_PATH.into());
    environment.extend(
        runner
            .launch_environment()
            .map(|(key, value)| (key.into(), value.into())),
    );
    // Pressure-vessel needs to see the dedicated output even when Agora's data folder is outside
    // the normal home-directory mounts.
    if let Some(staging) = staging {
        environment.insert(
            "PRESSURE_VESSEL_FILESYSTEMS_RW".into(),
            staging.as_os_str().into(),
        );
    }
    environment.into_iter().collect()
}

fn mounted_path(path: &Path, farm: &Path, install: &Path) -> Result<PathBuf, ToolError> {
    path.strip_prefix(farm)
        .map(|relative| install.join(relative))
        .map_err(|_| {
            ToolError::Invalid(format!(
                "'{}' is outside the instance's game view.",
                path.display()
            ))
        })
}

fn path_text(path: &Path) -> Result<&str, ToolError> {
    path.to_str().ok_or_else(|| {
        ToolError::Invalid(format!(
            "The tool needs a UTF-8 path for '{}'.",
            path.display()
        ))
    })
}

fn windows_path(path: &Path) -> Result<String, ToolError> {
    let text = path_text(path)?;
    if !path.is_absolute() || forbidden_windows_path_chars(text) {
        return Err(ToolError::Invalid(format!(
            "The tool cannot use '{}' as a Windows path.",
            path.display()
        )));
    }
    Ok(format!("Z:{}", text.replace('/', "\\")))
}

fn forbidden_windows_path_chars(text: &str) -> bool {
    text.contains(['\\', ':', '<', '>', '"', '|', '?', '*']) || text.chars().any(char::is_control)
}

fn translated_args(
    recipe: &LaunchRecipe,
    resolved: &[OsString],
    farm: &Path,
    install: &Path,
) -> Result<Vec<String>, ToolError> {
    if recipe.arguments.len() != resolved.len() {
        return Err(ToolError::Invalid(
            "This Linux tool needs a fixed argument list.".into(),
        ));
    }
    recipe
        .arguments
        .iter()
        .zip(resolved)
        .map(|(argument, arg)| match argument {
            LaunchValue::Literal { .. } => Ok(path_text(Path::new(arg))?.into()),
            LaunchValue::Path {
                path,
                prefix,
                suffix,
            } => {
                let GamePath::Runtime { path } = path else {
                    return Err(ToolError::Invalid(
                        "A Linux tool path must be in the instance view.".into(),
                    ));
                };
                let mounted = mounted_path(&farm.join(path.as_str()), farm, install)?;
                Ok(format!("{prefix}{}{suffix}", windows_path(&mounted)?))
            }
            _ => Err(ToolError::Invalid(
                "This Linux tool needs literal or game-relative path arguments.".into(),
            )),
        })
        .collect()
}

fn read_settings(
    writable: &Path,
    farm: &Path,
    relative: &Path,
) -> Result<serde_json::Value, ToolError> {
    for root in [writable, farm] {
        let path = root.join(relative);
        match std::fs::read(&path) {
            Ok(bytes) => {
                return serde_json::from_slice(&bytes).map_err(|error| {
                    ToolError::Invalid(format!(
                        "Cannot read tool settings '{}': {error}",
                        path.display()
                    ))
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(serde_json::json!({}))
}

fn set_string(
    settings: &mut serde_json::Value,
    keys: &[String],
    value: String,
) -> Result<(), ToolError> {
    let (last, parents) = keys
        .split_last()
        .ok_or_else(|| ToolError::Invalid("A tool settings field is missing.".into()))?;
    let mut current = settings;
    for key in parents {
        let map = current.as_object_mut().ok_or_else(|| {
            ToolError::Invalid(format!(
                "Tool settings '{}' need to contain a JSON object.",
                keys.join(".")
            ))
        })?;
        current = map.entry(key).or_insert_with(|| serde_json::json!({}));
    }
    let map = current.as_object_mut().ok_or_else(|| {
        ToolError::Invalid(format!(
            "Tool settings '{}' need to contain a JSON object.",
            keys.join(".")
        ))
    })?;
    map.insert(last.clone(), serde_json::Value::String(value));
    Ok(())
}

fn check_output_tree(path: &Path) -> Result<(), ToolError> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(ToolError::Invalid(format!(
            "The tool output '{}' must be a directory.",
            path.display()
        )));
    }
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            check_output_tree(&entry.path())?;
        } else if !kind.is_file() {
            return Err(ToolError::Invalid(format!(
                "The tool output '{}' is not a regular file.",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_tool_hardening_uses_only_gui_session_and_recorded_steam_environment() {
        let runner = wrap_log::ToolRunnerTemplate {
            command_prefix: Vec::new(),
            environment: BTreeMap::from([
                ("SteamAppId".into(), "42".into()),
                ("LD_AUDIT".into(), "recorded-audit".into()),
            ]),
            ..Default::default()
        };
        let environment: BTreeMap<_, _> = tool_environment(
            [
                ("DISPLAY", ":0"),
                ("LC_ALL", "C"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("PATH", "/tmp/evil:/usr/bin"),
                ("LD_PRELOAD", "preload"),
                ("LD_LIBRARY_PATH", "library"),
                ("LD_AUDIT", "audit"),
                ("SECRET_TOKEN", "secret"),
                ("STEAM_COMPAT_DATA_PATH", "/tmp/unrecorded"),
            ]
            .map(|(key, value)| (key.into(), value.into())),
            &runner,
            Some(Path::new("/output")),
        )
        .into_iter()
        .collect();
        for key in [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "LD_AUDIT",
            "SECRET_TOKEN",
            "STEAM_COMPAT_DATA_PATH",
        ] {
            assert!(
                !environment.contains_key(std::ffi::OsStr::new(key)),
                "{key} leaked"
            );
        }
        assert_eq!(environment[std::ffi::OsStr::new("PATH")], TOOL_PATH);
        assert_eq!(environment[std::ffi::OsStr::new("DISPLAY")], ":0");
        assert_eq!(environment[std::ffi::OsStr::new("LC_ALL")], "C");
        assert_eq!(
            environment[std::ffi::OsStr::new("XDG_RUNTIME_DIR")],
            "/run/user/1000"
        );
        assert_eq!(environment[std::ffi::OsStr::new("SteamAppId")], "42");
        assert_eq!(
            environment[std::ffi::OsStr::new("PRESSURE_VESSEL_FILESYSTEMS_RW")],
            "/output"
        );
    }

    #[test]
    fn linux_tool_hardening_rejects_windows_invalid_path_characters() {
        for character in [
            '<', '>', '"', '|', '?', '*', '\\', ':', '\n', '\0', '\u{7f}',
        ] {
            assert!(
                forbidden_windows_path_chars(&format!("/tmp/a{character}b")),
                "{character:?}"
            );
        }
        assert!(!forbidden_windows_path_chars("/tmp/Skyrim Special Edition"));
    }

    #[test]
    fn collect_declared_writes_keeps_staging_copy_across_case_differences() {
        let root = tempfile::tempdir().unwrap();
        let upper = root.path().join("upper");
        let staging = root.path().join("staging");
        std::fs::create_dir_all(upper.join("data/meshes")).unwrap();
        std::fs::create_dir_all(staging.join("Data/Meshes")).unwrap();
        std::fs::write(staging.join("Data/Meshes/0_master.hkx"), b"from-staging").unwrap();
        std::fs::write(upper.join("data/meshes/0_master.hkx"), b"from-upper").unwrap();
        std::fs::write(upper.join("data/meshes/extra.hkx"), b"extra").unwrap();

        let moved =
            collect_declared_writes(&upper, &staging, &["data/meshes/**".to_string()]).unwrap();
        assert_eq!(moved, 1);
        assert_eq!(
            std::fs::read(staging.join("Data/Meshes/0_master.hkx")).unwrap(),
            b"from-staging"
        );
        assert_eq!(regular_files(&staging).unwrap().len(), 2);
        assert!(upper.join("data/meshes/0_master.hkx").exists());
        assert_eq!(
            std::fs::read(staging.join("data/meshes/extra.hkx")).unwrap(),
            b"extra"
        );
    }
}
