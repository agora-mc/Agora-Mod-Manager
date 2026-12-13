use clap::Subcommand;

use crate::cli_game_catalog::runtime_finding_lines;
use crate::cli_game_launch::kept_removed_note;
use crate::cli_game_plugins::{finding_hints, print_plugin_sync, sort_hint};
use crate::cli_game_tools::ini_fail;
use crate::cli_way_out;
use crate::{
    cli_game_instance_content, cli_game_launch, cli_game_plugins, cli_game_tools, cli_games_parity,
};

#[derive(Subcommand)]
pub(crate) enum GameInstanceCmd {
    /// Create a game instance from an install.
    Create {
        /// Install ID to create the instance from, or a game id when that game has exactly one
        /// install with a version Agora recognises.
        install_id: String,
        /// Name of the instance (defaults to game name).
        #[arg(long)]
        name: Option<String>,
        /// Optional explicit instance ID.
        #[arg(long)]
        id: Option<String>,
        /// Mode for pinned base: linked (default) or copied.
        #[arg(long, default_value = "linked")]
        mode: String,
        /// Include files excluded by the game definition.
        #[arg(long)]
        include_excluded: bool,
        /// State the game version as X.Y.Z.W.
        #[arg(long, value_name = "X.Y.Z.W")]
        game_version: Option<String>,
        /// Use the stated version even if it disagrees with detection.
        #[arg(long, requires = "game_version")]
        allow_version_mismatch: bool,
    },
    /// List all game instances, Minecraft included.
    List,
    /// Make an instance the game's default, so `agora games wrap` picks it when Steam starts the
    /// game without a pending launch.
    Default {
        /// Instance ID to make the default for its game.
        instance_id: String,
    },
    /// Launch a game instance.
    Launch {
        /// Instance ID to launch.
        instance_id: String,
        /// Wait for the game process to exit.
        #[arg(long)]
        wait: bool,
        /// Launch even if the base fails verification.
        #[arg(long)]
        launch_anyway: bool,
        /// Start even though another instance of the same game is running. Two copies share the
        /// game's saves and settings, so one may overwrite the other's.
        #[arg(long)]
        alongside: bool,
        /// Run this launch from one deployment: virtual, links, copies, or auto (the
        /// instance's own choice). A mode you name never falls back to another.
        #[arg(long)]
        deployment: Option<String>,
        /// Start the game's own executable, not a framework loader such as SKSE's.
        #[arg(long)]
        plain: bool,
        /// If the virtual file system cannot start, run from the next fallback (linked files)
        /// without asking.
        #[arg(long)]
        fall_back: bool,
        /// Launch without running tools the game says should run first, even when their output is
        /// missing or stale.
        #[arg(long)]
        skip_before_launch: bool,
        /// Leave alone, and name, every file below a folder inside the instance or its deployed
        /// farm that points somewhere else, instead of refusing the deploy this launch makes. The
        /// folder and what it points at are never touched.
        #[arg(long)]
        skip_redirected: bool,
        /// On Linux, arm the instance for two minutes and start the game in your Wine or Proton launcher.
        #[arg(long)]
        via_launcher: bool,
        /// On Linux, start through Steam without deploying the instance's mods or loader.
        #[arg(long)]
        without_mods: bool,
    },
    /// Choose how an instance's game folder is deployed and run: virtual (under the virtual file
    /// system), links, copies, or auto (let Agora pick, and say if it uses a simpler mode).
    #[command(name = "set-deployment")]
    SetDeployment {
        /// Instance ID.
        instance_id: String,
        /// virtual, links, copies or auto.
        mode: String,
    },
    /// Delete a game instance.
    Delete {
        /// Instance ID to delete.
        instance_id: String,
        /// Delete even when the instance's base record cannot be read. The instance folder goes;
        /// a deployed game folder Agora cannot prove is the instance's is left in place, and named.
        #[arg(long)]
        force: bool,
    },
    /// Manage content layers in a game instance.
    Content {
        #[command(subcommand)]
        action: cli_game_instance_content::InstanceContentCmd,
    },
    /// Deploy content and base files to the game instance runtime folder.
    Deploy {
        /// Instance ID to deploy.
        instance_id: String,
        /// Copy all files instead of hardlinking (same as `--deployment copies`).
        #[arg(long, conflicts_with = "deployment")]
        copies: bool,
        /// Deploy as virtual, links or copies. Without it the instance's own choice applies,
        /// else the mode a launch would use.
        #[arg(long)]
        deployment: Option<String>,
        /// Leave alone, and name, every file below a folder inside the instance or its deployed
        /// farm that points somewhere else, instead of refusing the deploy. The folder and what it
        /// points at are never touched.
        #[arg(long)]
        skip_redirected: bool,
    },
    /// Undeploy content, harvest writes back to writable layer, and remove game folder.
    Undeploy {
        /// Instance ID to undeploy.
        instance_id: String,
        /// Leave alone, and name, every file below a folder inside the instance or its deployed
        /// farm that points somewhere else, instead of refusing the undeploy. The folder and what
        /// it points at are never touched.
        #[arg(long)]
        skip_redirected: bool,
    },
    /// Check the framework files against the game version, the plugin load order and the game's
    /// declared INI settings, without launching. Exits 1 when a framework was built for another
    /// version or the load order would stop the game: the same checks a launch makes. An INI
    /// setting is only a warning.
    Check {
        /// Instance ID to check.
        instance_id: String,
    },
    /// Read and change the game's INI files as the instance keeps them. With no file, lists the
    /// files; with a file, lists its keys; with a section and key, gets the value; with a value,
    /// sets it; with --unset, removes the key.
    Ini {
        /// Instance ID.
        instance_id: String,
        /// The game's file, as the instance names it, e.g. user/Skyrim.ini, or a bare file name
        /// when exactly one of the instance's files has it.
        file: Option<String>,
        /// The section, e.g. General.
        section: Option<String>,
        /// The key, e.g. SLocalSavePath.
        key: Option<String>,
        /// The value to set.
        value: Option<String>,
        /// Remove the key instead of getting or setting it.
        #[arg(long)]
        unset: bool,
    },
    /// Show or change whether the instance's saves are the game's shared folder or its own. With no
    /// choice, shows it. Switching never moves a save file.
    Saves {
        /// Instance ID.
        instance_id: String,
        /// own or shared. Omit to show the current choice.
        choice: Option<String>,
    },
    /// Show or change which plugins an instance's plugin list activates.
    #[command(args_conflicts_with_subcommands = true)]
    Plugins {
        /// Instance whose plugin list to show.
        instance_id: Option<String>,
        #[command(subcommand)]
        action: Option<cli_game_plugins::InstancePluginsCmd>,
    },
    /// Run the tools a game declares (such as Nemesis) and manage the output they write into an
    /// instance, kept as a generated layer (MASTER_SPEC §26.9).
    Tools {
        #[command(subcommand)]
        action: cli_game_tools::InstanceToolsCmd,
    },
    /// Give an instance a new name. Its ID and folder stay the same.
    Rename {
        /// Instance ID.
        instance_id: String,
        /// The new name.
        name: String,
    },
    /// Make a new instance with the same mods, plugin order, INI files and settings.
    Clone {
        /// Instance ID to copy.
        instance_id: String,
        /// Name of the new instance.
        name: String,
        /// Copy the saves too. Without it the new instance starts with no saves of its own.
        #[arg(long)]
        copy_saves: bool,
    },
    /// Close the game Agora started for an instance, and end its session as usual.
    Stop {
        /// Instance ID.
        instance_id: String,
    },
    /// List a game's instances in Recently deleted, newest first.
    Deleted {
        /// Game ID, e.g. skyrim-se.
        game: String,
    },
    /// Bring a deleted instance back from Recently deleted.
    Restore {
        /// Entry ID, from `games instance deleted`.
        entry_id: String,
        /// Restore it under this new name, e.g. when its old ID is taken again.
        #[arg(long)]
        name: Option<String>,
    },
    /// Send a deleted instance, or all of a game's deleted instances, to the OS trash now. Agora
    /// cannot restore them after this.
    Purge {
        /// Game ID, e.g. skyrim-se.
        game: String,
        /// Entry ID, from `games instance deleted`. Without it, every deleted instance of the game.
        entry_id: Option<String>,
        /// Skip the confirmation prompt. Needed when there is no terminal to ask in.
        #[arg(long)]
        yes: bool,
    },
    /// Back up an instance's saves, list the backups, or put one back.
    SaveBackup {
        #[command(subcommand)]
        action: cli_games_parity::SaveBackupCmd,
    },
    /// Read and change the INI files the instance's mods ship, as your own copy.
    ModIni {
        #[command(subcommand)]
        action: cli_games_parity::ModIniCmd,
    },
    /// Programs you add to an instance yourself, run like a game's tools.
    UserTools {
        #[command(subcommand)]
        action: cli_games_parity::UserToolsCmd,
    },
}

pub(crate) fn run_game_instance_command(
    ctx: &agora_core::ctx::Ctx,
    action: GameInstanceCmd,
    json: bool,
    while_running: bool,
) -> anyhow::Result<()> {
    match action {
        GameInstanceCmd::Default { instance_id } => {
            match agora_core::game_wrap::set_default_instance(ctx, &instance_id) {
                Ok(()) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "default",
                            "instance_id": instance_id,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!(
                        "Instance '{instance_id}' is now the default for its game; `agora games wrap` picks it when Steam starts the game."
                    );
                    }
                }
                Err(e) => {
                    if json {
                        let out = serde_json::json!({
                            "error": e.to_string(),
                            "exitCode": 1,
                        });
                        eprintln!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!("Error: {e}");
                    }
                    std::process::exit(1);
                }
            }
        }
        GameInstanceCmd::Create {
            install_id,
            name,
            id,
            mode,
            include_excluded,
            game_version,
            allow_version_mismatch,
        } => {
            let inventory = agora_core::game_registry::installed_games(ctx);
            let install = match resolve_install(&inventory, &install_id) {
                Ok(install) => install,
                Err(message) => {
                    if json {
                        let out = serde_json::json!({
                            "error": message,
                            "exitCode": 1,
                        });
                        eprintln!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!("Error: {message}");
                    }
                    std::process::exit(1);
                }
            };
            let game_def = ctx
                .games
                .game(&install.game)
                .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", install.game))?;
            let base_mode: agora_game_api::BaseMode =
                mode.parse().map_err(|e| anyhow::anyhow!("{e}"))?;
            let player_install = game_version
                .as_deref()
                .map(|version| install.with_player_version(version, allow_version_mismatch))
                .transpose()
                .map_err(|error| match error {
                    agora_core::game_registry::PlayerVersionError::Mismatch { .. } => {
                        anyhow::anyhow!(
                            "{error}. Repeat with --allow-version-mismatch to use your version."
                        )
                    }
                    _ => error.into(),
                })?;
            let install = player_install.as_ref().unwrap_or(install);

            let start = std::time::Instant::now();
            let options = agora_core::game_base::BuildOptions { include_excluded };
            let record = match agora_core::game_instance::create_with_options(
                ctx,
                install,
                game_def,
                name.as_deref().unwrap_or(""),
                id,
                base_mode,
                options,
                &|p: agora_core::game_base::BuildProgress| {
                    use std::sync::atomic::{AtomicU64, Ordering};
                    static LAST_MS: AtomicU64 = AtomicU64::new(0);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let last = LAST_MS.load(Ordering::Relaxed);
                    if (now.saturating_sub(last) >= 1000 || p.files_done == p.files_total)
                        && LAST_MS
                            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                            .is_ok()
                        && !json
                    {
                        eprintln!(
                            "  hashing: {}/{} files, {:.1}/{:.1} GB",
                            p.files_done,
                            p.files_total,
                            p.bytes_hashed as f64 / 1e9,
                            p.bytes_total as f64 / 1e9
                        );
                    }
                },
            ) {
                Ok(rec) => rec,
                Err(e) => {
                    let message = match e {
                        agora_core::game_instance::InstanceError::RuntimeUnidentified(_) => {
                            format!("{e}. Pass --game-version if you know it.")
                        }
                        _ => e.to_string(),
                    };
                    if json {
                        let out = serde_json::json!({
                            "status": "error",
                            "error": message,
                            "exitCode": 1,
                        });
                        eprintln!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!("Error creating instance: {message}");
                    }
                    std::process::exit(1);
                }
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&record)?);
            } else {
                println!(
                    "Created instance '{}' for game '{}'.",
                    record.instance_id, record.game
                );
                match &record.base {
                    agora_game_api::BaseReference::Pinned { id, .. } => {
                        println!("Pinned base: {id}");
                    }
                    agora_game_api::BaseReference::Unpinned { reason, .. } => {
                        println!("unpinned: {reason}");
                    }
                }
                if let Some(agora_core::game_base::BuildOutcome::Built {
                    manifest,
                    linked_bytes,
                    copied_bytes,
                }) = &record.build_outcome
                {
                    let linked_gb = (*linked_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
                    let copied_mb = (*copied_bytes as f64) / (1024.0 * 1024.0);
                    let secs = start.elapsed().as_secs_f64();
                    println!(
                    "Built pinned base '{}' ({}) in {:.1}s: {} files, {:.2} GB linked, {:.1} MB copied",
                    manifest.base_id,
                    manifest.mode,
                    secs,
                    manifest.files.len(),
                    linked_gb,
                    copied_mb
                );
                }
            }
        }
        GameInstanceCmd::List => {
            let (instances, warnings) = agora_core::game_instance::list_all(ctx);
            for warning in &warnings {
                eprintln!("Warning: {warning}");
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "instances": instances,
                        "warnings": warnings,
                    }))?
                );
            } else if instances.is_empty() && warnings.is_empty() {
                println!("No instances found.");
            } else {
                for inst in &instances {
                    let pinned_str = match inst.pinned {
                        Some(true) => "pinned",
                        Some(false) => "unpinned",
                        None => "-",
                    };
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        inst.instance_id, inst.game, inst.name, inst.runtime, pinned_str
                    );
                }
            }
        }
        GameInstanceCmd::SetDeployment { instance_id, mode } => {
            let chosen = match parse_deployment_arg(&mode) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            };
            match agora_core::game_deploy::set_deployment_while_running(
                ctx,
                &instance_id,
                chosen,
                while_running,
            ) {
                Ok(()) => {
                    let shown = chosen.map(|m| m.as_str()).unwrap_or("auto");
                    if json {
                        let out = serde_json::json!({
                            "status": "ok",
                            "instance_id": instance_id,
                            "deployment": shown,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else if chosen.is_some() {
                        println!(
                        "Instance '{instance_id}' will always deploy and run as '{shown}'; Agora will not fall back to another mode."
                    );
                    } else {
                        println!(
                        "Instance '{instance_id}' will use the game's default; Agora will say if it falls back."
                    );
                    }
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
            }
        }
        GameInstanceCmd::Launch {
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
        } => cli_game_launch::run_instance_launch_command(
            ctx,
            cli_game_launch::InstanceLaunchArgs {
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
            },
            json,
        )?,
        GameInstanceCmd::Delete { instance_id, force } => {
            let options = agora_core::game_instance::DeleteOptions {
                force_unreadable_base: force,
                recoverable: true,
            };
            match agora_core::game_instance::delete_with_options(ctx, &instance_id, options) {
                Ok(outcome) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "deleted",
                            "instance_id": instance_id,
                            "orphaned_base": outcome.orphaned_base,
                            "left_in_place": outcome.left_in_place,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Instance '{instance_id}' deleted.");
                        if let Some(base_id) = outcome.orphaned_base {
                            println!("Base '{base_id}' is no longer used by any instance; run 'agora games base remove {base_id}' to remove it.");
                        }
                        if let Some(folder) = outcome.left_in_place {
                            println!(
                                "A deployed game folder Agora could not check was left at: {}",
                                folder.display()
                            );
                        }
                    }
                }
                Err(agora_core::game_instance::InstanceError::MinecraftInstance(_)) => {
                    if json {
                        let out = serde_json::json!({
                            "error": format!("Instance '{instance_id}' is a Minecraft instance; use 'agora instance delete {instance_id}' instead."),
                            "exitCode": 1,
                        });
                        eprintln!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!("Error: Instance '{instance_id}' is a Minecraft instance; use 'agora instance delete {instance_id}' instead.");
                    }
                    std::process::exit(1);
                }
                Err(agora_core::game_instance::InstanceError::NotFound(_)) => {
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
                Err(e) => {
                    if json {
                        let out = serde_json::json!({
                            "error": format!("{e}"),
                            "exitCode": 1,
                        });
                        eprintln!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!("Error: {e}");
                    }
                    std::process::exit(1);
                }
            }
        }
        GameInstanceCmd::Content { action } => {
            cli_game_instance_content::run_instance_content_command(
                ctx,
                action,
                json,
                while_running,
            )?
        }
        GameInstanceCmd::Deploy {
            instance_id,
            copies,
            deployment,
            skip_redirected,
        } => {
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

            let requested = if copies {
                Some(agora_core::game_deploy::DeployMode::Copies)
            } else {
                match deployment.as_deref().map(parse_deployment_arg) {
                    None | Some(Ok(None)) => None,
                    Some(Ok(mode)) => mode,
                    Some(Err(e)) => {
                        eprintln!("Error: {e}");
                        std::process::exit(1);
                    }
                }
            };
            let mode = match agora_core::game_instance::deploy_mode_for(
                ctx,
                &instance_id,
                game_def,
                requested,
                &agora_core::game_launch::SystemLauncher,
            ) {
                Ok(m) => m,
                Err(e) => {
                    if json {
                        let out = serde_json::json!({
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

            if let Err(e) = agora_core::instance_runtime::ensure_game_not_running(
                ctx,
                &instance_id,
                "redeploying it",
            ) {
                if json {
                    let out = serde_json::json!({
                        "error": e,
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!("Error: {e}");
                }
                std::process::exit(1);
            }

            if !json {
                println!("Deploying as '{mode}'.");
            }
            match agora_core::game_deploy::deploy_while_running(
                ctx,
                &instance_id,
                game_def,
                mode,
                while_running,
                redirected_folders(skip_redirected),
            ) {
                Ok(agora_core::game_deploy::DeployOutcome::UpToDate { plugins, note }) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "up_to_date",
                            "instance_id": instance_id,
                            "plugins": plugins,
                            "note": note,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Deployment for instance '{instance_id}' is up to date.");
                        if let Some(note) = &note {
                            println!("{note}");
                        }
                        if let Some(report) = &plugins {
                            print_plugin_sync(report);
                        }
                    }
                }
                Ok(agora_core::game_deploy::DeployOutcome::Built {
                    linked,
                    copied,
                    copied_bytes,
                    config_copied,
                    kept,
                    removed,
                    harvest,
                    plugins,
                    skipped_farm_entries,
                    note,
                }) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "built",
                            "instance_id": instance_id,
                            "linked": linked,
                            "copied": copied,
                            "copied_bytes": copied_bytes,
                            "config_copied": config_copied,
                            "kept": kept,
                            "removed": removed,
                            "harvest": harvest,
                            "skipped_farm_entries": skipped_farm_entries,
                            "plugins": plugins,
                            "note": note,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!(
                        "Deployed instance '{instance_id}': {linked} linked, {copied} copied ({copied_bytes} bytes){}.",
                        kept_removed_note(kept, removed)
                    );
                        if config_copied > 0 {
                            println!(
                            "{config_copied} small config files copied so the game can write them."
                        );
                        }
                        if let Some(h) = harvest {
                            if !h.is_empty() {
                                println!(
                                "Harvested previous deployment: {} copied to writable, {} base files changed, {} whiteouts added, {} writable files removed.",
                                h.copied_to_writable.len(),
                                h.base_files_changed.len(),
                                h.whiteouts_added.len(),
                                h.writable_files_removed.len()
                            );
                                for b in &h.base_files_changed {
                                    println!(
                                        "  base file changed: {} (linked to store: {})",
                                        b.path, b.linked_to_store
                                    );
                                }
                            }
                            print_skipped_redirected(&h);
                        }
                        if let Some(report) = &plugins {
                            print_plugin_sync(report);
                        }
                        for entry in &skipped_farm_entries {
                            println!(
                                "Left alone: {entry} in the deployment folder points somewhere else."
                            );
                        }
                    }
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
                        // Core says what happened; the command that rebuilds a missing layer is here.
                        if let Some(line) = cli_way_out::deploy_missing_output(&instance_id, &e) {
                            eprintln!("{line}");
                        }
                    }
                    std::process::exit(1);
                }
            }
        }
        GameInstanceCmd::Undeploy {
            instance_id,
            skip_redirected,
        } => {
            match agora_core::game_deploy::undeploy_while_running(
                ctx,
                &instance_id,
                while_running,
                redirected_folders(skip_redirected),
            ) {
                Ok(harvest) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "undeployed",
                            "instance_id": instance_id,
                            "harvest": harvest,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!(
                        "Undeployed instance '{instance_id}': {} copied to writable, {} base files changed, {} whiteouts added, {} writable files removed.",
                        harvest.copied_to_writable.len(),
                        harvest.base_files_changed.len(),
                        harvest.whiteouts_added.len(),
                        harvest.writable_files_removed.len()
                    );
                        if !harvest.base_files_changed.is_empty() {
                            println!("Warning: base files were changed:");
                            for b in &harvest.base_files_changed {
                                println!("  {} (linked to store: {})", b.path, b.linked_to_store);
                            }
                        }
                        print_skipped_redirected(&harvest);
                    }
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
            }
        }
        GameInstanceCmd::Check { instance_id } => {
            let fail = |message: String| -> ! {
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
            };
            let record = match agora_core::game_instance::get(ctx, &instance_id)? {
                Some(r) => r,
                None => fail(format!("Instance '{instance_id}' not found.")),
            };
            let game_def = ctx
                .games
                .game(&record.game)
                .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", record.game))?;
            let pinned = matches!(record.base, agora_game_api::BaseReference::Pinned { .. });
            // The framework files, the plugin load order and the tool outputs: the same
            // checks the instance Overview runs (`launch_checks`). An unpinned instance has
            // none, and a pinned one's load order is checked because its list is synced at
            // launch.
            let agora_core::game_instance::LaunchChecks {
                runtime: findings,
                load_order,
                outputs: generated,
                requirements,
                diagnostics,
                passed: _,
            } = match agora_core::game_instance::launch_checks(ctx, &record, game_def) {
                Ok(checks) => checks,
                Err(e) => fail(format!("{e}")),
            };
            // Only a framework built for another version, or a load order that would stop
            // the game, fails the check. A rule that cannot be checked is listed, as a
            // warning, and so are an unreadable header and a plugin listed twice.
            let framework_refuses = findings
                .iter()
                .any(agora_game_api::RuntimeFileFinding::refuses_launch);
            let order_refuses = load_order
                .iter()
                .any(agora_core::game_load_order::Finding::refuses_launch);
            // The deployed-path check refuses a launch the same way, and the page says so.
            let path_refuses = diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == agora_core::deployed_paths::DIAGNOSTIC_CODE);
            let refuses = framework_refuses || order_refuses || path_refuses;
            // Tool output that is stale or unknown is a warning, never a refusal (§26.9).
            let status = if refuses {
                "findings"
            } else if findings.is_empty()
                && load_order.is_empty()
                && generated.is_empty()
                && requirements.is_empty()
                && diagnostics.is_empty()
            {
                "ok"
            } else {
                "warnings"
            };
            if json {
                let out = serde_json::json!({
                    "status": status,
                    "instance_id": instance_id,
                    "checked": pinned,
                    "findings": findings,
                    "load_order_findings": load_order,
                    "generated_findings": generated,
                    "requirement_findings": requirements,
                    "diagnostics": diagnostics,
                    "exitCode": if refuses { 1 } else { 0 },
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else if !pinned {
                println!(
                "Instance '{instance_id}' runs from its install folder, which has no framework check."
            );
            } else {
                if findings.is_empty() && requirements.is_empty() {
                    println!("No framework problems found in instance '{instance_id}'.");
                } else {
                    println!(
                        "Instance '{instance_id}' has {} framework problem(s):",
                        findings.len() + requirements.len()
                    );
                    for line in runtime_finding_lines(&findings) {
                        println!("{line}");
                    }
                    for finding in &requirements {
                        println!("- {}", finding.summary());
                    }
                }
                if !game_def.load_orders.is_empty() {
                    if load_order.is_empty() {
                        println!("No load order problems found in instance '{instance_id}'.");
                    } else {
                        println!(
                            "Instance '{instance_id}' has {} load order finding(s):",
                            load_order.len()
                        );
                        for finding in &load_order {
                            println!("- {}", finding.message());
                        }
                        if let Some(hint) = sort_hint(&instance_id, &load_order) {
                            println!("{hint}");
                        }
                        for hint in finding_hints(&instance_id, &load_order) {
                            println!("{hint}");
                        }
                    }
                }
                for finding in &generated {
                    println!("- {}", finding.message);
                }
                // A tool's output that is out of date or was imported names the command that
                // rebuilds it: core's finding says what is wrong, the CLI says how to fix it.
                for finding in &generated {
                    if finding.status != agora_core::game_tools::OutputStatus::Conflict {
                        println!(
                            "{}",
                            cli_way_out::rebuild_tool_output(&instance_id, &finding.tool)
                        );
                    }
                }
            }
            if !json {
                for line in diagnostic_lines(&diagnostics) {
                    println!("{line}");
                }
            }
            if refuses {
                std::process::exit(1);
            }
        }
        GameInstanceCmd::Ini {
            instance_id,
            file,
            section,
            key,
            value,
            unset,
        } => {
            let record = match agora_core::game_instance::get(ctx, &instance_id)? {
                Some(r) => r,
                None => {
                    ini_fail(json, format!("Instance '{instance_id}' not found."));
                }
            };
            let game_def = ctx
                .games
                .game(&record.game)
                .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", record.game))?;
            ini_command(
                ctx,
                json,
                &instance_id,
                game_def,
                IniRequest {
                    file,
                    section,
                    key,
                    value,
                    unset,
                },
                while_running,
            )?;
        }
        GameInstanceCmd::Tools { action } => {
            cli_game_tools::instance_tools_command(ctx, json, action, while_running)?
        }
        GameInstanceCmd::Rename { instance_id, name } => {
            cli_games_parity::rename(ctx, json, &instance_id, &name)?
        }
        GameInstanceCmd::Clone {
            instance_id,
            name,
            copy_saves,
        } => cli_games_parity::clone(ctx, json, &instance_id, &name, copy_saves)?,
        GameInstanceCmd::Stop { instance_id } => cli_games_parity::stop(ctx, json, &instance_id)?,
        GameInstanceCmd::Deleted { game } => cli_games_parity::deleted(ctx, json, &game)?,
        GameInstanceCmd::Restore { entry_id, name } => {
            cli_games_parity::restore(ctx, json, &entry_id, name.as_deref())?
        }
        GameInstanceCmd::Purge {
            game,
            entry_id,
            yes,
        } => cli_games_parity::purge(ctx, json, &game, entry_id.as_deref(), yes)?,
        GameInstanceCmd::SaveBackup { action } => {
            cli_games_parity::save_backup_command(ctx, json, action)?
        }
        GameInstanceCmd::ModIni { action } => cli_games_parity::mod_ini_command(ctx, json, action)?,
        GameInstanceCmd::UserTools { action } => {
            cli_games_parity::user_tools_command(ctx, json, action)?
        }
        GameInstanceCmd::Saves {
            instance_id,
            choice,
        } => {
            let record = match agora_core::game_instance::get(ctx, &instance_id)? {
                Some(r) => r,
                None => {
                    ini_fail(json, format!("Instance '{instance_id}' not found."));
                }
            };
            let game_def = ctx
                .games
                .game(&record.game)
                .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", record.game))?;
            saves_command(ctx, json, &instance_id, game_def, choice.as_deref())?;
        }
        GameInstanceCmd::Plugins {
            instance_id: None,
            action: Some(order),
        } if order.is_load_order_command() => {
            cli_game_plugins::plugins_load_order_command(ctx, json, order, while_running)?;
        }
        GameInstanceCmd::Plugins {
            instance_id,
            action,
        } => cli_game_plugins::run_plugins_command(ctx, json, instance_id, action, while_running)?,
    }
    Ok(())
}

/// The arguments of `games instance ini`, after the instance.
struct IniRequest {
    file: Option<String>,
    section: Option<String>,
    key: Option<String>,
    value: Option<String>,
    unset: bool,
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

/// `games instance ini`: list the game's files for an instance, list a file's keys, get, set or
/// remove one key. Reads never create the instance's copy; a change does, from the game's file.
fn ini_command(
    ctx: &agora_core::ctx::Ctx,
    json: bool,
    instance_id: &str,
    game_def: &agora_game_api::GameDefinition,
    request: IniRequest,
    while_running: bool,
) -> anyhow::Result<()> {
    use agora_core::game_ini;

    let IniRequest {
        file,
        section,
        key,
        value,
        unset,
    } = request;
    let fail = |message: String| -> ! { ini_fail(json, message) };
    let usage =
        "usage: agora games instance ini <instance> <file> [<section> [<key> [<value>]]] [--unset]";

    let Some(file) = file else {
        if section.is_some() || key.is_some() || value.is_some() || unset {
            fail(format!("name a file. {usage}"));
        }
        let files = match game_ini::list_files(ctx, instance_id, game_def) {
            Ok(files) => files,
            Err(e) => fail(e.to_string()),
        };
        if json {
            println!("{}", serde_json::to_string_pretty(&files)?);
        } else if files.is_empty() {
            println!("The game keeps no per-user files for this instance's store.");
        } else {
            for f in &files {
                println!(
                    "{}  copy: {}  game file: {} ({})",
                    f.instance_path,
                    yes_no(f.copy_exists),
                    f.game_file.display(),
                    if f.game_file_exists {
                        "exists"
                    } else {
                        "missing"
                    }
                );
            }
        }
        return Ok(());
    };

    let read = match game_ini::read(ctx, instance_id, game_def, &file) {
        Ok(read) => read,
        Err(e) => fail(e.to_string()),
    };

    let Some(section) = section else {
        if key.is_some() || value.is_some() || unset {
            fail(format!("name a section. {usage}"));
        }
        let entries = read.document.entries();
        print_ini_entries(json, &read.instance_path, read.source, &entries)?;
        return Ok(());
    };

    let Some(key) = key else {
        if value.is_some() || unset {
            fail(format!("name a key. {usage}"));
        }
        let entries: Vec<_> = read
            .document
            .entries()
            .into_iter()
            .filter(|e| e.section.eq_ignore_ascii_case(&section))
            .collect();
        print_ini_entries(json, &read.instance_path, read.source, &entries)?;
        return Ok(());
    };

    if unset {
        if value.is_some() {
            fail("--unset takes no value".to_string());
        }
        let changed = match game_ini::unset_value_while_running(
            ctx,
            instance_id,
            game_def,
            &file,
            &section,
            &key,
            while_running,
        ) {
            Ok(changed) => changed,
            Err(e) => fail(e.to_string()),
        };
        if json {
            let out = serde_json::json!({
                "status": "ok",
                "instance_id": instance_id,
                "file": file,
                "section": section,
                "key": key,
                "changed": changed,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else if changed {
            println!("Removed '{key}' from [{section}] in {file} for instance '{instance_id}'.");
        } else {
            println!("'{key}' was not set in [{section}] of {file}; nothing changed.");
        }
        return Ok(());
    }

    let Some(value) = value else {
        // A read: the value alone on stdout for a script, or a JSON object.
        let found = read.document.get(&section, &key);
        if json {
            let out = serde_json::json!({
                "file": read.instance_path,
                "section": section,
                "key": key,
                "value": found,
                "source": read.source,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else if let Some(found) = &found {
            println!("{found}");
        } else {
            eprintln!("'{key}' is not set in [{section}] of {file}.");
        }
        if found.is_none() {
            std::process::exit(1);
        }
        return Ok(());
    };

    let changed = match game_ini::set_value_while_running(
        ctx,
        instance_id,
        game_def,
        &file,
        &section,
        &key,
        &value,
        while_running,
    ) {
        Ok(changed) => changed,
        Err(e) => fail(e.to_string()),
    };
    if json {
        let out = serde_json::json!({
            "status": "ok",
            "instance_id": instance_id,
            "file": file,
            "section": section,
            "key": key,
            "value": value,
            "changed": changed,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else if changed {
        println!("Set '{key}' in [{section}] of {file} for instance '{instance_id}'.");
    } else {
        println!("'{key}' in [{section}] of {file} already has that value; nothing changed.");
    }
    Ok(())
}

fn print_ini_entries(
    json: bool,
    file: &str,
    source: agora_core::game_ini::IniSource,
    entries: &[agora_core::game_ini::IniEntry],
) -> anyhow::Result<()> {
    if json {
        let out = serde_json::json!({
            "file": file,
            "source": source,
            "entries": entries,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    let origin = match source {
        agora_core::game_ini::IniSource::Copy => "the instance's copy",
        agora_core::game_ini::IniSource::GameFile => {
            "the game's file (the instance has no copy yet)"
        }
        agora_core::game_ini::IniSource::Nothing => "nothing: the file does not exist yet",
    };
    println!("{file}, from {origin}:");
    for e in entries {
        println!("[{}] {} = {}", e.section, e.key, e.value);
    }
    Ok(())
}

/// One folder's saves, for a line of text: the count and the newest save's time.
fn folder_summary(folder: &agora_core::game_saves::SaveFolder) -> String {
    if !folder.exists {
        return "the folder does not exist yet".to_string();
    }
    match (&folder.newest, folder.saves) {
        (_, None) => "could not tell how many saves it holds".to_string(),
        (_, Some(0)) => "no saves".to_string(),
        (Some(newest), Some(n)) => {
            format!("{n} save{}, newest {newest}", if n == 1 { "" } else { "s" })
        }
        (None, Some(n)) => format!("{n} save{}", if n == 1 { "" } else { "s" }),
    }
}

/// `games instance saves`: show the instance's save choice, or make it `own` or `shared`.
fn saves_command(
    ctx: &agora_core::ctx::Ctx,
    json: bool,
    instance_id: &str,
    game_def: &agora_game_api::GameDefinition,
    choice: Option<&str>,
) -> anyhow::Result<()> {
    use agora_core::game_instance::SavesChoice;
    use agora_core::game_saves::{self, SettingChange};

    let fail = |message: String| -> ! { ini_fail(json, message) };
    let wanted = match choice {
        None => None,
        Some("own") => Some(SavesChoice::Own),
        Some("shared") => Some(SavesChoice::Shared),
        Some(other) => fail(format!("'{other}' is not a save choice: use own or shared")),
    };

    let Some(wanted) = wanted else {
        let status = match game_saves::status(ctx, instance_id, game_def) {
            Ok(status) => status,
            Err(e) => fail(e.to_string()),
        };
        if json {
            println!("{}", serde_json::to_string_pretty(&status)?);
            return Ok(());
        }
        let kept = match status.choice {
            SavesChoice::Shared => "the game's shared save folder",
            SavesChoice::Own => "saves of its own",
        };
        println!("Instance '{instance_id}' keeps {kept}.");
        println!(
            "In use: {} ({}).",
            status.in_use.path.display(),
            folder_summary(&status.in_use)
        );
        if let Some(other) = &status.other {
            println!(
                "Other folder: {} ({}). Switching never moves saves.",
                other.path.display(),
                folder_summary(other)
            );
        }
        if !status.setting_file.is_empty() {
            let set_to = status.setting_value.as_deref().unwrap_or("not set");
            println!(
                "The game's setting {} {} is {set_to} (from {}).",
                status.setting_file,
                status.setting,
                match status.setting_source {
                    agora_core::game_ini::IniSource::Copy => "the instance's copy",
                    agora_core::game_ini::IniSource::GameFile => "the game's file",
                    agora_core::game_ini::IniSource::Nothing => "no file yet",
                }
            );
        }
        return Ok(());
    };

    let change = match game_saves::set_choice(ctx, instance_id, game_def, wanted) {
        Ok(change) => change,
        Err(e) => fail(e.to_string()),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&change)?);
        return Ok(());
    }
    if change.previous == change.choice {
        println!(
            "Instance '{instance_id}' already keeps {} saves.",
            change.choice.as_str()
        );
    } else {
        println!(
            "Instance '{instance_id}' now keeps {} saves.",
            change.choice.as_str()
        );
    }
    match &change.setting {
        SettingChange::NoSetting => {}
        SettingChange::Set { value } => {
            println!("The game's save setting now names {value}.");
        }
        SettingChange::Unchanged => {
            println!("The game's save setting already named that folder.");
        }
        SettingChange::Restored { value } => {
            println!("The game's save setting is back to {value}, as it was before.");
        }
        SettingChange::Removed => {
            println!("The game's save setting was removed; it was not set before.");
        }
        SettingChange::LeftAlone { now } => {
            let now = now.as_deref().unwrap_or("nothing");
            println!(
                "The game's save setting no longer holds the value Agora set (it holds {now}), so it was left as it is. Check it by hand."
            );
        }
        SettingChange::NothingRecorded => {
            println!(
                "Nothing was recorded for this instance, so the game's save setting was left as it is."
            );
        }
    }
    println!(
        "Save folder in use: {} ({}).",
        change.in_use.path.display(),
        folder_summary(&change.in_use)
    );
    if let Some(other) = &change.other {
        println!(
            "The saves in {} ({}) stay where they are; nothing was moved, copied or deleted.",
            other.path.display(),
            folder_summary(other)
        );
    }
    Ok(())
}

/// Print base problems one per line, and say plainly when any of them is on a
/// file hardlinked to the store install: that change happened there too.
/// The owner's answer to a folder inside the instance or its farm that points somewhere else:
/// `--skip-redirected` leaves every file below it alone and names them instead of refusing.
pub(crate) fn redirected_folders(
    skip_redirected: bool,
) -> agora_core::game_deploy::RedirectedFolders {
    if skip_redirected {
        agora_core::game_deploy::RedirectedFolders::Skip
    } else {
        agora_core::game_deploy::RedirectedFolders::Refuse
    }
}

/// Say what a harvest left alone because a folder pointed somewhere else, one path per line.
pub(crate) fn print_skipped_redirected(harvest: &agora_core::game_deploy::HarvestReport) {
    for path in &harvest.skipped_redirected {
        println!("Left alone: {path} (a folder on the way to it points somewhere else).");
    }
    for entry in &harvest.skipped_farm_entries {
        println!("Left alone: {entry} in the deployment folder points somewhere else.");
    }
}
/// Parse a deployment mode name: `virtual`, `links`, `copies`, or `auto` (no choice).
pub(crate) fn parse_deployment_arg(
    s: &str,
) -> Result<Option<agora_core::game_deploy::DeployMode>, String> {
    if s.trim().eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    agora_core::game_deploy::DeployMode::parse(s)
        .map(Some)
        .ok_or_else(|| format!("unknown deployment '{s}': use virtual, links, copies or auto"))
}

/// One line per game-package diagnostic, the same words the instance check prints. A launch and a
/// check share this function so a warning cannot exist in one and be missing from the other.
pub(crate) fn diagnostic_lines(diagnostics: &[agora_game_api::Diagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|diagnostic| {
            let label = match diagnostic.severity {
                agora_game_api::DiagnosticSeverity::Info => "Info",
                agora_game_api::DiagnosticSeverity::Warning => "Warning",
                agora_game_api::DiagnosticSeverity::Error => "Error",
            };
            format!("- {label}: {}", diagnostic.message)
        })
        .collect()
}

/// The install `games instance create` names. A real install id always wins. A game id is taken
/// only when exactly one identified install of that game exists: with several there is nothing
/// safe to guess, so the refusal lists them (id, folder, version) to copy.
pub(crate) fn resolve_install<'a>(
    inventory: &'a agora_core::game_registry::GameInventory,
    wanted: &str,
) -> Result<&'a agora_core::game_registry::IdentifiedInstall, String> {
    if let Some(found) = inventory
        .installs
        .iter()
        .find(|install| install.install_id.as_str() == wanted)
    {
        return Ok(found);
    }
    let named: Vec<&agora_core::game_registry::IdentifiedInstall> = inventory
        .installs
        .iter()
        .filter(|install| install.game.as_str() == wanted)
        .collect();
    if named.is_empty() {
        return Err(format!(
            "Install '{wanted}' not found. Run `agora games discover` to see the install ids Agora found."
        ));
    }
    let identified: Vec<&agora_core::game_registry::IdentifiedInstall> = named
        .iter()
        .copied()
        .filter(|install| {
            matches!(
                install.runtime,
                agora_core::game_registry::RuntimeResolution::Identified { .. }
            )
        })
        .collect();
    match identified.as_slice() {
        [only] => Ok(only),
        [] => Err(format!(
            "None of the installs of {wanted} has a version Agora recognises, so a game id cannot pick one. \
Create the instance from an install id and state the version with --game-version:{}",
            install_lines(&named)
        )),
        _ => Err(format!(
            "{wanted} has {} installs with a version Agora recognises, so a game id cannot pick one. \
Create the instance from the install id you want:{}",
            identified.len(),
            install_lines(&identified)
        )),
    }
}

/// One line per install: its id, its folder and its version, so the reader can copy an id.
fn install_lines(installs: &[&agora_core::game_registry::IdentifiedInstall]) -> String {
    installs
        .iter()
        .map(|install| {
            let version = match &install.runtime {
                agora_core::game_registry::RuntimeResolution::Identified { runtime, .. } => {
                    runtime.version.clone()
                }
                agora_core::game_registry::RuntimeResolution::Unidentified { .. } => {
                    "version unknown".to_string()
                }
            };
            format!(
                "\n  - {}: {} ({version})",
                install.install_id,
                install.discovered.location.display()
            )
        })
        .collect::<Vec<String>>()
        .join("")
}

#[cfg(test)]
mod tests {
    use super::resolve_install;
    use agora_core::game_discovery::{DiscoveredInstall, InstallKind};
    use agora_core::game_registry::{
        make_install_id, GameInventory, IdentifiedInstall, RuntimeResolution,
    };
    use agora_game_api::{GameId, InstallCapabilities, RuntimeIdentity, StoreId};

    /// One install as discovery reports it, without touching a file.
    fn install(
        store: &str,
        product: &str,
        folder: &str,
        version: Option<&str>,
    ) -> IdentifiedInstall {
        let store = StoreId::new(store).expect("a store id");
        let game = GameId::new("skyrim-se").expect("a game id");
        IdentifiedInstall {
            game: game.clone(),
            install_id: make_install_id(&store, product),
            discovered: DiscoveredInstall {
                store: store.clone(),
                product: product.to_string(),
                name: "Skyrim Special Edition".to_string(),
                kind: InstallKind::BaseGame,
                parent_product: None,
                location: std::path::PathBuf::from(folder),
                store_version: None,
                store_build: None,
                executables: vec!["SkyrimSE.exe".to_string()],
                capabilities: InstallCapabilities {
                    executables_readable: true,
                    accepts_new_files: true,
                    relocatable: false,
                },
                volume: None,
            },
            add_ons: Vec::new(),
            runtime: match version {
                Some(version) => RuntimeResolution::Identified {
                    runtime: RuntimeIdentity {
                        game,
                        store,
                        version: version.to_string(),
                        build: None,
                    },
                    source: "executable".to_string(),
                },
                None => RuntimeResolution::Unidentified {
                    reasons: vec!["the executable states no version".to_string()],
                },
            },
        }
    }

    fn inventory(installs: Vec<IdentifiedInstall>) -> GameInventory {
        GameInventory {
            installs,
            unsupported: Vec::new(),
        }
    }

    #[test]
    fn an_install_id_is_taken_as_it_is_even_when_unidentified() {
        let all = inventory(vec![
            install("steam", "489830", "/games/skyrim", Some("1.6.1170.0")),
            install("direct", "/games/copy", "/games/copy", None),
        ]);
        let by_id = resolve_install(&all, "steam:489830").expect("a real install id");
        assert_eq!(by_id.install_id.as_str(), "steam:489830");
        // A real install id still works when its version is unknown: creating says so, and
        // `--game-version` is how the player states it.
        let unknown = resolve_install(&all, all.installs[1].install_id.as_str())
            .expect("an install id needs no identified version");
        assert_eq!(unknown.install_id, all.installs[1].install_id);
    }

    #[test]
    fn a_game_id_picks_the_one_identified_install() {
        let all = inventory(vec![
            install("steam", "489830", "/games/skyrim", Some("1.6.1170.0")),
            install("direct", "/games/copy", "/games/copy", None),
        ]);
        let chosen = resolve_install(&all, "skyrim-se").expect("one identified install fits");
        assert_eq!(chosen.install_id.as_str(), "steam:489830");
    }

    #[test]
    fn a_game_id_with_several_installs_is_refused_with_each_one_named() {
        let all = inventory(vec![
            install("steam", "489830", "/games/skyrim", Some("1.6.1170.0")),
            install("gog", "1234", "/games/copy", Some("1.5.97.0")),
        ]);
        let message = resolve_install(&all, "skyrim-se").expect_err("two installs fit");
        assert!(message.contains("cannot pick one"), "{message}");
        for install in &all.installs {
            assert!(
                message.contains(install.install_id.as_str()),
                "the refusal names {}: {message}",
                install.install_id
            );
            assert!(
                message.contains(install.discovered.location.to_str().unwrap()),
                "the refusal names the folder of {}: {message}",
                install.install_id
            );
        }
        assert!(message.contains("1.6.1170.0"), "{message}");
        assert!(message.contains("1.5.97.0"), "{message}");
    }

    #[test]
    fn a_game_id_with_no_identified_install_asks_for_the_install_id_and_version() {
        let all = inventory(vec![install("direct", "/games/copy", "/games/copy", None)]);
        let message = resolve_install(&all, "skyrim-se").expect_err("nothing identified");
        assert!(message.contains("--game-version"), "{message}");
        assert!(message.contains("direct:"), "{message}");
        assert!(message.contains("/games/copy"), "{message}");
    }

    #[test]
    fn a_name_that_is_neither_an_install_nor_a_game_says_where_to_look() {
        let all = inventory(vec![install(
            "steam",
            "489830",
            "/games/skyrim",
            Some("1.6.1170.0"),
        )]);
        let message = resolve_install(&all, "0").expect_err("not an install or a game");
        assert!(message.contains("'0' not found"), "{message}");
        assert!(message.contains("games discover"), "{message}");
    }
}
