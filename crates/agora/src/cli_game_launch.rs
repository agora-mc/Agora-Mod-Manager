use std::io::IsTerminal;
use std::time::Duration;

use crate::cli_crash;
use crate::cli_game_catalog::{print_base_problems, print_runtime_findings};
use crate::cli_game_instances::{diagnostic_lines, parse_deployment_arg};
use crate::cli_game_plugins::{
    finding_hints, launch_refusal_hint, print_load_order_findings, print_plugin_sync_changes,
    sort_hint,
};
use crate::cli_game_tools::ask_yes_no;
use crate::cli_game_user_files::report_user_files_restore;
use crate::cli_way_out;

pub(crate) fn run_wrap_command(
    ctx: &agora_core::ctx::Ctx,
    command: Vec<String>,
    json: bool,
) -> anyhow::Result<()> {
    let packs = cli_crash::load_live_packs(ctx)?;
    let live = agora_core::crash_live::LivePacks {
        packs: &packs.packs,
        built_in: &packs.built_in,
        host: packs.host.as_ref(),
        instances: None,
    };
    let outcome = agora_core::game_wrap::wrap(ctx, &live, &command)?;
    match &outcome {
        agora_core::game_wrap::WrapOutcome::Ran {
            instance_id,
            mechanism,
            ..
        } => {
            if !json {
                eprintln!("agora games wrap: ran instance '{instance_id}' through {mechanism}.");
            }
        }
        agora_core::game_wrap::WrapOutcome::PassedThrough { reason, .. } => {
            if json {
                let out = serde_json::json!({
                    "status": "passed_through",
                    "reason": reason,
                    "exitCode": outcome.exit_code(),
                });
                eprintln!("{}", serde_json::to_string_pretty(&out)?);
            }
        }
    }
    std::process::exit(outcome.exit_code());
}

/// Show what `agora games wrap` did on its last runs, and where the log is.
///
/// The wrapper's own account of a launch is the only place a Linux player can find out why a game
/// started without mods: Steam throws the game's standard error away.
pub(crate) fn run_wrap_log_command(
    ctx: &agora_core::ctx::Ctx,
    lines: usize,
    json: bool,
) -> anyhow::Result<()> {
    let path = ctx.paths.wrap_log_path();
    // At least one: `--lines 0` is not a request for nothing, and an empty selection would read as
    // "Agora has not wrapped a game yet" over a log that has entries.
    let entries = agora_core::wrap_log::entries(&path, lines.max(1));
    if json {
        let out = serde_json::json!({
            "path": path.display().to_string(),
            "entries": entries
                .iter()
                .map(|entry| serde_json::json!({ "at": entry.at, "text": entry.text }))
                .collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    println!("The wrap log is {}.", path.display());
    if entries.is_empty() {
        println!("Agora has not wrapped a game yet.");
        return Ok(());
    }
    for entry in entries {
        println!();
        print!("{}", entry.text);
    }
    Ok(())
}

pub(crate) struct InstanceLaunchArgs {
    pub(crate) instance_id: String,
    pub(crate) wait: bool,
    pub(crate) launch_anyway: bool,
    pub(crate) alongside: bool,
    pub(crate) deployment: Option<String>,
    pub(crate) plain: bool,
    pub(crate) fall_back: bool,
    pub(crate) skip_before_launch: bool,
    pub(crate) skip_redirected: bool,
    pub(crate) via_launcher: bool,
    pub(crate) without_mods: bool,
}

pub(crate) fn run_instance_launch_command(
    ctx: &agora_core::ctx::Ctx,
    args: InstanceLaunchArgs,
    json: bool,
) -> anyhow::Result<()> {
    let InstanceLaunchArgs {
        instance_id,
        wait,
        launch_anyway,
        alongside,
        deployment,
        plain,
        fall_back,
        skip_before_launch,
        skip_redirected,
        via_launcher,
        without_mods,
    } = args;
    // One live copy of a game at a time: instances of one game share its saves and its per-user
    // files. `--alongside` is the user's answer; part 3 records it in the pending launch so the
    // wrapper honours the same answer for the hand-off routes below.
    refuse_another_instance_running(ctx, &instance_id, alongside, json)?;
    if via_launcher {
        use agora_core::game_wrap::{self, LaunchPlatform};
        let warning = match game_wrap::launch_plugin_warning(ctx, &instance_id) {
            Ok(warning) => warning,
            Err(error) => std::process::exit(report_handoff_error(&error, &instance_id, json)?),
        };
        match game_wrap::arm_launcher_launch(
            ctx,
            &instance_id,
            LaunchPlatform::Native,
            plain,
            alongside,
            skip_redirected,
        ) {
            Ok(expires_unix_ms) => {
                if let Some(warning) = &warning {
                    eprintln!("Warning: {warning}");
                }
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "status": "armed",
                            "instance_id": instance_id,
                            "expires_unix_ms": expires_unix_ms,
                            "message": game_wrap::LAUNCHER_NEXT_STEP,
                            "note": game_wrap::LAUNCHER_UNTESTED,
                            "exitCode": 0,
                        }))?
                    );
                } else {
                    println!("{}", game_wrap::LAUNCHER_NEXT_STEP);
                    println!("{}", game_wrap::LAUNCHER_UNTESTED);
                }
                return Ok(());
            }
            Err(error) => std::process::exit(report_handoff_error(&error, &instance_id, json)?),
        }
    }
    if let Some(code) = cli_platform_launch(
        ctx,
        &instance_id,
        json,
        plain,
        without_mods,
        alongside,
        skip_redirected,
    )? {
        std::process::exit(code);
    }
    let on_vfs_failure = if fall_back {
        agora_core::game_instance::VfsFailure::FallBack
    } else {
        agora_core::game_instance::VfsFailure::Ask
    };
    let mut launch_options = match deployment.as_deref().map(parse_deployment_arg) {
        None => agora_core::game_instance::LaunchOptions {
            launch_anyway,
            plain,
            deployment: None,
            on_vfs_failure,
            redirects: crate::cli_game_instances::redirected_folders(skip_redirected),
            before_launch: if skip_before_launch {
                agora_core::game_instance::BeforeLaunchChoice::Skip
            } else {
                agora_core::game_instance::BeforeLaunchChoice::Run
            },
        },
        Some(Ok(deployment)) => agora_core::game_instance::LaunchOptions {
            launch_anyway,
            plain,
            deployment,
            on_vfs_failure,
            redirects: crate::cli_game_instances::redirected_folders(skip_redirected),
            before_launch: if skip_before_launch {
                agora_core::game_instance::BeforeLaunchChoice::Skip
            } else {
                agora_core::game_instance::BeforeLaunchChoice::Run
            },
        },
        Some(Err(e)) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };
    let in_mc = agora_core::game_instance::is_minecraft_instance(ctx, &instance_id);
    if in_mc {
        if json {
            let out = serde_json::json!({
                "error": format!("Instance '{instance_id}' is a Minecraft instance; use 'agora launch {instance_id}' instead."),
                "exitCode": 1,
            });
            eprintln!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            eprintln!("Error: Instance '{instance_id}' is a Minecraft instance; use 'agora launch {instance_id}' instead.");
        }
        std::process::exit(1);
    }

    let record = match agora_core::game_instance::get(ctx, &instance_id)? {
        Some(r) => r,
        None => {
            if json {
                let out = serde_json::json!({
                    "error": format!("Instance '{instance_id}' not found."),
                    "exitCode": 1,
                });
                eprintln!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                eprintln!("Error: Instance '{instance_id}' not found.");
            }
            std::process::exit(1);
        }
    };

    let game_def = ctx
        .games
        .game(&record.game)
        .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", record.game))?;

    // A session left open by a previous run is closed and checked before this
    // launch starts, while no runtime lease for the new launch exists yet.
    if let Ok(live) = cli_crash::load_live_packs(ctx) {
        let report = agora_core::crash_live::catch_up(
            ctx,
            &instance_id,
            agora_core::crash_live::LivePacks {
                packs: &live.packs,
                built_in: &live.built_in,
                host: live.host.as_ref(),
                instances: None,
            },
        );
        cli_crash::report_user_files_catch_up(report.user_files.as_ref());
    }

    // The rung a "yes" to the fallback question started this launch from, so the
    // way to keep it can be printed once the game is running.
    let mut retried_from: Option<agora_core::game_deploy::DeployMode> = None;
    'launch: loop {
        let prepared = match agora_core::game_instance::prepare_launch_with(
            ctx,
            &instance_id,
            game_def,
            launch_options.clone(),
            &|| agora_core::game_discovery::discover_with_folders(&ctx.paths),
            &agora_core::game_launch::SystemLauncher,
        ) {
            Ok(p) => p,
            Err(agora_core::game_instance::InstanceError::LaunchError(
                agora_core::game_launch::LaunchError::BaseDamaged { problems },
            )) => {
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": "base_damaged",
                        "instance_id": instance_id,
                        "problems": problems,
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!("Instance '{instance_id}' has base problem(s):");
                    print_base_problems(&problems);
                }
                std::process::exit(1);
            }
            Err(agora_core::game_instance::InstanceError::LaunchError(
                agora_core::game_launch::LaunchError::NoRecipe,
            )) => {
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": "no_recipe",
                        "message": "Game definition has no launch recipe.",
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!("Error: Game definition has no launch recipe.");
                }
                std::process::exit(1);
            }
            Err(agora_core::game_instance::InstanceError::LaunchError(
                agora_core::game_launch::LaunchError::RuntimeMismatch { findings },
            )) => {
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": "runtime_mismatch",
                        "instance_id": instance_id,
                        "findings": findings,
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!(
                        "Instance '{instance_id}' has framework(s) built for another game version:"
                    );
                    print_runtime_findings(&findings);
                    eprintln!(
                        "Run 'agora games instance check {instance_id}' to see this again, or pass --launch-anyway to start the game anyway."
                    );
                }
                std::process::exit(1);
            }
            Err(agora_core::game_instance::InstanceError::LaunchError(
                agora_core::game_launch::LaunchError::PathsTooLong { finding },
            )) => {
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": "paths_too_long",
                        "instance_id": instance_id,
                        "filesOver": finding.files_over,
                        "longest": finding.longest,
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!("{}", finding.message());
                    eprintln!("Pass --launch-anyway to start the game anyway.");
                }
                std::process::exit(1);
            }
            Err(agora_core::game_instance::InstanceError::LaunchError(
                agora_core::game_launch::LaunchError::LoadOrderProblems { findings },
            )) => {
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": "load_order_problems",
                        "instance_id": instance_id,
                        "findings": findings,
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!(
                        "Instance '{instance_id}' has plugin load order problems that would stop the game:"
                    );
                    print_load_order_findings(&findings);
                    eprintln!("{}", launch_refusal_hint(&instance_id, &findings));
                }
                std::process::exit(1);
            }
            Err(agora_core::game_instance::InstanceError::BeforeLaunchNeeded { tools, .. }) => {
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": "before_launch_needed",
                        "instance_id": instance_id,
                        "tools": tools,
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!("Instance '{instance_id}' needs these tools run before launch:");
                    for tool in &tools {
                        eprintln!(
                            "  {} ({}) - {}",
                            tool.name,
                            match tool.mode {
                                agora_game_api::BeforeLaunchMode::Run => "run",
                                agora_game_api::BeforeLaunchMode::Ask => "ask",
                            },
                            tool.reason
                        );
                    }
                    eprintln!("Pass --skip-before-launch to launch without running them.");
                }
                std::process::exit(1);
            }
            Err(agora_core::game_instance::InstanceError::BeforeLaunchFailed {
                name,
                message,
                ..
            }) => {
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": "before_launch_failed",
                        "tool": name,
                        "message": message,
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!("{name} could not run before launch: {message}");
                    eprintln!("Fix it, or pass --skip-before-launch to start the game anyway.");
                }
                std::process::exit(1);
            }
            Err(
                e @ agora_core::game_instance::InstanceError::VfsUnavailable {
                    next: Some(next),
                    ..
                },
            ) => {
                launch_options.deployment = Some(offer_vfs_fallback(&e, &instance_id, next, json)?);
                retried_from = Some(next);
                continue 'launch;
            }
            Err(e) => {
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": format!("{e}"),
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!("Error: {e}");
                }
                std::process::exit(1);
            }
        };

        // The recovery point this launch may promote if the session ends well.
        // Taken after deployment has settled the instance's state.
        let launch_point = agora_core::game_snapshot::prepare_launch(ctx, &instance_id, game_def)
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        if let Some(deploy_outcome) = &prepared.deploy_outcome {
            if !json {
                match deploy_outcome {
                    agora_core::game_deploy::DeployOutcome::UpToDate { .. } => {
                        println!("Deployment is up to date.");
                    }
                    agora_core::game_deploy::DeployOutcome::Built {
                        linked,
                        copied,
                        copied_bytes,
                        config_copied,
                        kept,
                        removed,
                        harvest,
                        ..
                    } => {
                        println!(
                            "Deployed: {linked} linked, {copied} copied ({copied_bytes} bytes){}.",
                            kept_removed_note(*kept, *removed)
                        );
                        if *config_copied > 0 {
                            println!(
                            "{config_copied} small config files copied so the game can write them."
                        );
                        }
                        if let Some(h) = harvest {
                            if !h.is_empty() {
                                println!(
                                    "Harvested: {} copied to writable, {} whiteouts added.",
                                    h.copied_to_writable.len(),
                                    h.whiteouts_added.len()
                                );
                            }
                            crate::cli_game_instances::print_skipped_redirected(h);
                        }
                    }
                }
                if let Some(report) = deploy_outcome.plugins() {
                    print_plugin_sync_changes(report);
                }
            }
        }
        if !json {
            if let Some(alt) = &prepared.alternative {
                println!("Starting through '{}': {}.", alt.id, alt.reason);
                println!("(Use --plain to start the game's own executable instead.)");
            }
        }

        let (store, running_from) = match &record.base {
            agora_game_api::BaseReference::Pinned { id: base_id, .. } => {
                let manifest_path = ctx.paths.base_manifest_path(base_id);
                let text = std::fs::read_to_string(&manifest_path)?;
                let base_manifest: agora_core::game_base::BaseManifest =
                    serde_json::from_str(&text)?;
                let store = agora_core::game_instance::effective_store(
                    ctx,
                    &record.game,
                    &base_manifest.runtime.store,
                    &base_manifest.source_location,
                )?;
                let running_from = if prepared.deploy_outcome.is_some() {
                    agora_core::game_deploy::deployment_dir(ctx, &instance_id)?
                        .unwrap_or_else(|| base_manifest.location.clone())
                } else {
                    base_manifest.location.clone()
                };
                (store, running_from)
            }
            agora_game_api::BaseReference::Unpinned { install, .. } => {
                let report = agora_core::game_discovery::discover_with_folders(&ctx.paths);
                let matching = report.install_for_id(&ctx.paths, install);
                let Some(discovered) = matching else {
                    if json {
                        let out = serde_json::json!({
                            "error": format!("Install '{install}' not found."),
                            "exitCode": 1,
                        });
                        eprintln!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!("Error: Install '{install}' not found.");
                    }
                    std::process::exit(1);
                };
                let store = agora_core::game_instance::effective_store(
                    ctx,
                    &record.game,
                    &discovered.store,
                    &discovered.location,
                )?;
                (store, discovered.location.clone())
            }
        };

        let admission =
            agora_core::instance_runtime::lock_game_activity(ctx, &game_def.id, "launch")?;
        refuse_another_instance_running(ctx, &instance_id, alongside, json)?;
        let (swapped, watcher_notice) = match agora_core::game_user_files::swap_in_for_launch(
            ctx,
            &instance_id,
            game_def,
            &store,
            &running_from,
        ) {
            Ok(swapped) => swapped,
            Err(e) => {
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": format!("{e}"),
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!("Error: {e}");
                }
                std::process::exit(1);
            }
        };

        let launch_start = std::time::Instant::now();
        // What the VFS's log held before this launch, to read what the session adds.
        let vfs_log_before = prepared
            .vfs
            .as_ref()
            .map(|v| (v.log.clone(), agora_core::game_launch::log_len(&v.log)));
        // With `--fall-back` the launch may step down from the virtual file system,
        // which replaces `prepared` with the one that actually ran.
        let (mut launched, mut prepared) = match agora_core::game_instance::spawn_prepared(
            ctx,
            &instance_id,
            game_def,
            prepared,
            launch_options.clone(),
            &agora_core::game_launch::SystemLauncher,
            (swapped.swapped_files > 0).then_some((&store, swapped.launch_id.as_str())),
        ) {
            Ok(l) => l,
            Err(
                e @ agora_core::game_instance::InstanceError::LaunchError(
                    agora_core::game_launch::LaunchError::ProcessCapture(_),
                ),
            ) => {
                if let Err(error) = agora_core::game_user_files::keep_unverified_launch(
                    ctx,
                    &game_def.id,
                    &store,
                    &swapped.launch_id,
                ) {
                    eprintln!("{error}");
                }
                let message = format!("{e}. Once the game has closed, run `agora instance clear-launch {instance_id}`.");
                if json {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "status": "error", "code": "ERR_INSTANCE_LAUNCH_INDETERMINATE",
                            "error": message, "exitCode": 1,
                        })
                    );
                } else {
                    eprintln!("{message}");
                }
                std::process::exit(1);
            }
            Err(e) => {
                // Nothing was spawned. This launch swapped the files in and may
                // give up its own start; another caller's restore would refuse.
                let _ = agora_core::game_user_files::finish_starting_launch(
                    ctx,
                    &game_def.id,
                    &store,
                    &swapped.launch_id,
                );
                // Nothing was spawned, so only a stale journal could be here.
                let user_files = report_user_files_restore(
                    ctx,
                    game_def,
                    &store,
                    json,
                    std::time::Duration::ZERO,
                );
                if let agora_core::game_instance::InstanceError::VfsUnavailable {
                    next: Some(next),
                    ..
                } = &e
                {
                    let next = *next;
                    drop(admission);
                    launch_options.deployment =
                        Some(offer_vfs_fallback(&e, &instance_id, next, json)?);
                    retried_from = Some(next);
                    continue 'launch;
                }
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": format!("{e}"),
                        "exitCode": 1,
                        "user_files_restored": user_files,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!("Launch failed: {e}");
                    // Core says what happened; the command that rebuilds a missing layer is here.
                    if let Some(line) = cli_way_out::instance_way_out(&instance_id, &e) {
                        eprintln!("{line}");
                    }
                }
                std::process::exit(1);
            }
        };
        prepared.add_notice(watcher_notice);
        // Only a session that really ran under the VFS has anything in its log.
        let vfs_log_before = vfs_log_before.filter(|_| prepared.vfs.is_some());
        if !json {
            if let Some(notice) = &prepared.notice {
                eprintln!("Notice: {notice}");
            }
            if let Some(mode) = retried_from {
                println!(
                "Running from {} for this launch only. To keep it: agora games instance set-deployment {instance_id} {mode}",
                mode.plain_name()
            );
            }
        }

        let _ = agora_core::game_instance::record_launch(ctx, &instance_id);
        // What this launch ran with. The detached watcher only puts back the
        // user files. Without `--wait` the ledger closes the session as unknown later.
        let session_id = agora_core::session_ledger::record_launch(
            ctx,
            &instance_id,
            game_def,
            &store,
            Some(&launched.identity),
        );
        drop(admission);
        if let Err(error) = agora_core::game_snapshot::record_launch_point(
            ctx,
            &instance_id,
            session_id.as_deref(),
            &launch_point,
        ) {
            eprintln!(
                "[lkg] could not record the launch recovery point for '{instance_id}': {error}"
            );
        }

        if !json && !prepared.generated_findings.is_empty() {
            for finding in &prepared.generated_findings {
                eprintln!("Warning: {}", finding.message);
            }
        }
        if !json && !prepared.runtime_findings.is_empty() {
            eprintln!(
                "Warning: Launching past {} framework check finding(s):",
                prepared.runtime_findings.len()
            );
            print_runtime_findings(&prepared.runtime_findings);
        }
        if !json && !prepared.load_order_findings.is_empty() {
            eprintln!(
                "Warning: {} plugin load order finding(s):",
                prepared.load_order_findings.len()
            );
            print_load_order_findings(&prepared.load_order_findings);
            if let Some(hint) = sort_hint(&instance_id, &prepared.load_order_findings) {
                eprintln!("{hint}");
            }
            for hint in finding_hints(&instance_id, &prepared.load_order_findings) {
                eprintln!("{hint}");
            }
        }
        if !json {
            for line in diagnostic_lines(&prepared.diagnostics) {
                eprintln!("{line}");
            }
            for finding in &prepared.requirements {
                eprintln!("  - {}", finding.summary());
            }
        } else {
            for finding in &prepared.diagnostics {
                if finding.code == agora_core::error_code::ErrorCode::GamePluginSync.as_str() {
                    eprintln!("Warning: {}", finding.message);
                }
            }
        }

        let env_map: std::collections::BTreeMap<String, String> = prepared
            .resolved
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.to_string_lossy().to_string()))
            .collect();

        let base_id = match &record.base {
            agora_game_api::BaseReference::Pinned { id, .. } => Some(id.clone()),
            agora_game_api::BaseReference::Unpinned { .. } => None,
        };

        if !wait {
            if json {
                let out = serde_json::json!({
                    "status": "launched",
                    "instance_id": instance_id,
                    "base_id": base_id,
                    "pid": launched.pid(),
                    "program": prepared.resolved.program,
                    "cwd": prepared.resolved.cwd,
                    "env": env_map,
                    "warnings": prepared.warnings,
                    "runtime_findings": prepared.runtime_findings,
                    "load_order_findings": prepared.load_order_findings,
                    "generated_findings": prepared.generated_findings,
                    "diagnostics": prepared.diagnostics,
                    "requirement_findings": prepared.requirements,
                    "deployment": prepared.deployment.map(|m| m.as_str()),
                    "notice": prepared.notice,
                    "alternative": prepared.alternative,
                    "plugins": prepared.deploy_outcome.as_ref().and_then(|o| o.plugins()),
                    "deploy_summary": deploy_summary_json(prepared.deploy_outcome.as_ref()),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                if !prepared.warnings.is_empty() {
                    eprintln!(
                        "Warning: Launching damaged base ({} problem(s)):",
                        prepared.warnings.len()
                    );
                    print_base_problems(&prepared.warnings);
                }
                println!("Program:           {}", prepared.resolved.program.display());
                println!("Working Directory: {}", prepared.resolved.cwd.display());
                if let Some(mode) = prepared.deployment {
                    println!("Deployment:        {mode}");
                }
                println!("PID:               {}", launched.pid());
                if !prepared.resolved.env.is_empty() {
                    println!("Environment:");
                    for (k, v) in &prepared.resolved.env {
                        println!("  {k}={}", v.to_string_lossy());
                    }
                }
            }
        } else {
            // A pinned instance is watched and re-verified through its
            // base; prepare_launch already loaded that manifest, so a
            // failure to read it now is an error, not a fallback.
            let base_manifest = match &record.base {
                agora_game_api::BaseReference::Pinned { id, .. } => {
                    let text = std::fs::read_to_string(ctx.paths.base_manifest_path(id))?;
                    Some(serde_json::from_str::<agora_core::game_base::BaseManifest>(
                        &text,
                    )?)
                }
                agora_game_api::BaseReference::Unpinned { .. } => None,
            };
            // The game that matters is whatever runs from the runtime folder: a
            // framework loader starts the game and exits, so the loader's own
            // process is not what to wait for.
            let watch_dir = running_from.clone();

            let exit_report = agora_core::game_instance::watch_session(
                ctx,
                &instance_id,
                game_def,
                session_id.as_deref(),
                &watch_dir,
                &mut launched,
                std::time::Duration::from_millis(250),
                std::time::Duration::from_secs(5),
            );
            let session_duration = launch_start.elapsed();
            // The session is recorded. Diagnose it now, after the game is gone
            // and before anything can rotate its log away. This never fails the
            // launch: the core path catches its own errors and stores the reason.
            if let Some(session) = session_id.as_deref() {
                match cli_crash::load_live_packs(ctx) {
                    Ok(live) => {
                        let _ = agora_core::crash_live::diagnose_session(
                            ctx,
                            session,
                            agora_core::crash_live::LivePacks {
                                packs: &live.packs,
                                built_in: &live.built_in,
                                host: live.host.as_ref(),
                                instances: None,
                            },
                        );
                    }
                    Err(error) => {
                        let _ = agora_core::crash_live::record_could_not_analyze(
                            ctx,
                            session,
                            format!("the crash rules could not be loaded: {error}"),
                        );
                    }
                }
            }
            // The game can still be leaving the process table while its crash
            // handler finishes; wait for it to be gone, then restore.
            let user_files = report_user_files_restore(
                ctx,
                game_def,
                &store,
                json,
                std::time::Duration::from_secs(10),
            );
            let after = base_manifest.as_ref().map(|m| {
                agora_core::game_base::verify_base(
                    m,
                    agora_core::game_base::VerifyDepth::Quick,
                    &|p| game_def.is_declared_write(p),
                    &|p| game_def.is_excluded(p),
                )
            });
            // Programs the game started that the VFS ended because it could not
            // protect them: silent to the game, so say so here.
            let ended_by_vfs = vfs_log_before
                .as_ref()
                .map(|(log, from)| agora_core::game_launch::processes_ended_since(log, *from))
                .unwrap_or_default();
            let ended_next = if ended_by_vfs.is_empty() {
                None
            } else {
                prepared.deployment.and_then(|mode| mode.next_fallback())
            };

            // Linked files that end this quickly usually mean a mod refused to run
            // from them; the human output hints at the remedies.
            let ended_quickly = prepared.deployment
                == Some(agora_core::game_deploy::DeployMode::Links)
                && session_duration < std::time::Duration::from_secs(30);

            if json {
                let out = serde_json::json!({
                    "status": "exited",
                    "vfs_ended_processes": ended_by_vfs,
                    "nextDeployment": ended_next.map(|m| m.as_str()),
                    "retry": ended_next.map(|m| vfs_retry_commands(&instance_id, m)),
                    "deployment": prepared.deployment.map(|m| m.as_str()),
                    "notice": prepared.notice,
                    "alternative": prepared.alternative,
                    "plugins": prepared.deploy_outcome.as_ref().and_then(|o| o.plugins()),
                    "deploy_summary": deploy_summary_json(prepared.deploy_outcome.as_ref()),
                    "user_files_restored": user_files,
                    "session_ended_quickly": ended_quickly,
                    "instance_id": instance_id,
                    "base_id": base_id,
                    "pid": launched.pid(),
                    "program": prepared.resolved.program,
                    "cwd": prepared.resolved.cwd,
                    "env": env_map,
                    "warnings": prepared.warnings,
                    "runtime_findings": prepared.runtime_findings,
                    "load_order_findings": prepared.load_order_findings,
                    "generated_findings": prepared.generated_findings,
                    "diagnostics": prepared.diagnostics,
                    "requirement_findings": prepared.requirements,
                    "deployment": prepared.deployment.map(|m| m.as_str()),
                    "notice": prepared.notice,
                    "processes": exit_report.processes,
                    "relaunched_outside": exit_report.relaunched_outside,
                    "game_writes": after.as_ref().map(|v| &v.game_writes),
                    "problems": after.as_ref().map(|v| &v.problems),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("Program:           {}", prepared.resolved.program.display());
                println!("PID:               {}", launched.pid());
                println!("Processes running from game directory:");
                if exit_report.processes.is_empty() {
                    println!("  (none)");
                } else {
                    for p in &exit_report.processes {
                        println!("  - PID {}: {}", p.pid, p.exe.display());
                    }
                }
                if exit_report.relaunched_outside {
                    eprintln!("Warning: A process with the game's executable name ran outside the game directory (possible relaunch from store).");
                }
                if let Some(ver) = &after {
                    if !ver.game_writes.is_empty() {
                        println!("Game writes ({}):", ver.game_writes.len());
                        for w in &ver.game_writes {
                            println!("  - {w}");
                        }
                    }
                    if ver.problems.is_empty() {
                        println!("Base verified clean after launch.");
                    } else {
                        eprintln!("Base has {} problem(s) after launch:", ver.problems.len());
                        print_base_problems(&ver.problems);
                    }
                }
                if ended_quickly {
                    println!();
                    println!("The session ended quickly. Under linked files a mod that edits its own files is refused.");
                    println!("Remedies:");
                    println!("  agora games instance launch {instance_id} --deployment virtual");
                    println!("  agora games instance content own-copy {instance_id} <item> on");
                }
            }
            if !json && !ended_by_vfs.is_empty() {
                if let Some(next) = ended_next {
                    if offer_restart_after_vfs_ended(&ended_by_vfs, &instance_id, next)? {
                        launch_options.deployment = Some(next);
                        retried_from = Some(next);
                        continue 'launch;
                    }
                }
            }
            if after.as_ref().is_some_and(|v| !v.problems.is_empty()) {
                std::process::exit(1);
            }
        }
        break 'launch;
    }
    Ok(())
}

pub(crate) fn run_pinned_base_launch_command(
    ctx: &agora_core::ctx::Ctx,
    base_id: String,
    wait: bool,
    launch_anyway: bool,
    plain: bool,
    json: bool,
) -> anyhow::Result<()> {
    let manifest_path = ctx.paths.base_manifest_path(&base_id);
    if !manifest_path.exists() {
        if json {
            let out = serde_json::json!({
                "error": format!("Base '{base_id}' not found."),
                "exitCode": 1,
            });
            eprintln!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            eprintln!("Error: Base '{base_id}' not found.");
        }
        std::process::exit(1);
    }
    let content = std::fs::read_to_string(&manifest_path)?;
    let manifest: agora_core::game_base::BaseManifest = serde_json::from_str(&content)?;
    let game_def = ctx.games.game(&manifest.runtime.game).ok_or_else(|| {
        anyhow::anyhow!("Game definition not found for {}", manifest.runtime.game)
    })?;

    let prepared = match agora_core::game_launch::prepare_base_launch_with(
        &manifest,
        game_def,
        launch_anyway,
        plain,
    ) {
        Ok(p) => p,
        Err(agora_core::game_launch::LaunchError::BaseDamaged { problems }) => {
            if json {
                let out = serde_json::json!({
                    "status": "error",
                    "error": "base_damaged",
                    "base_id": base_id,
                    "problems": problems,
                    "exitCode": 1,
                });
                eprintln!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                eprintln!("Base '{base_id}' has {} problem(s):", problems.len());
                print_base_problems(&problems);
            }
            std::process::exit(1);
        }
        Err(agora_core::game_launch::LaunchError::RuntimeMismatch { findings }) => {
            if json {
                let out = serde_json::json!({
                    "status": "error",
                    "error": "runtime_mismatch",
                    "base_id": base_id,
                    "findings": findings,
                    "exitCode": 1,
                });
                eprintln!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                eprintln!("Base '{base_id}' has framework(s) built for another game version:");
                print_runtime_findings(&findings);
                eprintln!("Pass --launch-anyway to start the game anyway.");
            }
            std::process::exit(1);
        }
        Err(agora_core::game_launch::LaunchError::PathsTooLong { finding }) => {
            if json {
                let out = serde_json::json!({
                    "status": "error",
                    "error": "paths_too_long",
                    "base_id": base_id,
                    "filesOver": finding.files_over,
                    "longest": finding.longest,
                    "exitCode": 1,
                });
                eprintln!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                eprintln!("{}", finding.message());
                eprintln!("Pass --launch-anyway to start the game anyway.");
            }
            std::process::exit(1);
        }
        Err(agora_core::game_launch::LaunchError::NoRecipe) => {
            if json {
                let out = serde_json::json!({
                    "status": "error",
                    "error": "no_recipe",
                    "message": "Game definition has no launch recipe.",
                    "exitCode": 1,
                });
                eprintln!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                eprintln!("Error: Game definition has no launch recipe.");
            }
            std::process::exit(1);
        }
        Err(e) => {
            if json {
                let out = serde_json::json!({
                    "status": "error",
                    "error": format!("{e}"),
                    "exitCode": 1,
                });
                eprintln!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                eprintln!("Error: {e}");
            }
            std::process::exit(1);
        }
    };

    if !json && !prepared.generated_findings.is_empty() {
        for finding in &prepared.generated_findings {
            eprintln!("Warning: {}", finding.message);
        }
    }
    if !json && !prepared.runtime_findings.is_empty() {
        eprintln!(
            "Warning: Launching past {} framework check finding(s):",
            prepared.runtime_findings.len()
        );
        print_runtime_findings(&prepared.runtime_findings);
    }
    if !json {
        for line in diagnostic_lines(&prepared.diagnostics) {
            eprintln!("{line}");
        }
        for finding in &prepared.requirements {
            eprintln!("  - {}", finding.summary());
        }
    }

    let mut launched = match agora_core::game_launch::launch(&prepared) {
        Ok(l) => l,
        Err(e) => {
            if json {
                let out = serde_json::json!({
                    "status": "error",
                    "error": format!("{e}"),
                    "exitCode": 1,
                });
                eprintln!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                eprintln!("Launch failed: {e}");
            }
            std::process::exit(1);
        }
    };

    let env_map: std::collections::BTreeMap<String, String> = prepared
        .resolved
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.to_string_lossy().to_string()))
        .collect();

    if !json {
        if let Some(alt) = &prepared.alternative {
            println!("Starting through '{}': {}.", alt.id, alt.reason);
            println!("(Use --plain to start the game's own executable instead.)");
        }
    }

    if !wait {
        if json {
            let out = serde_json::json!({
                "status": "launched",
                "alternative": prepared.alternative,
                "base_id": base_id,
                "pid": launched.pid(),
                "program": prepared.resolved.program,
                "cwd": prepared.resolved.cwd,
                "env": env_map,
                "warnings": prepared.warnings,
                "runtime_findings": prepared.runtime_findings,
                "load_order_findings": prepared.load_order_findings,
                "generated_findings": prepared.generated_findings,
                "diagnostics": prepared.diagnostics,
                "requirement_findings": prepared.requirements,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            if !prepared.warnings.is_empty() {
                eprintln!(
                    "Warning: Launching damaged base ({} problem(s)):",
                    prepared.warnings.len()
                );
                print_base_problems(&prepared.warnings);
            }
            println!("Program:           {}", prepared.resolved.program.display());
            println!("Working Directory: {}", prepared.resolved.cwd.display());
            println!("PID:               {}", launched.pid());
            if !prepared.resolved.env.is_empty() {
                println!("Environment:");
                for (k, v) in &prepared.resolved.env {
                    println!("  {k}={}", v.to_string_lossy());
                }
            }
        }
    } else {
        if !json {
            if !prepared.warnings.is_empty() {
                eprintln!(
                    "Warning: Launching damaged base ({} problem(s)):",
                    prepared.warnings.len()
                );
                print_base_problems(&prepared.warnings);
            }
            println!("Program:           {}", prepared.resolved.program.display());
            println!("Working Directory: {}", prepared.resolved.cwd.display());
            println!("PID:               {}", launched.pid());
            if !prepared.resolved.env.is_empty() {
                println!("Environment:");
                for (k, v) in &prepared.resolved.env {
                    println!("  {k}={}", v.to_string_lossy());
                }
            }
        }

        let exit_report = agora_core::game_launch::wait_for_exit(
            &manifest.location,
            &mut launched,
            Duration::from_millis(250),
            Duration::from_secs(5),
        );

        let ver = agora_core::game_base::verify_base(
            &manifest,
            agora_core::game_base::VerifyDepth::Quick,
            &|p| game_def.is_declared_write(p),
            &|p| game_def.is_excluded(p),
        );

        if json {
            let out = serde_json::json!({
                "status": "exited",
                "base_id": base_id,
                "pid": launched.pid(),
                "program": prepared.resolved.program,
                "cwd": prepared.resolved.cwd,
                "env": env_map,
                "warnings": prepared.warnings,
                "runtime_findings": prepared.runtime_findings,
                "load_order_findings": prepared.load_order_findings,
                "generated_findings": prepared.generated_findings,
                "diagnostics": prepared.diagnostics,
                "requirement_findings": prepared.requirements,
                "processes": exit_report.processes,
                "relaunched_outside": exit_report.relaunched_outside,
                "game_writes": ver.game_writes,
                "problems": ver.problems,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!("Processes running from base:");
            if exit_report.processes.is_empty() {
                println!("  (none)");
            } else {
                for p in &exit_report.processes {
                    println!("  - PID {}: {}", p.pid, p.exe.display());
                }
            }
            if exit_report.relaunched_outside {
                eprintln!("Warning: A process with the game's executable name ran outside the base folder (possible relaunch from store).");
            }
            if !ver.game_writes.is_empty() {
                println!("Game writes ({}):", ver.game_writes.len());
                for w in &ver.game_writes {
                    println!("  - {w}");
                }
            }
            if ver.problems.is_empty() {
                println!("Base verified clean after launch.");
            } else {
                eprintln!("Base has {} problem(s) after launch:", ver.problems.len());
                print_base_problems(&ver.problems);
            }
        }

        if !ver.problems.is_empty() {
            std::process::exit(1);
        }
    }
    Ok(())
}

/// The CLI's reading of the shared dispatch: a Steam hand-off ends the command, an ordinary route
/// falls through to the normal launch, and a failed hand-off is an error (the ordinary path cannot
/// start a Steam game either).
fn cli_dispatch_outcome(
    result: Result<agora_core::game_wrap::PlatformLaunch, agora_core::game_wrap::WrapError>,
) -> Result<
    Option<agora_core::game_discovery::steam::SteamLaunchStatus>,
    agora_core::game_wrap::WrapError,
> {
    use agora_core::game_wrap::PlatformLaunch;
    match result {
        Ok(PlatformLaunch::Steam(status)) => Ok(Some(status)),
        Ok(PlatformLaunch::Ordinary) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Refuse a launch while another instance of the same game is live, unless `alongside` is the
/// user's answer. The refusal is core's `ERR_INSTANCE_RUNNING` class: a game is using the instance,
/// exit 1, the same class as the other "a game is running" refusals.
fn refuse_another_instance_running(
    ctx: &agora_core::ctx::Ctx,
    instance_id: &str,
    alongside: bool,
    json: bool,
) -> anyhow::Result<()> {
    if alongside {
        return Ok(());
    }
    let record = match agora_core::game_instance::get(ctx, instance_id)? {
        Some(record) => record,
        // The launch's own "instance not found" answer comes from the path below.
        None => return Ok(()),
    };
    let Some(definition) = ctx.games.game(&record.game) else {
        return Ok(());
    };
    if let Err(error) = agora_core::game_instance::check_no_other_instance_running(
        ctx,
        instance_id,
        definition,
        alongside,
    ) {
        let code = agora_core::error_code::ErrorCode::InstanceRunning.as_str();
        let exit_code = agora_core::error_code::ErrorCode::InstanceRunning.exit_code();
        let running = match &error {
            agora_core::game_instance::InstanceError::AnotherInstanceRunning {
                instance_id,
                ..
            } => Some(instance_id.as_str()),
            _ => None,
        };
        if json {
            let mut out = serde_json::json!({
                "status": "error",
                "error": error.to_string(),
                "code": code,
                "exitCode": exit_code,
            });
            if let Some(running) = running {
                out["instanceId"] = serde_json::json!(running);
            }
            eprintln!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            eprintln!("{code}: {error}");
        }
        std::process::exit(exit_code);
    }
    Ok(())
}

fn report_handoff_error(
    error: &agora_core::game_wrap::WrapError,
    instance_id: &str,
    json: bool,
) -> anyhow::Result<i32> {
    let code = error.code();
    let exit_code = code.map_or(1, agora_core::error_code::ErrorCode::exit_code);
    // Core says what happened; the command, its flags and the instance are this frontend's.
    let way_out = match error {
        agora_core::game_wrap::WrapError::SandboxedSteam(_) => {
            Some(cli_way_out::steam_sandbox(instance_id))
        }
        _ => code.and_then(|code| cli_way_out::for_code(code, instance_id)),
    };
    if json {
        let mut out = serde_json::json!({
            "status": "error",
            "error": error.to_string(),
            "exitCode": exit_code,
        });
        if let Some(code) = code {
            out["code"] = serde_json::json!(code.as_str());
        }
        if let Some(way_out) = &way_out {
            out["nextStep"] = serde_json::json!(way_out);
        }
        eprintln!("{}", serde_json::to_string_pretty(&out)?);
    } else if let Some(code) = code {
        eprintln!("{}: {error}", code.as_str());
    } else {
        eprintln!("Error: {error}");
    }
    if !json {
        if let Some(way_out) = way_out {
            eprintln!("{way_out}");
        }
    }
    Ok(exit_code)
}

/// On Linux, the shared dispatch hands a Steam store game or shortcut to Steam with the player's
/// answers to launch refusals.
fn cli_platform_launch(
    ctx: &agora_core::ctx::Ctx,
    instance_id: &str,
    json: bool,
    plain: bool,
    without_mods: bool,
    alongside: bool,
    skip_redirected: bool,
) -> anyhow::Result<Option<i32>> {
    use agora_core::game_wrap::{dispatch_launch, LaunchPlatform};
    let status = match cli_dispatch_outcome(dispatch_launch(
        ctx,
        instance_id,
        LaunchPlatform::Native,
        plain,
        without_mods,
        alongside,
        skip_redirected,
    )) {
        Ok(Some(status)) => status,
        Ok(None) => return Ok(None),
        Err(error) => return Ok(Some(report_handoff_error(&error, instance_id, json)?)),
    };

    if let Some(warning) = status.handoff_warning() {
        eprintln!("{warning}");
    }
    if let Some(warning) = &status.plugin_warning {
        eprintln!("Warning: {warning}");
    }
    if json {
        let mut out = serde_json::json!({
            "status": "launching",
            "instance_id": instance_id,
            "app_id": status.app_id,
            "configured": status.configured,
            "wrapper_present": status.wrapper_present,
            "launch_options_text": status.expected,
            "launch_options_files": status.files,
            "problems": status.problems,
            "launcher": status.launcher,
            "exitCode": 0,
        });
        if status.without_mods {
            out["without_mods"] = serde_json::json!(true);
        }
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else if !status.without_mods {
        println!(
            "Asked Steam to start app {} through {}. Agora recorded instance '{}' for the next two minutes.",
            status.app_id,
            if status.launcher.is_empty() {
                "steam"
            } else {
                status.launcher.as_str()
            },
            instance_id
        );
        print_linux_launch_options(&status);
    }
    Ok(Some(0))
}

fn print_linux_launch_options(status: &agora_core::game_discovery::steam::SteamLaunchStatus) {
    if status.wrapper_present {
        println!(
            "Steam's launch options already run the wrapper: {}",
            status.configured.as_deref().unwrap_or_default()
        );
        return;
    }
    println!();
    println!("Steam's launch options for this game do not run Agora yet.");
    println!("Paste this into the game's Properties -> Launch Options:");
    println!("  {}", agora_core::game_discovery::steam::WRAPPER_TEXT);
    if status.files.is_empty() {
        println!(
            "Steam's userdata folder was not found, so Agora could not read the current value."
        );
    } else {
        println!("Agora looked in:");
        for file in &status.files {
            println!("  {}", file.display());
        }
    }
    for problem in &status.problems {
        println!("  could not read {problem}");
    }
}

/// The two ways to run an instance from `next`: for this launch, and for good.
fn vfs_retry_commands(instance_id: &str, next: agora_core::game_deploy::DeployMode) -> Vec<String> {
    vec![
        format!("agora games instance launch {instance_id} --deployment {next}"),
        format!("agora games instance set-deployment {instance_id} {next}"),
    ]
}

/// What running from `next` instead of the virtual file system gives up, for this game.
fn vfs_tradeoff_lines(next: agora_core::game_deploy::DeployMode) -> Vec<&'static str> {
    use agora_core::game_deploy::DeployMode;
    match next {
        DeployMode::Links => vec![
            "Linked files cannot catch writes: a mod that edits its own files in place may be refused.",
            "Small config files are copies, so most mods still work.",
        ],
        DeployMode::Copies => vec![
            "Copied files take more disk space and longer to switch between instances.",
            "Every file can be written, but only in this instance's own copy.",
        ],
        DeployMode::Virtual => Vec::new(),
    }
}

/// The virtual file system could not start and nothing was launched: say what happened and what
/// the next rung means, and in a terminal ask whether to try it. Returns `next` on yes. Any other
/// answer, no terminal, or `--json` (which never prompts) prints how to run from `next` and exits
/// 1.
fn offer_vfs_fallback(
    error: &agora_core::game_instance::InstanceError,
    instance_id: &str,
    next: agora_core::game_deploy::DeployMode,
    json: bool,
) -> anyhow::Result<agora_core::game_deploy::DeployMode> {
    let retry = vfs_retry_commands(instance_id, next);
    if json {
        let out = serde_json::json!({
            "status": "error",
            "error": format!("{error}"),
            "exitCode": 1,
            "nextDeployment": next.as_str(),
            "retry": retry,
        });
        eprintln!("{}", serde_json::to_string_pretty(&out)?);
        std::process::exit(1);
    }
    eprintln!("Error: {error}");
    for line in vfs_tradeoff_lines(next) {
        eprintln!("{line}");
    }
    if std::io::stdin().is_terminal()
        && ask_yes_no(&format!("Try again from {}? [y/N]: ", next.plain_name()))?
    {
        return Ok(next);
    }
    eprintln!("To run from {} instead:", next.plain_name());
    eprintln!("  {}    (this launch only)", retry[0]);
    eprintln!("  {}    (every launch)", retry[1]);
    std::process::exit(1);
}

/// A session under the virtual file system ended programs the game started. Say which and why;
/// in a terminal ask whether to start the game again from `next` now. Returns whether to.
fn offer_restart_after_vfs_ended(
    ended: &[agora_core::game_launch::EndedProcess],
    instance_id: &str,
    next: agora_core::game_deploy::DeployMode,
) -> anyhow::Result<bool> {
    eprintln!(
        "The virtual file system stopped {} program(s) the game started, because it could not protect them:",
        ended.len()
    );
    for process in ended {
        eprintln!(
            "  - {} (pid {}): {}",
            process.exe, process.pid, process.reason
        );
    }
    eprintln!("Something the game needed from them may not have worked.");
    for line in vfs_tradeoff_lines(next) {
        eprintln!("{line}");
    }
    if std::io::stdin().is_terminal()
        && ask_yes_no(&format!(
            "Start the game again from {} now? [y/N]: ",
            next.plain_name()
        ))?
    {
        return Ok(true);
    }
    let retry = vfs_retry_commands(instance_id, next);
    eprintln!("To run from {} instead:", next.plain_name());
    eprintln!("  {}    (this launch only)", retry[0]);
    eprintln!("  {}    (every launch)", retry[1]);
    Ok(false)
}

/// The part of a "Deployed:" line that says what an in-place update kept and removed, starting with
/// a comma. Empty when neither is non-zero (a full build), so the line is unchanged then.
pub(crate) fn kept_removed_note(kept: usize, removed: usize) -> String {
    let mut note = String::new();
    if kept > 0 {
        note.push_str(&format!(", {kept} kept"));
    }
    if removed > 0 {
        note.push_str(&format!(", {removed} removed"));
    }
    note
}

/// What a launch's deployment did, as data: the counts the human "Deployed:" lines print.
fn deploy_summary_json(
    outcome: Option<&agora_core::game_deploy::DeployOutcome>,
) -> serde_json::Value {
    use agora_core::game_deploy::DeployOutcome;
    match outcome {
        None => serde_json::Value::Null,
        Some(DeployOutcome::UpToDate { .. }) => serde_json::json!({ "status": "up_to_date" }),
        Some(DeployOutcome::Built {
            linked,
            copied,
            copied_bytes,
            config_copied,
            kept,
            removed,
            harvest,
            ..
        }) => serde_json::json!({
            "status": "built",
            "linked": linked,
            "copied": copied,
            "copied_bytes": copied_bytes,
            "config_copied": config_copied,
            "kept": kept,
            "removed": removed,
            "harvest": harvest.as_ref().map(|h| serde_json::json!({
                "copied_to_writable": h.copied_to_writable.len(),
                "base_files_changed": h.base_files_changed.len(),
                "whiteouts_added": h.whiteouts_added.len(),
                "writable_files_removed": h.writable_files_removed.len(),
            })),
        }),
    }
}

#[cfg(test)]
mod tests {
    /// A Steam instance that cannot reach Steam must not be handed to the ordinary launch: that
    /// path cannot start it. Only the dispatch's ordinary route falls through.
    #[test]
    fn only_an_ordinary_dispatch_falls_through_to_the_cli_launch() {
        use agora_core::game_discovery::steam::SteamLaunchStatus;
        use agora_core::game_wrap::{PlatformLaunch, WrapError};
        let ordinary = super::cli_dispatch_outcome(Ok(PlatformLaunch::Ordinary));
        assert!(ordinary
            .expect("an ordinary route is not an error")
            .is_none());
        let steam = super::cli_dispatch_outcome(Ok(PlatformLaunch::Steam(SteamLaunchStatus {
            app_id: "4242".into(),
            expected: "agora games wrap %command%".into(),
            configured: None,
            wrapper_present: true,
            files: Vec::new(),
            problems: Vec::new(),
            sandbox_warning: None,
            without_mods: false,
            plugin_warning: None,
            launcher: "fake steam".into(),
        })));
        assert!(steam
            .expect("a Steam hand-off ends the CLI launch")
            .is_some());
        assert!(super::cli_dispatch_outcome(Err(WrapError::SteamMissing)).is_err());
        assert!(
            super::cli_dispatch_outcome(Err(WrapError::InstallNotFound("skyrim".into()))).is_err()
        );
    }

    #[test]
    fn a_sandbox_refusal_uses_the_decision_exit_code() {
        let refusal = agora_core::game_wrap::WrapError::SandboxedSteam("Steam is sandboxed".into());
        assert_eq!(
            super::report_handoff_error(&refusal, "skyrim", true).unwrap(),
            71
        );
    }
}
