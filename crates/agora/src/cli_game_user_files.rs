use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum UserFilesCmd {
    /// Show user-file swap sessions in progress.
    Status {
        /// Optional game ID to filter sessions.
        game: Option<String>,
    },
    /// Restore user files from a finished session.
    Restore {
        /// Game ID of the session to restore.
        game: String,
        /// Store ID of the session to restore (e.g. steam, gog).
        store: String,
        /// Override the both-changed conflict: the conflict copy is still written first, then
        /// the files are put back. Automatic startup recovery never forces.
        #[arg(long)]
        force: bool,
    },
}

pub(crate) fn run_user_files_command(
    ctx: &agora_core::ctx::Ctx,
    action: UserFilesCmd,
    json: bool,
) -> anyhow::Result<()> {
    match action {
        UserFilesCmd::Status { game } => {
            let game_id = game
                .as_deref()
                .map(agora_game_api::GameId::new)
                .transpose()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let statuses = agora_core::game_user_files::list_statuses(ctx, game_id.as_ref())?;
            if json {
                let json_list: Vec<serde_json::Value> = statuses
                    .into_iter()
                    .map(|(g, s, st)| {
                        serde_json::json!({
                            "game": g,
                            "store": s,
                            "instance": st.instance,
                            "running": st.running,
                            "files": st.files,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&json_list)?);
            } else if statuses.is_empty() {
                println!("No user-file swap sessions in progress.");
            } else {
                println!("Active user-file swap sessions ({}):", statuses.len());
                for (g, s, st) in statuses {
                    println!("\nGame:     {g}");
                    println!("Store:    {s}");
                    println!("Instance: {}", st.instance);
                    println!("Running:  {}", if st.running { "yes" } else { "no" });
                    println!("Files ({}):", st.files.len());
                    for f in &st.files {
                        println!("  - {} (swapped: {})", f.real_path.display(), f.swapped);
                    }
                }
            }
        }
        UserFilesCmd::Restore { game, store, force } => {
            let game_id = agora_game_api::GameId::new(&game).map_err(|e| anyhow::anyhow!("{e}"))?;
            let store_id =
                agora_game_api::StoreId::new(&store).map_err(|e| anyhow::anyhow!("{e}"))?;
            let game_def = ctx
                .games
                .game(&game_id)
                .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", game_id))?;
            let restored = if force {
                agora_core::game_user_files::restore_forced(ctx, game_def, &store_id)
            } else {
                agora_core::game_user_files::restore(ctx, game_def, &store_id)
            };
            match restored {
                Ok(report) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "status": "restored",
                                "game": report.game,
                                "store": report.store,
                                "instance": report.instance_id,
                                "files": report.files,
                                "kept": report.kept,
                            }))?
                        );
                    } else {
                        println!(
                            "Restored user files for {} ({}) from instance {}:",
                            report.game, report.store, report.instance_id
                        );
                        for f in &report.files {
                            println!(
                                "  - {} ({})",
                                f.real_path.display(),
                                if f.changed { "changed" } else { "unchanged" }
                            );
                        }
                        for note in &report.kept {
                            println!("Kept: {note}");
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
                    }
                    std::process::exit(1);
                }
            }
        }
    }
    Ok(())
}

/// Say what happened to the per-user files after a session: a failed restore leaves them swapped
/// (the journal keeps everything needed), and the user must hear that and how to finish it.
///
/// The game can still be leaving the process table when the watcher returns, so a restore that
/// refuses because the game is running is retried until `wait` runs out. A journal that still
/// exists afterwards is never reported as success.
///
/// Returns what the launch reports for them: `{restored, changed}`, or `{error}` when the restore
/// failed. The human line is stdout, so it is printed only without `--json`; the failure warning
/// is stderr and is printed either way.
pub(crate) fn report_user_files_restore(
    ctx: &agora_core::ctx::Ctx,
    game_def: &agora_game_api::GameDefinition,
    store: &agora_game_api::StoreId,
    json: bool,
    wait: std::time::Duration,
) -> serde_json::Value {
    use agora_core::game_user_files::{self, UserFilesError};
    let game = game_def.id.as_str();
    let store_name = store.as_str();
    let result = game_user_files::restore_retrying_while_running(ctx, game_def, store, wait);
    match result {
        Ok(report) => {
            // What the restore left in place on purpose (a file it cannot prove is Agora's, a
            // backup it could not remove) is said, whatever else is reported.
            for note in &report.kept {
                eprintln!("Note: {note}");
            }
            // A journal that is still there was not restored, whatever the call returned.
            let still_swapped = match game_user_files::status(ctx, &game_def.id, store) {
                Ok(status) => status.is_some(),
                Err(_) => true,
            };
            if still_swapped {
                warn_user_files_not_restored(
                    "the per-user session is still recorded as swapped in",
                    game,
                    store_name,
                );
                return serde_json::json!({
                    "error": "the per-user files are still swapped in",
                });
            }
            let changed = report.files.iter().filter(|f| f.changed).count();
            if !json && !report.files.is_empty() {
                println!(
                    "Restored {} per-user file(s); {changed} changed during the session and stayed in the instance.",
                    report.files.len()
                );
            }
            serde_json::json!({ "restored": report.files.len(), "changed": changed })
        }
        Err(UserFilesError::NoSession { .. }) => {
            serde_json::json!({ "restored": 0, "changed": 0 })
        }
        Err(e) => {
            warn_user_files_not_restored(&e.to_string(), game, store_name);
            serde_json::json!({ "error": e.to_string() })
        }
    }
}

fn warn_user_files_not_restored(reason: &str, game: &str, store: &str) {
    eprintln!(
        "Warning: {}",
        agora_core::game_user_files::restore_failure_message(reason, game, store)
    );
}
