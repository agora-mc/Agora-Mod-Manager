//! `agora games tools-swap ...` and `agora games instance tools ...` (MASTER_SPEC §26.9):
//! thin CLI adapters over `agora_core::game_tools`, `agora_core::game_tool_swap`, and
//! `agora_core::game_tool_copy`.

use std::io::{IsTerminal, Write};

use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum ToolsSwapCmd {
    /// List the swaps still in progress: the game, the store, the instance and the tool, and what the
    /// real Data folder and its aside folder are now.
    Status,
    /// Put back every interrupted swap whose tool run is no longer going. Nothing is merged or
    /// overwritten: a case that needs a hand is reported with the steps.
    Restore,
    /// Delete an instance's kept copy of its Data folder (MASTER_SPEC §26.9). Only a copy whose marker
    /// names the instance is deleted. The instance's next swap copies Data again.
    RemoveCopy {
        /// Instance ID.
        instance_id: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum InstanceToolsCmd {
    /// List tools installed in the instance or with output there, with their installation and output status.
    List {
        /// Instance ID.
        instance_id: String,
        /// Include all tools the game declares, even if they are missing and have no output.
        #[arg(long)]
        all: bool,
    },
    /// Run a tool in the instance. A run that exits 0 becomes the tool's output; any other run is
    /// discarded, and the output that was in effect stays.
    Run {
        /// Instance ID.
        instance_id: String,
        /// Tool ID, e.g. nemesis.
        tool: String,
        /// How the run's writes are captured: `auto` (the virtual file system, or linked files when it
        /// cannot start), `vfs` (the virtual file system only), `links` (linked files only), or `swap`
        /// (the real install's Data folder is swapped for a copy of the instance's Data for the run). A
        /// tool that works on the real install needs `swap`; `auto` asks before it uses it.
        #[arg(long, default_value = "auto", value_name = "auto|vfs|links|swap")]
        capture: String,
        /// Linux Windows tool scale in percent. Overrides the saved scale and the tool's default.
        #[arg(long, value_name = "percent", value_parser = clap::value_parser!(u16).range(100..=300))]
        scale: Option<u16>,
        /// On Linux, end programs already using the game's Proton prefix before running the tool.
        #[arg(long)]
        end_running: bool,
        /// Confirm a swap without asking, after it has shown what it costs. Needed when there is no
        /// terminal to ask in.
        #[arg(long)]
        yes: bool,
    },
    /// Make the previous output current again. The game reads it on its next launch.
    Rollback {
        /// Instance ID.
        instance_id: String,
        /// Tool ID, e.g. nemesis.
        tool: String,
    },
    /// Remove a tool's output from the instance, with its generations.
    Remove {
        /// Instance ID.
        instance_id: String,
        /// Tool ID, e.g. nemesis.
        tool: String,
    },
    /// Show the files a tool's output added, changed and removed between its previous and current
    /// generations.
    Diff {
        /// Instance ID.
        instance_id: String,
        /// Tool ID, e.g. nemesis.
        tool: String,
    },
    /// List a mod-writing tool's earlier outputs, newest last.
    Outputs {
        /// Instance ID.
        instance_id: String,
        /// Tool ID.
        tool: String,
    },
    /// Use one of a tool's earlier outputs again.
    UseOutput {
        /// Instance ID.
        instance_id: String,
        /// Tool ID.
        tool: String,
        /// The output's item ID, from `tools outputs`.
        item_id: String,
    },
    /// Save a value for one of a tool's inputs. Leave the value out (or empty) to clear it, so
    /// the input's default applies again.
    SetInput {
        /// Instance ID.
        instance_id: String,
        /// Tool ID.
        tool: String,
        /// The input's ID.
        input_id: String,
        /// The value to save.
        value: Option<String>,
    },
}

impl InstanceToolsCmd {
    fn instance_id(&self) -> &str {
        match self {
            InstanceToolsCmd::List { instance_id, .. }
            | InstanceToolsCmd::Run { instance_id, .. }
            | InstanceToolsCmd::Rollback { instance_id, .. }
            | InstanceToolsCmd::Remove { instance_id, .. }
            | InstanceToolsCmd::Diff { instance_id, .. }
            | InstanceToolsCmd::Outputs { instance_id, .. }
            | InstanceToolsCmd::UseOutput { instance_id, .. }
            | InstanceToolsCmd::SetInput { instance_id, .. } => instance_id,
        }
    }
}

pub(crate) fn run_tools_swap_command(
    ctx: &agora_core::ctx::Ctx,
    json: bool,
    action: ToolsSwapCmd,
) -> anyhow::Result<()> {
    match action {
        ToolsSwapCmd::Status => {
            let pending = agora_core::game_tool_swap::pending(ctx);
            if json {
                let list: Vec<serde_json::Value> = pending
                    .iter()
                    .map(|p| {
                        serde_json::json!({
                            "game": p.game,
                            "store": p.store,
                            "journal": p.path.display().to_string(),
                            "running": p.running,
                            "read_error": p.read_error,
                            "swap": p.journal,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if pending.is_empty() {
                println!("No tool swap is in progress.");
            } else {
                println!("Tool swaps in progress ({}):", pending.len());
                for p in &pending {
                    println!("\nGame:     {}", p.game);
                    println!("Store:    {}", p.store);
                    println!("Journal:  {}", p.path.display());
                    match &p.journal {
                        Some(j) => {
                            println!("Instance: {} (tool {})", j.instance_id, j.tool);
                            println!(
                                "Running:  {}",
                                if p.running {
                                    "yes, a tool run is still going"
                                } else {
                                    "no"
                                }
                            );
                            println!(
                                "Real Data: {}",
                                agora_core::game_tool_swap::describe_folder(&j.real_data)
                            );
                            println!(
                                "Aside:     {}",
                                agora_core::game_tool_swap::describe_folder(&j.aside)
                            );
                        }
                        None => println!(
                            "Unreadable: {}",
                            p.read_error.as_deref().unwrap_or("unknown error")
                        ),
                    }
                }
                println!("\nRun `agora games tools-swap restore` to put back the ones that are not running.");
            }
        }
        ToolsSwapCmd::Restore => {
            let results = agora_core::game_tool_swap::recover_all(ctx);
            let mut stuck = false;
            if results.is_empty() {
                println!("No tool swap is in progress.");
            }
            for result in results {
                match result {
                    agora_core::game_tool_swap::Recovery::Restored(j) => println!(
                        "Put back the real Data folder of {} ({}) after the interrupted run of {} for instance {}.",
                        j.game, j.store, j.tool, j.instance_id
                    ),
                    agora_core::game_tool_swap::Recovery::Stuck(message) => {
                        stuck = true;
                        eprintln!("{message}");
                    }
                }
            }
            if stuck {
                std::process::exit(1);
            }
        }
        ToolsSwapCmd::RemoveCopy { instance_id } => {
            let record = agora_core::game_instance::get(ctx, &instance_id)?
                .ok_or_else(|| anyhow::anyhow!("Instance '{instance_id}' not found."))?;
            let game_def = ctx
                .games
                .game(&record.game)
                .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", record.game))?;
            let outcome = agora_core::game_tool_copy::remove_kept_copy(ctx, game_def, &instance_id);
            match outcome {
                Ok(removed) => {
                    let removed = removed == agora_core::game_tool_copy::RemoveCopy::Removed;
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "instance_id": instance_id,
                                "removed": removed,
                            }))?
                        );
                    } else if removed {
                        println!(
                            "Removed the kept copy of Data for instance {instance_id}. Its next swap copies Data again."
                        );
                    } else {
                        println!("Instance {instance_id} has no kept copy of Data.");
                    }
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
    }
    Ok(())
}

/// `games instance tools`: run a tool, or list, roll back, remove or diff the output it wrote. A run
/// that does not promote its output exits 1, as a failed build should.
pub(crate) fn instance_tools_command(
    ctx: &agora_core::ctx::Ctx,
    json: bool,
    action: InstanceToolsCmd,
    while_running: bool,
) -> anyhow::Result<()> {
    use agora_core::game_tools;
    use agora_game_api::ToolId;

    let instance_id = action.instance_id().to_string();
    let record = match agora_core::game_instance::get(ctx, &instance_id)? {
        Some(r) => r,
        None => ini_fail(json, format!("Instance '{instance_id}' not found.")),
    };
    let game_def = ctx
        .games
        .game(&record.game)
        .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", record.game))?;
    let fail = |message: String| -> ! { ini_fail(json, message) };
    let tool_id = |tool: &str| -> ToolId {
        ToolId::new(tool).unwrap_or_else(|e| ini_fail(json, e.to_string()))
    };

    match action {
        InstanceToolsCmd::List { all, .. } => {
            let mut states = game_tools::list(ctx, &instance_id, game_def)
                .unwrap_or_else(|e| tool_fail(json, &e));
            if !all {
                states.retain(game_tools::ToolState::is_present);
            }
            if json {
                #[derive(serde::Serialize)]
                struct ListedTool {
                    #[serde(flatten)]
                    state: game_tools::ToolState,
                    installed: bool,
                }
                let tools: Vec<_> = states
                    .into_iter()
                    .map(|state| ListedTool {
                        installed: state.found.is_some(),
                        state,
                    })
                    .collect();
                let out = serde_json::json!({
                    "instance_id": instance_id,
                    "tools": tools,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else if states.is_empty() && game_def.tool_ids.is_empty() {
                println!("Game '{}' declares no tools.", game_def.name);
            } else if states.is_empty() {
                println!("This instance has no installed tools or tool output. Use --all to see the game's tools.");
            } else {
                for state in &states {
                    let status = state.status.map(|s| s.as_str()).unwrap_or("not built");
                    let current = state.current.as_deref().unwrap_or("none");
                    let previous = state.previous.as_deref().unwrap_or("none");
                    let installed = if state.found.is_some() {
                        "installed"
                    } else {
                        "not installed"
                    };
                    let declared = if state.declared {
                        ""
                    } else {
                        " (no longer declared by the game)"
                    };
                    println!(
                        "{} ({}): {installed}, output {status}, generation {current}, previous {previous}{declared}",
                        state.name, state.tool
                    );
                }
            }
        }
        InstanceToolsCmd::Run {
            tool,
            capture,
            scale,
            end_running,
            yes,
            ..
        } => {
            let tool = tool_id(&tool);
            let capture = game_tools::CaptureMode::parse(&capture).unwrap_or_else(|| {
                fail(format!(
                    "--capture must be auto, vfs, links or swap, not '{capture}'"
                ))
            });
            capture
                .validate_platform()
                .unwrap_or_else(|error| tool_fail(json, &error));
            let cancel = agora_core::event_sink::CancellationToken::new();
            let launcher = &agora_core::game_launch::SystemLauncher;
            let tool_scale =
                scale.map_or(game_tools::ToolScale::Auto, game_tools::ToolScale::Explicit);
            // `confirmed` is passed true only on the paths below that showed the swap's costs and got a yes.
            let run_as = |capture: game_tools::CaptureMode, confirmed: bool, end_running: bool| {
                game_tools::run_while_running(
                    ctx,
                    &instance_id,
                    game_def,
                    &tool,
                    capture,
                    confirmed,
                    launcher,
                    &cancel,
                    while_running,
                    game_tools::ToolRunOptions {
                        scale: tool_scale,
                        end_running,
                    },
                )
            };
            let mut outcome = if capture == game_tools::CaptureMode::Swap {
                // A swap is only run after it has said what it costs and been confirmed.
                if !confirm_swap(ctx, &instance_id, game_def, tool.as_str(), json, yes)? {
                    std::process::exit(1);
                }
                run_as(capture, true, false).unwrap_or_else(|e| tool_fail(json, &e))
            } else {
                let scale_flag =
                    scale.map_or_else(String::new, |percent| format!(" --scale {percent}"));
                let retry = format!(
                    "{}{} --end-running",
                    tool_run_command(&instance_id, tool.as_str(), capture),
                    scale_flag
                );
                match with_prefix_consent(json, end_running, &retry, |end| {
                    run_as(capture, false, end)
                })? {
                    Ok(outcome) => outcome,
                    // `auto` refuses a tool that works on the real install, before anything is deployed.
                    Err(game_tools::ToolError::InstallPathNeedsSwap { .. }) => {
                        if confirm_swap(ctx, &instance_id, game_def, tool.as_str(), json, yes)? {
                            run_as(game_tools::CaptureMode::Swap, true, false)
                                .unwrap_or_else(|e| tool_fail(json, &e))
                        } else {
                            std::process::exit(1);
                        }
                    }
                    // The virtual file system could not start and nothing ran: `auto` asks before it
                    // captures from the next tier, and an explicit `vfs` refuses and names it.
                    Err(e) => match vfs_next_tier(&e) {
                        Some(next) => {
                            if capture != game_tools::CaptureMode::Auto {
                                refuse_vfs_tool(json, &instance_id, tool.as_str(), &e, next);
                            }
                            offer_vfs_tool_fallback(
                                ctx,
                                game_def,
                                &instance_id,
                                tool.as_str(),
                                &e,
                                next,
                                json,
                                yes,
                            )?;
                            // The next tier runs, and its outcome says that the virtual file system failed first.
                            // Under `--json` the refusal's offers ride on that outcome; in text they were printed.
                            let mut out = game_tools::run_after_vfs_refusal(
                                ctx,
                                &instance_id,
                                game_def,
                                &tool,
                                next,
                                // `offer_vfs_tool_fallback` above showed the swap's costs and got a yes.
                                true,
                                &vfs_refusal_reason(&e),
                                launcher,
                                &cancel,
                            )
                            .unwrap_or_else(|e| tool_fail(json, &e));
                            if json {
                                merge_offers(&mut out.offers, vfs_refusal_offers(&e));
                            }
                            out
                        }
                        None => tool_fail(json, &e),
                    },
                }
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                print_tool_run(&outcome);
                // What a tool that keeps failing can try next. Each one is asked about or printed, and
                // none is applied on its own (MASTER_SPEC §26.9, decision 3).
                for offer in outcome.offers.clone() {
                    match offer {
                        game_tools::ToolOffer::CopySwap { costs } => {
                            for line in swap_cost_lines(tool.as_str(), &costs) {
                                println!("{line}");
                            }
                            let command = tool_run_command(
                                &instance_id,
                                tool.as_str(),
                                game_tools::CaptureMode::Swap,
                            );
                            if std::io::stdin().is_terminal()
                                && ask_yes_no("Try the full-copy swap now? [y/N]: ")?
                            {
                                outcome = run_as(game_tools::CaptureMode::Swap, true, false)
                                    .unwrap_or_else(|e| tool_fail(json, &e));
                                print_tool_run(&outcome);
                            } else {
                                println!("To try it, run:");
                                println!("  {command}");
                            }
                        }
                        game_tools::ToolOffer::SwitchToLinks => {
                            for line in switch_to_links_lines(&instance_id) {
                                println!("{line}");
                            }
                        }
                    }
                }
            }
            if !outcome.promoted {
                std::process::exit(1);
            }
        }
        InstanceToolsCmd::Rollback { tool, .. } => {
            let tool = tool_id(&tool);
            let state = game_tools::rollback_while_running(
                ctx,
                &instance_id,
                game_def,
                &tool,
                while_running,
            )
            .unwrap_or_else(|e| tool_fail(json, &e));
            if json {
                println!("{}", serde_json::to_string_pretty(&state)?);
            } else {
                println!(
                    "{} rolled back: its output is now generation {}, with generation {} kept. The game reads it on its next launch.",
                    state.name,
                    state.current.as_deref().unwrap_or("none"),
                    state.previous.as_deref().unwrap_or("none")
                );
            }
        }
        InstanceToolsCmd::Remove { tool, .. } => {
            let tool = tool_id(&tool);
            let removed =
                game_tools::remove_while_running(ctx, &instance_id, game_def, &tool, while_running)
                    .unwrap_or_else(|e| tool_fail(json, &e));
            if json {
                let out = serde_json::json!({
                    "instance_id": instance_id,
                    "tool": tool.to_string(),
                    "removed_generations": removed,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "Removed {tool} from instance '{instance_id}', with {} generation folder(s).",
                    removed.len()
                );
            }
        }
        InstanceToolsCmd::Diff { tool, .. } => {
            let tool = tool_id(&tool);
            let report =
                game_tools::diff(ctx, &instance_id, &tool).unwrap_or_else(|e| tool_fail(json, &e));
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "{tool}: generation {} compared with the previous generation {}.",
                    report.current, report.previous
                );
                if report.added.is_empty() && report.changed.is_empty() && report.removed.is_empty()
                {
                    println!("No file differs between the two generations.");
                }
                for (label, files) in [
                    ("Added", &report.added),
                    ("Changed", &report.changed),
                    ("Removed", &report.removed),
                ] {
                    if !files.is_empty() {
                        println!("{label} ({}):", files.len());
                        for file in files.iter().take(game_tools::REPORTED_PATHS) {
                            println!("  {file}");
                        }
                        if files.len() > game_tools::REPORTED_PATHS {
                            println!(
                                "  ... and {} more",
                                files.len() - game_tools::REPORTED_PATHS
                            );
                        }
                    }
                }
            }
        }
        InstanceToolsCmd::Outputs { tool, .. } => {
            crate::cli_games_parity::tool_outputs(ctx, json, &instance_id, &tool)?
        }
        InstanceToolsCmd::UseOutput { tool, item_id, .. } => {
            crate::cli_games_parity::tool_use_output(
                ctx,
                json,
                &instance_id,
                game_def,
                &tool,
                &item_id,
            )?
        }
        InstanceToolsCmd::SetInput {
            tool,
            input_id,
            value,
            ..
        } => crate::cli_games_parity::tool_set_input(
            ctx,
            json,
            &instance_id,
            game_def,
            &tool,
            &input_id,
            value.as_deref(),
        )?,
    }
    Ok(())
}

pub(crate) fn with_prefix_consent(
    json: bool,
    end_running: bool,
    retry: &str,
    run: impl Fn(bool) -> Result<agora_core::game_tools::RunOutcome, agora_core::game_tools::ToolError>,
) -> anyhow::Result<Result<agora_core::game_tools::RunOutcome, agora_core::game_tools::ToolError>> {
    let result = run(end_running);
    if let Err(agora_core::game_tools::ToolError::BusyPrefix { message }) = &result {
        if !end_running {
            if !json && std::io::stdin().is_terminal() {
                eprintln!("{message}");
                if ask_yes_no("End them and run? [y/N]: ")? {
                    return Ok(run(true));
                }
            }
            ini_fail(json, format!("{message}\nTo end them and run: {retry}"));
        }
    }
    Ok(result)
}

/// What a tool run wrote and what became of it, for people to read.
pub(crate) fn print_tool_run(outcome: &agora_core::game_tools::RunOutcome) {
    use agora_core::game_tools::REPORTED_PATHS;

    if let Some(warning) = &outcome.dpi_warning {
        println!("{warning}");
    }
    let current = outcome.current.as_deref().unwrap_or("none");
    let written = outcome.written.len();
    if outcome.promoted {
        let previous = outcome
            .previous
            .as_deref()
            .map(|p| format!(", with generation {p} kept for rollback"))
            .unwrap_or_default();
        println!(
            "{} ran and wrote {written} file(s). Its output is now generation {current}{previous}.",
            outcome.name
        );
    } else if outcome.cancelled {
        println!(
            "{} was cancelled. Its output was discarded, and generation {current} stays in effect.",
            outcome.name
        );
    } else if let (Some(0), Some(reason)) = (outcome.exit_code, outcome.failure.as_deref()) {
        println!(
            "{} exited with code 0, but its output failed a check: {reason}. Its output was discarded, and generation {current} stays in effect.",
            outcome.name
        );
    } else {
        let code = outcome
            .exit_code
            .map(|c| format!("exit code {c}"))
            .unwrap_or_else(|| "no exit code".to_string());
        println!(
            "{} failed ({code}) after writing {written} file(s). Its output was discarded, and generation {current} stays in effect.",
            outcome.name
        );
    }
    if outcome.unchanged_dropped > 0 {
        println!(
            "Left out {} file(s) the tool opened but did not change",
            outcome.unchanged_dropped
        );
    }
    if let Some(layer) = &outcome.copied_layer {
        println!(
            "{}'s own mod ({layer}) was copied for this run, so the tool could rewrite its own files. The mod itself is unchanged.",
            outcome.name
        );
    }
    for path in outcome.written.iter().take(REPORTED_PATHS) {
        println!("  {path}");
    }
    if written > REPORTED_PATHS {
        println!("  ... and {} more", written - REPORTED_PATHS);
    }
    if !outcome.deleted.is_empty() {
        println!(
            "{} file(s) deleted, which the game will no longer see:",
            outcome.deleted.len()
        );
        for path in outcome.deleted.iter().take(REPORTED_PATHS) {
            println!("  {path}");
        }
    }
    match (outcome.capture, outcome.capture_reason.as_deref()) {
        (agora_core::game_tools::CaptureMethod::Links, Some(reason)) => {
            println!("Its writes were captured from linked files, because {reason}.");
        }
        (agora_core::game_tools::CaptureMethod::Links, None) => {
            println!("Its writes were captured from linked files.");
        }
        (agora_core::game_tools::CaptureMethod::Vfs, _) => {
            println!("Its writes were captured under the virtual file system.");
        }
        (agora_core::game_tools::CaptureMethod::LinuxView, _) => {
            println!("Its output was captured from the dedicated folder through the Linux view.");
        }
        (agora_core::game_tools::CaptureMethod::Swap, _) => {
            println!(
                "Its writes were captured from its copy of the instance's Data, which was swapped in for the run. Changed, new and deleted files were compared with the copy's record by size, then time, then bytes, as link capture does. The real Data folder was put back."
            );
        }
    }
    if let Some(report) = &outcome.swap {
        use agora_core::game_tool_copy::CopyKind;
        use agora_core::game_tool_swap::human_bytes;
        let copy = match report.copy {
            CopyKind::Kept => "kept between runs on the install's volume",
            CopyKind::PerRun => "made for this run only, on the install's volume",
        };
        println!(
            "The copy of Data was {copy}. Copied in before the run: {} file(s), {}. Changed or new files captured: {}. Deleted: {}. Copied again after the run to match the plan: {} file(s), {}.",
            report.copied_in_files,
            human_bytes(report.copied_in_bytes),
            report.captured_files,
            report.deleted_files,
            report.refreshed_files,
            human_bytes(report.refreshed_bytes),
        );
    }
    if let Some(folder) = &outcome.failed_folder {
        println!("The discarded run is kept in {}.", folder.display());
    }
    print_install_changes(&outcome.install_changes);
}

/// What a run changed in the real install folder, outside what Agora captured. Says plainly that the
/// tool wrote there, and that Agora did not capture it. A report only.
fn print_install_changes(changes: &agora_core::install_watch::InstallChanges) {
    use agora_core::game_tools::REPORTED_PATHS;

    if let Some(reason) = &changes.unavailable {
        println!(
            "The real install folder could not be watched ({reason}), so its writes are not known."
        );
    }
    let total = changes.created.len() + changes.changed.len() + changes.deleted.len();
    if total > 0 {
        println!(
            "The tool wrote {total} path(s) in the real install folder. Agora did not capture them, and they are not part of the output:"
        );
        for (label, paths) in [
            ("Created", &changes.created),
            ("Changed", &changes.changed),
            ("Deleted", &changes.deleted),
        ] {
            if paths.is_empty() {
                continue;
            }
            println!("{label} ({}):", paths.len());
            for path in paths.iter().take(REPORTED_PATHS) {
                println!("  {path}");
            }
            if paths.len() > REPORTED_PATHS {
                println!("  ... and {} more", paths.len() - REPORTED_PATHS);
            }
        }
    }
    if changes.may_be_incomplete {
        println!("Changes may have been missed: the watch of the real install folder lost events.");
    }
}

/// What a swap costs and does, in words for a person (MASTER_SPEC §26.9, decision 7): the disk space,
/// whether the first run copies everything and later runs only what changed (or every run copies it
/// all), and that the real Data folder is renamed for the length of the run.
pub(crate) fn swap_cost_lines(
    tool: &str,
    costs: &agora_core::game_tool_copy::SwapCosts,
) -> Vec<String> {
    use agora_core::game_tool_swap::human_bytes;
    let volume = costs.copy_folder.display();
    let mut lines = vec![format!(
        "{tool} works on the real install's Data folder, so it runs on a copy of the instance's Data, swapped in for the length of the run."
    )];
    lines.push(match costs.free_bytes {
        Some(free) => format!(
            "Disk space: the copy needs {} on the volume of {volume}, and {} is free there.",
            human_bytes(costs.copy_bytes),
            human_bytes(free)
        ),
        None => format!(
            "Disk space: the copy needs {} on the volume of {volume}. The free space there could not be read.",
            human_bytes(costs.copy_bytes)
        ),
    });
    lines.push(format!(
        "The instance's Data is {} in {} file(s).",
        human_bytes(costs.data_bytes),
        costs.data_files
    ));
    if costs.same_volume && costs.kept_copy_exists {
        lines.push(format!(
            "A kept copy from an earlier run is there, so this run copies only what changed: {} in {} file(s). Later runs do the same.",
            human_bytes(costs.copy_bytes),
            costs.copy_files
        ));
    } else if costs.same_volume {
        lines.push(format!(
            "The copy is kept between runs on this volume. The first run copies everything ({} in {} file(s)); later runs copy only what changed.",
            human_bytes(costs.copy_bytes),
            costs.copy_files
        ));
    } else {
        lines.push(format!(
            "The copy would be on another volume from the install, so every run copies all of Data in ({} in {} file(s)) and the changes back out. The copy is deleted after the run.",
            human_bytes(costs.copy_bytes),
            costs.copy_files
        ));
    }
    lines.push(
        "The real Data folder is renamed for the length of the run. Steam must not update the game, and the game must not be started meanwhile."
            .to_string(),
    );
    if costs.steam_running {
        lines.push(
            "Warning: Steam is running. Close it before the swap, or it may update the game while Data is renamed."
                .to_string(),
        );
    }
    lines
}

/// The swap's costs, shown before a swap runs (MASTER_SPEC §26.9, decision 7). `yes` confirms it. In a
/// terminal the CLI asks; without one it needs `yes`, and otherwise prints the command and refuses.
/// Under `--json` the costs travel in the error. `Ok(true)` runs the swap.
fn confirm_swap(
    ctx: &agora_core::ctx::Ctx,
    instance_id: &str,
    game_def: &agora_game_api::GameDefinition,
    tool: &str,
    json: bool,
    yes: bool,
) -> anyhow::Result<bool> {
    let command = tool_run_command(instance_id, tool, agora_core::game_tools::CaptureMode::Swap);
    let costs = match agora_core::game_tool_copy::swap_costs(ctx, instance_id, game_def) {
        Ok(costs) => costs,
        Err(e) => ini_fail(json, e.to_string()),
    };
    let lines = swap_cost_lines(tool, &costs);
    if !json {
        for line in &lines {
            eprintln!("{line}");
        }
    }
    if yes {
        return Ok(true);
    }
    if json {
        let out = serde_json::json!({
            "status": "error",
            "error": lines.join(" "),
            "exitCode": 1,
            "retry": [command],
        });
        eprintln!("{}", serde_json::to_string_pretty(&out)?);
        std::process::exit(1);
    }
    if std::io::stdin().is_terminal() && ask_yes_no("Run it by swap? [y/N]: ")? {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        eprintln!(
            "There is no terminal to ask in, so the swap was not run. Confirm it with --yes:"
        );
    }
    eprintln!("To run it by swap:");
    eprintln!("  {command}");
    Ok(false)
}

/// The command that runs a tool by a capture, as the CLI prints it. A swap is printed with `--yes`,
/// because a person runs it after the costs have been shown (see `confirm_swap`).
fn tool_run_command(
    instance_id: &str,
    tool: &str,
    capture: agora_core::game_tools::CaptureMode,
) -> String {
    match capture {
        agora_core::game_tools::CaptureMode::Swap => {
            format!("agora games instance tools run {instance_id} {tool} --capture swap --yes")
        }
        other => format!(
            "agora games instance tools run {instance_id} {tool} --capture {}",
            other.as_str()
        ),
    }
}

/// The tier a refused virtual file system run names as its next, when the error is that refusal.
pub(crate) fn vfs_next_tier(
    error: &agora_core::game_tools::ToolError,
) -> Option<agora_core::game_tools::CaptureMode> {
    match error {
        agora_core::game_tools::ToolError::VfsUnavailable { next, .. } => *next,
        _ => None,
    }
}

/// What a tier is called to a person in a question or a line of text.
pub(crate) fn tool_tier_name(capture: agora_core::game_tools::CaptureMode) -> &'static str {
    match capture {
        agora_core::game_tools::CaptureMode::Swap => "the full-copy swap",
        _ => "link capture",
    }
}

/// The two lines that say what switching the instance to links changes, with the command that does it.
/// Nothing is switched here: the user runs the command, or does not.
pub(crate) fn switch_to_links_lines(instance_id: &str) -> Vec<String> {
    vec![
        "Switching this instance to links deploys it as linked files for launches and tools; the virtual file system is no longer used."
            .to_string(),
        format!("  agora games instance set-deployment {instance_id} links"),
    ]
}

/// The step `auto` takes once its virtual file system refused a run (MASTER_SPEC §26.9, decision 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VfsFallbackStep {
    /// Run the next tier now: `--yes` confirms it, with or without `--json`.
    Run,
    /// Ask on the terminal first.
    Ask,
    /// Print what happened and the retry command, and exit 1.
    Stop,
}

/// The step for a refused run, given the flags. `--yes` runs; otherwise `--json` and a run with no
/// terminal stop, and a terminal asks.
pub(crate) fn vfs_fallback_step(json: bool, yes: bool, terminal: bool) -> VfsFallbackStep {
    if yes {
        VfsFallbackStep::Run
    } else if json || !terminal {
        VfsFallbackStep::Stop
    } else {
        VfsFallbackStep::Ask
    }
}

/// The reason a refused virtual file system run gives, for the tier that runs instead.
pub(crate) fn vfs_refusal_reason(error: &agora_core::game_tools::ToolError) -> String {
    match error {
        agora_core::game_tools::ToolError::VfsUnavailable { reason, .. } => reason.clone(),
        other => other.to_string(),
    }
}

/// The offers a refused virtual file system run carries (MASTER_SPEC §26.9, decision 3).
pub(crate) fn vfs_refusal_offers(
    error: &agora_core::game_tools::ToolError,
) -> Vec<agora_core::game_tools::ToolOffer> {
    match error {
        agora_core::game_tools::ToolError::VfsUnavailable { offers, .. } => offers.clone(),
        _ => Vec::new(),
    }
}

/// Add `earlier` to the front of `into`, without repeating an offer.
pub(crate) fn merge_offers(
    into: &mut Vec<agora_core::game_tools::ToolOffer>,
    earlier: Vec<agora_core::game_tools::ToolOffer>,
) {
    let mut merged = Vec::new();
    for offer in earlier.into_iter().chain(std::mem::take(into)) {
        if !merged.contains(&offer) {
            merged.push(offer);
        }
    }
    *into = merged;
}

/// The lines a refused run prints for its offers, in the order the offers come. `costs_shown` is whether
/// the swap's costs are already printed (for a refusal whose next tier is the swap), so they are not
/// printed twice. Nothing is switched or run here.
fn vfs_offer_lines(
    tool: &str,
    instance_id: &str,
    offers: &[agora_core::game_tools::ToolOffer],
    costs_shown: bool,
) -> Vec<String> {
    use agora_core::game_tools::{CaptureMode, ToolOffer};
    let mut lines = Vec::new();
    for offer in offers {
        match offer {
            ToolOffer::CopySwap { costs } => {
                if !costs_shown {
                    lines.extend(swap_cost_lines(tool, costs));
                }
                lines.push(format!(
                    "To try the full-copy swap: {}",
                    tool_run_command(instance_id, tool, CaptureMode::Swap)
                ));
            }
            ToolOffer::SwitchToLinks => lines.extend(switch_to_links_lines(instance_id)),
        }
    }
    lines
}

/// The `--json` envelope of a tool run refused because the virtual file system could not start: what
/// happened, the tier that runs it instead, its costs (for a swap), the exact command that runs it, and
/// the offers the refusal carries.
pub(crate) fn vfs_tool_envelope(
    error: &str,
    next: agora_core::game_tools::CaptureMode,
    command: &str,
    costs: &[String],
    offers: &[agora_core::game_tools::ToolOffer],
) -> serde_json::Value {
    serde_json::json!({
        "status": "error",
        "error": error,
        "exitCode": 1,
        "nextCapture": next.as_str(),
        "costs": costs,
        "offers": offers,
        "retry": [command],
    })
}

/// An explicit `--capture vfs` whose virtual file system cannot start: refused, with the next tier and the
/// command that runs the tool by it. Exits 1. Under `--json` the envelope carries the same.
fn refuse_vfs_tool(
    json: bool,
    instance_id: &str,
    tool: &str,
    error: &agora_core::game_tools::ToolError,
    next: agora_core::game_tools::CaptureMode,
) -> ! {
    let command = tool_run_command(instance_id, tool, next);
    let offers = vfs_refusal_offers(error);
    if json {
        let out = vfs_tool_envelope(&error.to_string(), next, &command, &[], &offers);
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| error.to_string())
        );
    } else {
        eprintln!("Error: {error}");
        for line in vfs_offer_lines(tool, instance_id, &offers, false) {
            eprintln!("{line}");
        }
        eprintln!("To run {tool} by {} instead:", tool_tier_name(next));
        eprintln!("  {command}");
    }
    std::process::exit(1);
}

/// `auto` on a virtual instance whose virtual file system could not start, with nothing run: says what
/// happened and what the next tier does (the error says it), and for a swap shows its costs. Under
/// `--json` or without a terminal it prints the retry command and exits 1. In a terminal it asks, and
/// `--yes` confirms it, as it does a swap. `Ok(())` means the run goes on from `next`.
#[allow(clippy::too_many_arguments)]
fn offer_vfs_tool_fallback(
    ctx: &agora_core::ctx::Ctx,
    game_def: &agora_game_api::GameDefinition,
    instance_id: &str,
    tool: &str,
    error: &agora_core::game_tools::ToolError,
    next: agora_core::game_tools::CaptureMode,
    json: bool,
    yes: bool,
) -> anyhow::Result<()> {
    let step = vfs_fallback_step(json, yes, std::io::stdin().is_terminal());
    let command = tool_run_command(instance_id, tool, next);
    let offers = vfs_refusal_offers(error);
    // Under `--json` a run that goes on reports its own outcome, which carries the offers (see the caller).
    if json && step == VfsFallbackStep::Run {
        return Ok(());
    }
    let cost_lines = match next {
        agora_core::game_tools::CaptureMode::Swap => {
            let costs = match agora_core::game_tool_copy::swap_costs(ctx, instance_id, game_def) {
                Ok(costs) => costs,
                Err(e) => ini_fail(json, e.to_string()),
            };
            swap_cost_lines(tool, &costs)
        }
        _ => Vec::new(),
    };
    if json {
        let out = vfs_tool_envelope(&error.to_string(), next, &command, &cost_lines, &offers);
        eprintln!("{}", serde_json::to_string_pretty(&out)?);
        std::process::exit(1);
    }
    eprintln!("Error: {error}");
    for line in &cost_lines {
        eprintln!("{line}");
    }
    let costs_shown = next == agora_core::game_tools::CaptureMode::Swap;
    for line in vfs_offer_lines(tool, instance_id, &offers, costs_shown) {
        eprintln!("{line}");
    }
    match step {
        VfsFallbackStep::Run => return Ok(()),
        VfsFallbackStep::Ask => {
            if ask_yes_no(&format!("Try {} now? [y/N]: ", tool_tier_name(next)))? {
                return Ok(());
            }
        }
        VfsFallbackStep::Stop => {}
    }
    eprintln!("To run {tool} by {} instead:", tool_tier_name(next));
    eprintln!("  {command}");
    std::process::exit(1);
}

/// A tool failure: core says what happened, and the CLI adds the command that gets past it.
pub(crate) fn tool_fail(json: bool, error: &agora_core::game_tools::ToolError) -> ! {
    ini_fail(json, tool_failure_message(error))
}

/// What a tool failure says: core's account of what happened, and the CLI's command under it when
/// the tool's folder was left swapped and only a person can put it back.
pub(crate) fn tool_failure_message(error: &agora_core::game_tools::ToolError) -> String {
    let mut message = error.to_string();
    if matches!(error, agora_core::game_tools::ToolError::SwapKept { .. }) {
        message.push('\n');
        message.push_str(crate::cli_way_out::TOOL_SWAP_RESTORE);
    }
    message
}

/// A failure in the `ini` and `saves` commands: the message as JSON or as text, and exit 1.
pub(crate) fn ini_fail(json: bool, message: String) -> ! {
    if json {
        let out = serde_json::json!({
            "status": "error",
            "error": message,
            "exitCode": 1,
        });
        eprintln!("{}", serde_json::to_string_pretty(&out).unwrap_or(message));
    } else {
        eprintln!("Error: {message}");
    }
    std::process::exit(1);
}

/// Ask a yes/no question on the terminal; anything but yes is no.
pub(crate) fn ask_yes_no(prompt: &str) -> anyhow::Result<bool> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(
        input.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        merge_offers, swap_cost_lines, switch_to_links_lines, tool_failure_message,
        tool_run_command, vfs_fallback_step, vfs_next_tier, vfs_offer_lines, vfs_tool_envelope,
        VfsFallbackStep,
    };
    use agora_core::game_tool_copy::{CopyKind, SwapCosts};
    use agora_core::game_tools::{CaptureMode, ToolError, ToolOffer};
    use clap::Parser;

    /// Core says the swap was kept; the CLI adds the command that puts the original folder back.
    /// The desktop shows the same message and offers its Tools tab, so the command is not in it.
    #[test]
    fn a_kept_swap_is_followed_by_the_restore_command() {
        let kept = ToolError::SwapKept {
            message: "the tool was started, but Agora could not record its process (denied)".into(),
        };
        let message = tool_failure_message(&kept);
        assert!(
            message.contains("Agora could not record its process"),
            "{message}"
        );
        assert!(
            message.contains("agora games tools-swap restore"),
            "{message}"
        );
        // Any other tool failure names no command: there is nothing to swap back.
        let plain = tool_failure_message(&ToolError::NoOutput("bodyslide".into()));
        assert!(!plain.contains("agora "), "{plain}");
    }

    #[test]
    fn tool_dpi_scale_flag_accepts_only_the_supported_range() {
        #[derive(Parser)]
        struct Arguments {
            #[command(subcommand)]
            action: super::InstanceToolsCmd,
        }

        let parse = |scale| {
            Arguments::try_parse_from(["agora", "run", "inst-1", "pandora", "--scale", scale])
        };
        for (flag, percent) in [("100", 100), ("150", 150), ("300", 300)] {
            assert!(matches!(
                parse(flag).unwrap().action,
                super::InstanceToolsCmd::Run { scale: Some(actual), .. } if actual == percent
            ));
        }
        assert!(matches!(
            Arguments::try_parse_from(["agora", "run", "inst-1", "pandora"])
                .unwrap()
                .action,
            super::InstanceToolsCmd::Run { scale: None, .. }
        ));
        for flag in ["99", "301", "150.5"] {
            assert!(parse(flag).is_err());
        }
    }

    fn costs(same_volume: bool, kept_copy_exists: bool, steam_running: bool) -> SwapCosts {
        SwapCosts {
            install_dir: std::path::PathBuf::from(r"D:\Games\Skyrim"),
            data_files: 5263,
            data_bytes: 9_663_676_416,
            same_volume,
            copy_kind: if same_volume {
                CopyKind::Kept
            } else {
                CopyKind::PerRun
            },
            copy_folder: std::path::PathBuf::from(r"D:\Bases\deployments\inst\swap"),
            kept_copy_exists,
            copy_files: if kept_copy_exists { 12 } else { 5263 },
            copy_bytes: if kept_copy_exists {
                52_428_800
            } else {
                9_663_676_416
            },
            free_bytes: Some(120_259_084_288),
            steam_running,
        }
    }

    #[test]
    fn the_first_swap_on_one_volume_says_the_copy_is_kept_and_what_it_costs() {
        let lines = swap_cost_lines("nemesis", &costs(true, false, true)).join("\n");
        println!("{lines}");
        assert!(
            lines.contains("Disk space: the copy needs 9.0 GB"),
            "{lines}"
        );
        assert!(lines.contains("The first run copies everything"), "{lines}");
        assert!(lines.contains("real Data folder is renamed"), "{lines}");
        assert!(lines.contains("Steam is running"), "{lines}");
    }

    #[test]
    fn a_later_swap_says_only_what_changed_is_copied() {
        let lines = swap_cost_lines("nemesis", &costs(true, true, false)).join("\n");
        println!("{lines}");
        assert!(lines.contains("copies only what changed: 50 MB"), "{lines}");
        assert!(!lines.contains("Steam is running"), "{lines}");
    }

    #[test]
    fn on_another_volume_every_run_copies_everything_in_and_back() {
        let lines = swap_cost_lines("nemesis", &costs(false, false, false)).join("\n");
        println!("{lines}");
        assert!(lines.contains("every run copies all of Data in"), "{lines}");
        assert!(lines.contains("deleted after the run"), "{lines}");
    }

    #[test]
    fn a_link_retry_names_the_links_capture_and_a_swap_retry_confirms_it() {
        assert_eq!(
            tool_run_command("inst-1", "nemesis", CaptureMode::Links),
            "agora games instance tools run inst-1 nemesis --capture links"
        );
        assert_eq!(
            tool_run_command("inst-1", "nemesis", CaptureMode::Swap),
            "agora games instance tools run inst-1 nemesis --capture swap --yes"
        );
    }

    #[test]
    fn a_vfs_refusal_under_json_carries_the_retry_for_its_tier() {
        let links = vfs_tool_envelope(
            "the VFS could not start.",
            CaptureMode::Links,
            "cmd-links",
            &[],
            &[],
        );
        assert_eq!(links["status"], "error");
        assert_eq!(links["exitCode"], 1);
        assert_eq!(links["nextCapture"], "links");
        assert_eq!(links["retry"], serde_json::json!(["cmd-links"]));

        let costs = vec!["Disk space: 1 GB".to_string()];
        let swap = vfs_tool_envelope(
            "the VFS could not start.",
            CaptureMode::Swap,
            "cmd-swap",
            &costs,
            &[],
        );
        assert_eq!(swap["nextCapture"], "swap");
        assert_eq!(swap["costs"], serde_json::json!(["Disk space: 1 GB"]));
        assert_eq!(swap["retry"], serde_json::json!(["cmd-swap"]));
    }

    #[test]
    fn only_a_refused_vfs_run_names_a_next_tier() {
        let refused = ToolError::VfsUnavailable {
            reason: "agora_vfs.dll was not found".into(),
            next: Some(CaptureMode::Links),
            offers: Vec::new(),
        };
        assert_eq!(vfs_next_tier(&refused), Some(CaptureMode::Links));
        assert_eq!(vfs_next_tier(&ToolError::Other("x".into())), None);
    }

    #[test]
    fn the_step_runs_with_yes_in_json_too_and_stops_otherwise_without_a_terminal() {
        // `--yes` runs the next tier, under `--json` as well.
        assert_eq!(vfs_fallback_step(true, true, false), VfsFallbackStep::Run);
        assert_eq!(vfs_fallback_step(false, true, true), VfsFallbackStep::Run);
        // Without `--yes`, `--json` prints the envelope and stops, as does a run with no terminal.
        assert_eq!(vfs_fallback_step(true, false, true), VfsFallbackStep::Stop);
        assert_eq!(
            vfs_fallback_step(false, false, false),
            VfsFallbackStep::Stop
        );
        // A terminal asks.
        assert_eq!(vfs_fallback_step(false, false, true), VfsFallbackStep::Ask);
    }

    #[test]
    fn an_offer_in_a_refusal_is_printed_and_carried_in_its_json_envelope() {
        let offers = vec![ToolOffer::SwitchToLinks];
        let lines = vfs_offer_lines("nemesis", "inst-1", &offers, false).join("\n");
        assert!(lines.contains("set-deployment inst-1 links"), "{lines}");

        let envelope = vfs_tool_envelope("x", CaptureMode::Links, "cmd", &[], &offers);
        assert_eq!(
            envelope["offers"],
            serde_json::json!([{ "offer": "switch_to_links" }])
        );
    }

    #[test]
    fn merged_offers_keep_the_refusals_first_and_never_repeat() {
        let mut outcome_offers = vec![ToolOffer::SwitchToLinks];
        merge_offers(&mut outcome_offers, vec![ToolOffer::SwitchToLinks]);
        assert_eq!(outcome_offers, vec![ToolOffer::SwitchToLinks]);
    }

    #[test]
    fn switching_to_links_prints_the_exact_command_and_what_it_changes() {
        let lines = switch_to_links_lines("inst-1").join("\n");
        assert!(
            lines.contains("deploys it as linked files for launches and tools"),
            "{lines}"
        );
        assert!(
            lines.contains("the virtual file system is no longer used"),
            "{lines}"
        );
        assert!(
            lines.contains("agora games instance set-deployment inst-1 links"),
            "{lines}"
        );
    }
}
