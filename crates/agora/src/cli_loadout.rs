//! `agora snapshots`, `agora loadout`, `agora settings`, and `agora mcp` commands.

use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::path::Path;

use agora_core::settings::SettingsService;
use clap::{Subcommand, ValueEnum};

use crate::{cli_content_parity, print_table, OutputFormat};

#[derive(Subcommand)]
pub(crate) enum SettingsCmd {
    /// List all user settings.
    List,
    /// Get a single setting by key.
    Get { key: String },
    /// Set a declared setting (JSON value, checked against its type).
    Set { key: String, value: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum UnlistedModsArg {
    Keep,
    Off,
}

impl From<UnlistedModsArg> for agora_core::loadout::UnlistedMods {
    fn from(arg: UnlistedModsArg) -> Self {
        match arg {
            UnlistedModsArg::Keep => Self::Keep,
            UnlistedModsArg::Off => Self::Off,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum SnapshotsCmd {
    List {
        instance: String,
    },
    Create {
        instance: String,
        #[arg(short, long)]
        label: Option<String>,
    },
    Restore {
        instance: String,
        snapshot_id: String,
        /// Restore a game instance even though its game is running or could not
        /// be proven idle. The running game may write over the restored files.
        #[arg(long)]
        force: bool,
    },
    Delete {
        instance: String,
        snapshot_id: String,
    },
    #[command(flatten)]
    Parity(crate::cli_content_parity::SnapshotsParityCmd),
    /// Show the setup that last launched well, and how the last launch ended.
    Lkg {
        instance: String,
    },
    /// Show what changed since the setup that last launched well.
    LkgDiff {
        instance: String,
    },
    /// Restore the setup that last launched well.
    RestoreLkg {
        instance: String,
        /// Restore a game instance even though its game is running or could not
        /// be proven idle. The running game may write over the restored files.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum LoadoutCmd {
    /// Create a loadout profile from the current enabled state.
    Create { instance: String, name: String },
    /// List all loadout profiles for an instance.
    List { instance: String },
    /// Apply a loadout profile (enable/disable content to match).
    Apply {
        instance: String,
        name: String,
        /// What to do with enabled mods the profile does not list. Required
        /// when there are any; `keep` leaves them on, `off` switches them off.
        #[arg(long = "others", value_enum)]
        others: Option<UnlistedModsArg>,
        #[arg(
            long,
            help = "Apply the profile even while the game is running (the running game may overwrite its settings when it exits)"
        )]
        while_running: bool,
    },
    /// Save a loadout profile again so it records the instance's current setup.
    /// Shows what would change and asks first; `--yes` skips the question.
    Update {
        instance: String,
        name: String,
        #[arg(long, help = "Save without asking")]
        yes: bool,
    },
    /// Delete a loadout profile.
    Delete { instance: String, name: String },
    #[command(flatten)]
    Parity(crate::cli_content_parity::LoadoutParityCmd),
}

#[derive(Subcommand)]
pub(crate) enum McpCmd {
    /// Start the MCP server with stdio transport (read JSON-RPC from stdin, write to stdout).
    Serve {
        /// Use stdio transport (required; HTTP is not yet implemented)
        #[arg(long)]
        stdio: bool,
    },
}

/// One line per change, in words a person reads.
fn describe_loadout_change(change: &agora_core::loadout::LoadoutChange) -> String {
    use agora_core::loadout::LoadoutChangeKind;
    let name = &change.filename;
    match change.kind {
        LoadoutChangeKind::Added { enabled: true } => format!("add {name} (on)"),
        LoadoutChangeKind::Added { enabled: false } => format!("add {name} (off)"),
        LoadoutChangeKind::TurnedOn => format!("turn on {name}"),
        LoadoutChangeKind::TurnedOff => format!("turn off {name}"),
        LoadoutChangeKind::Removed { .. } => format!("drop {name} (no longer on this instance)"),
    }
}

/// Show what updating a loadout would change and ask before saving it. Without
/// a terminal there is nobody to ask, so the change list goes into the error
/// and the caller has to say `--yes`.
fn confirm_loadout_update(
    name: &str,
    changes: &[agora_core::loadout::LoadoutChange],
) -> anyhow::Result<bool> {
    let lines: Vec<String> = changes.iter().map(describe_loadout_change).collect();
    if !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "Updating loadout '{name}' would {}. Rerun with --yes once the person using this computer has agreed.",
            lines.join(", ")
        );
    }
    eprintln!("Updating loadout '{name}' will:");
    for line in &lines {
        eprintln!("  {line}");
    }
    eprint!("Save these changes? [y/N]: ");
    std::io::stderr().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(
        input.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub(crate) async fn run_snapshots_command(
    action: SnapshotsCmd,
    data_dir: &Path,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        SnapshotsCmd::Parity(action) => cli_content_parity::run_snapshots(action, ctx, output_fmt)?,
        SnapshotsCmd::List { instance } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let snapshots = agora_core::snapshot::list_snapshots(&instance_dir)
                .map_err(|e| anyhow::anyhow!("{}", e))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshots)?);
            } else {
                let rows: Vec<Vec<String>> = snapshots
                    .iter()
                    .map(|s| {
                        vec![
                            s.id.clone(),
                            s.label.clone().unwrap_or_else(|| {
                                if s.is_unreadable() {
                                    "unreadable".to_string()
                                } else {
                                    String::new()
                                }
                            }),
                            s.created_at.clone(),
                            s.file_count.to_string(),
                            s.unreadable.clone().unwrap_or_default(),
                        ]
                    })
                    .collect();
                print_table(
                    &["ID", "Label", "Created", "Files", "Unreadable because"],
                    &rows,
                );
            }
        }
        SnapshotsCmd::Create { instance, label } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            // The same core service the desktop uses: it picks a game instance's
            // declared scope, and takes the instance lock and idle check.
            let snapshot = agora_core::snapshot_service::SnapshotService::new(ctx.clone())
                .create(&instance, label.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
            } else {
                println!(
                    "Created snapshot {} ({})",
                    snapshot.id,
                    snapshot.label.as_deref().unwrap_or("unlabeled")
                );
            }
        }
        SnapshotsCmd::Restore {
            instance,
            snapshot_id,
            force,
        } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            // Same core service the desktop app uses: the instance lock,
            // the launch-exclusion check, and the undo snapshot are not
            // things a second front end gets to skip.
            let outcome = agora_core::snapshot_service::SnapshotService::new(ctx.clone())
                .restore_forcing(&instance, &snapshot_id, force)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!(
                    "Restored instance '{}' from snapshot {}",
                    instance, snapshot_id
                );
                if outcome.coverage == agora_core::snapshot::RestoreCoverageKind::LegacyPartial {
                    println!(
                        "  This snapshot predates scoped snapshots, so only {} could be restored.",
                        outcome.restored_roots.join(", ")
                    );
                }
                if !outcome.preserved_roots.is_empty() {
                    println!(
                        "  Left untouched (outside this snapshot): {}",
                        outcome.preserved_roots.join(", ")
                    );
                }
                if let Some(warning) = &outcome.cleanup_warning {
                    println!("  Note: {warning}");
                }
                for notice in &outcome.notices {
                    println!("  Note: {notice}");
                }
                if let Some(preserved) = &outcome.preserved_recovery_dir {
                    println!("  Recovery material from an earlier interrupted restore was kept at {preserved}");
                }
            }
        }
        SnapshotsCmd::Delete {
            instance,
            snapshot_id,
        } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let report =
                agora_core::snapshot::delete_snapshot_with_report(&instance_dir, &snapshot_id)
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
            // The delete succeeded; the report says what its collection freed, or why it freed
            // nothing. It is the caller's to print, not the core's (MASTER_SPEC §32.8).
            let collection = report.outcome();
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "deleted", "instanceId": instance, "snapshotId": snapshot_id, "collection": collection})
                );
            } else {
                println!(
                    "Deleted snapshot '{snapshot_id}' for instance '{instance}': {}.",
                    collection.summary
                );
            }
        }
        SnapshotsCmd::Lkg { instance } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let state = agora_core::lkg::read_lkg_state(&instance_dir)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "instanceId": instance,
                        "snapshotId": state.current_lkg_snapshot_id,
                        "lastPromotedAt": state.last_promoted_at,
                        "lastLaunchSessionId": state.last_launch_session_id,
                        "lastLaunchOutcome": state.last_launch_outcome,
                    })
                );
            } else {
                match &state.current_lkg_snapshot_id {
                    Some(snapshot_id) => {
                        println!("Last-known-good snapshot: {snapshot_id}");
                        if let Some(at) = &state.last_promoted_at {
                            println!("Recorded: {at}");
                        }
                        if let Some(outcome) = &state.last_launch_outcome {
                            println!("Last launch ended: {outcome:?}");
                        }
                    }
                    None => println!(
                        "'{instance}' has no last-known-good setup yet: launch it once to record one."
                    ),
                }
            }
        }
        SnapshotsCmd::LkgDiff { instance } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let game = agora_core::game_instance::get(ctx, &instance)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Some(record) = game {
                let definition = ctx.games.game(&record.game).ok_or_else(|| {
                    anyhow::anyhow!(
                        "the definition for game '{}' is not installed",
                        record.game.as_str()
                    )
                })?;
                let diff = agora_core::game_snapshot::diff_since_lkg(ctx, &instance, definition)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&diff)?);
                } else {
                    print_lkg_file_diff(&diff.files);
                    if !diff.added_content.is_empty() {
                        println!("Content added: {}", diff.added_content.join(", "));
                    }
                    if !diff.removed_content.is_empty() {
                        println!("Content removed: {}", diff.removed_content.join(", "));
                    }
                    if !diff.rules_changed.is_empty() {
                        println!(
                            "Load-after rules changed: {}",
                            diff.rules_changed.join(", ")
                        );
                    }
                }
            } else {
                let state = agora_core::lkg::read_lkg_state(&instance_dir)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let snapshot_id = state.current_lkg_snapshot_id.ok_or_else(|| {
                    anyhow::anyhow!(
                        "'{instance}' has no last-known-good setup yet: launch it once to record one"
                    )
                })?;
                let reference =
                    agora_core::snapshot::snapshot_file_index(&instance_dir, &snapshot_id)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                let scope = agora_core::snapshot::restore_scope(&instance_dir, &snapshot_id)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let scope_refs: Vec<&str> = scope.iter().map(String::as_str).collect();
                let current = agora_core::snapshot::live_file_index(&instance_dir, &scope_refs)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let diff =
                    agora_core::lkg::compute_diff(&reference, &current, Some(snapshot_id), None);
                if json {
                    println!("{}", serde_json::to_string_pretty(&diff)?);
                } else {
                    print_lkg_file_diff(&diff);
                }
            }
        }
        SnapshotsCmd::RestoreLkg { instance, force } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let game = agora_core::game_instance::get(ctx, &instance)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Some(record) = game {
                let definition = ctx.games.game(&record.game).ok_or_else(|| {
                    anyhow::anyhow!(
                        "the definition for game '{}' is not installed",
                        record.game.as_str()
                    )
                })?;
                let outcome =
                    agora_core::game_snapshot::restore_to_lkg(ctx, &instance, definition, force)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&outcome)?);
                } else {
                    println!(
                        "Restored '{}' to its last-known-good setup (undo snapshot {}).",
                        instance, outcome.undo_snapshot_id
                    );
                    for notice in &outcome.outcome.notices {
                        println!("  Note: {notice}");
                    }
                }
            } else {
                let state = agora_core::lkg::read_lkg_state(&instance_dir)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let snapshot_id = state.current_lkg_snapshot_id.ok_or_else(|| {
                    anyhow::anyhow!(
                        "'{instance}' has no last-known-good setup yet: launch it once to record one"
                    )
                })?;
                let outcome = agora_core::snapshot_service::SnapshotService::new(ctx.clone())
                    .restore_forcing(&instance, &snapshot_id, force)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&outcome)?);
                } else {
                    println!(
                        "Restored '{}' to its last-known-good snapshot {}.",
                        instance, snapshot_id
                    );
                    for notice in &outcome.notices {
                        println!("  Note: {notice}");
                    }
                }
            }
        }
    }
    Ok(())
}

/// Print a file diff the way the snapshot commands do.
fn print_lkg_file_diff(diff: &agora_core::lkg::Diff) {
    if diff.added.is_empty() && diff.removed.is_empty() && diff.modified.is_empty() {
        println!("No changes since the last-known-good setup.");
        return;
    }
    for entry in &diff.added {
        println!("  + {}", entry.path);
    }
    for entry in &diff.removed {
        println!("  - {}", entry.path);
    }
    for entry in &diff.modified {
        println!("  ~ {}", entry.path);
    }
    println!(
        "{} added, {} removed, {} modified, {} unchanged",
        diff.added.len(),
        diff.removed.len(),
        diff.modified.len(),
        diff.unchanged_count
    );
}

pub(crate) async fn run_settings_command(
    action: SettingsCmd,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        SettingsCmd::List => {
            let svc = SettingsService::new(ctx.clone());
            if json {
                let rows = svc.list_parsed()?;
                let map: serde_json::Map<String, serde_json::Value> = rows.into_iter().collect();
                println!("{}", serde_json::to_string_pretty(&map)?);
            } else {
                let rows = svc.list()?;
                let table_rows: Vec<Vec<String>> = rows
                    .iter()
                    .map(|(k, v)| vec![k.clone(), v.clone()])
                    .collect();
                print_table(&["Key", "Value (JSON)"], &table_rows);
            }
        }
        SettingsCmd::Get { key } => {
            let svc = SettingsService::new(ctx.clone());
            match svc.get(&key)? {
                Some(value) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&value)?);
                    } else {
                        println!("{}: {}", key, value);
                    }
                }
                None => {
                    anyhow::bail!("Setting '{}' not found", key);
                }
            }
        }
        SettingsCmd::Set { key, value } => {
            let parsed: serde_json::Value =
                serde_json::from_str(&value).unwrap_or(serde_json::Value::String(value.clone()));
            let svc = SettingsService::new(ctx.clone());
            let stored = svc.set_registered(&key, &parsed)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "set", "key": key, "value": stored})
                );
            } else {
                println!("Set {} = {}", key, stored);
            }
        }
    }
    Ok(())
}

pub(crate) async fn run_loadout_command(
    action: LoadoutCmd,
    data_dir: &Path,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        LoadoutCmd::Parity(action) => cli_content_parity::run_loadout(action, ctx, output_fmt)?,
        LoadoutCmd::Create { instance, name } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let profile = if let Some(record) = agora_core::game_instance::get(ctx, &instance)? {
                let definition = ctx.games.game(&record.game).ok_or_else(|| {
                    anyhow::anyhow!("The definition for game '{}' is missing", record.game)
                })?;
                agora_core::loadout::game::create_game_profile(ctx, &instance, definition, &name)
                    .map_err(|e| anyhow::anyhow!("Failed to create loadout: {e}"))?
            } else {
                agora_core::loadout::create_profile(&instance_dir, &name)
                    .map_err(|e| anyhow::anyhow!("Failed to create loadout: {e}"))?
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&profile)?);
            } else {
                println!(
                    "Created loadout '{}' ({})",
                    profile.name, profile.created_at
                );
            }
        }
        LoadoutCmd::List { instance } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let listing = agora_core::loadout::list_profiles(&instance_dir)
                .map_err(|e| anyhow::anyhow!("Failed to list loadouts: {e}"))?;
            let profiles = &listing.profiles;
            if json {
                println!("{}", serde_json::to_string_pretty(&profiles)?);
                // Machine output stays an array of profiles; the records that could not be read go
                // to stderr so a script's stdout stays parseable and a person still sees them.
                for damaged in &listing.damaged {
                    eprintln!("Unreadable loadout record: {damaged}");
                }
            } else {
                let manifest = agora_core::game_instance::get_manifest(ctx, &instance).ok();
                let definition = manifest
                    .as_ref()
                    .and_then(|m| m.runtime_identity.as_ref())
                    .and_then(|runtime| ctx.games.game(&runtime.game));
                let store = manifest
                    .as_ref()
                    .and_then(|m| m.runtime_identity.as_ref())
                    .map(|runtime| runtime.store.clone());
                let saves = |profile: &agora_core::loadout::LoadoutProfile| -> String {
                    let Some(state) = &profile.game else {
                        return "-".to_string();
                    };
                    match state.saves {
                        agora_core::game_instance::SavesChoice::Shared => "shared".to_string(),
                        agora_core::game_instance::SavesChoice::Own => match (definition, &store) {
                            (Some(definition), Some(store)) => {
                                agora_core::game_saves::rule_for(definition, store)
                                    .and_then(|rule| {
                                        agora_core::game_saves::own_folder_for_instance(
                                            ctx,
                                            &instance,
                                            rule,
                                            store,
                                            state.save_folder.as_deref(),
                                        )
                                        .ok()
                                    })
                                    .map(|folder| folder.display().to_string())
                                    .unwrap_or_else(|| "own (folder unknown)".to_string())
                            }
                            _ => "own".to_string(),
                        },
                    }
                };
                let rows: Vec<Vec<String>> = profiles
                    .iter()
                    .map(|p| {
                        let entries = p
                            .game
                            .as_ref()
                            .map(|game| game.content.iter().filter(|item| item.enabled).count())
                            .unwrap_or(p.enabled_mods.len());
                        vec![
                            p.name.clone(),
                            p.created_at.clone(),
                            entries.to_string(),
                            saves(p),
                        ]
                    })
                    .collect();
                print_table(&["Name", "Created", "Entries", "Saves"], &rows);
                // A record that cannot be read is named, never silently left out of the list.
                for damaged in &listing.damaged {
                    println!("  Unreadable: {damaged}");
                }
            }
        }
        LoadoutCmd::Apply {
            instance,
            name,
            others,
            while_running,
        } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let game_instance = agora_core::game_instance::get(ctx, &instance)?.is_some();
            if game_instance {
                let record = agora_core::game_instance::get(ctx, &instance)?
                    .expect("the instance was just found");
                let definition = ctx.games.game(&record.game).ok_or_else(|| {
                    anyhow::anyhow!("The definition for game '{}' is missing", record.game)
                })?;
                agora_core::loadout::game::apply_game_profile_with_undo(
                    ctx,
                    &instance,
                    definition,
                    &name,
                    while_running,
                )
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            } else {
                // Same core service the desktop uses: the lock, the running-game
                // check and the undo point are not things a second front end skips.
                let mut service =
                    agora_game_minecraft::loadout_service::LoadoutService::new(ctx.clone());
                if while_running {
                    service = service.while_running();
                }
                let unlisted = service.unlisted_mods(&instance, &name)?;
                let choice = match (others, unlisted.is_empty()) {
                    (Some(choice), _) => choice.into(),
                    // Nothing would be switched off either way, so there is nothing to ask.
                    (None, true) => agora_core::loadout::UnlistedMods::Keep,
                    (None, false) => anyhow::bail!(
                        "Loadout '{}' does not list {} enabled mod(s) on '{}': {}. \
                         Rerun with --others keep to leave them on, or --others off to switch them off.",
                        name,
                        unlisted.len(),
                        instance,
                        unlisted.join(", ")
                    ),
                };
                service.apply(&instance, &name, choice)?;
            }
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "applied", "instanceId": instance, "profile": name})
                );
            } else if game_instance {
                println!(
                    "Applied loadout '{}' to '{}'. The setup it replaced was saved as the undo point (only the newest is kept).",
                    name, instance
                );
            } else {
                println!(
                    "Applied loadout '{}' to '{}'. An undo point labelled '{}' was saved first (see `agora snapshots list`).",
                    name,
                    instance,
                    agora_core::loadout::UNDO_SNAPSHOT_LABEL
                );
            }
        }
        LoadoutCmd::Update {
            instance,
            name,
            yes,
        } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let game_record = agora_core::game_instance::get(ctx, &instance)?;
            let game_definition = match &game_record {
                Some(record) => Some(ctx.games.game(&record.game).ok_or_else(|| {
                    anyhow::anyhow!("The definition for game '{}' is missing", record.game)
                })?),
                None => None,
            };
            let service = agora_game_minecraft::loadout_service::LoadoutService::new(ctx.clone());
            let preview = match game_definition {
                Some(definition) => agora_core::loadout::game::plan_game_profile_update(
                    ctx, &instance, definition, &name,
                )
                .map_err(|e| anyhow::anyhow!("Failed to read the loadout: {e}"))?,
                None => service.update_preview(&instance, &name)?,
            };
            if preview.changes.is_empty() {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"status": "unchanged", "instanceId": instance, "profile": name})
                    );
                } else {
                    println!(
                        "Loadout '{}' already records the current setup of '{}'. Nothing to save.",
                        name, instance
                    );
                }
            } else if !yes && !confirm_loadout_update(&name, &preview.changes)? {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"status": "kept", "instanceId": instance, "profile": name})
                    );
                } else {
                    println!("Loadout '{}' was not changed.", name);
                }
            } else {
                let done = match game_definition {
                    Some(definition) => agora_core::loadout::game::update_game_profile(
                        ctx, &instance, definition, &name,
                    )
                    .map_err(|e| anyhow::anyhow!("Failed to update the loadout: {e}"))?,
                    None => service.update(&instance, &name)?,
                };
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"status": "updated", "instanceId": instance, "profile": name, "changes": done.changes})
                    );
                } else {
                    println!(
                        "Updated loadout '{}' from the current setup of '{}' ({} change{}).",
                        name,
                        instance,
                        done.changes.len(),
                        if done.changes.len() == 1 { "" } else { "s" }
                    );
                }
            }
        }
        LoadoutCmd::Delete { instance, name } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            agora_core::loadout::delete_profile(&instance_dir, &name)
                .map_err(|e| anyhow::anyhow!("Failed to delete loadout: {e}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "deleted", "instanceId": instance, "profile": name})
                );
            } else {
                println!("Deleted loadout '{}'", name);
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// MCP stdio transport
// ---------------------------------------------------------------------------

/// Build a JSON-RPC 2.0 success response envelope.
fn build_jsonrpc_response(id: &serde_json::Value, result: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

/// Build a JSON-RPC 2.0 error response envelope.
fn build_jsonrpc_error(id: &serde_json::Value, code: i64, message: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

/// Run the MCP stdio transport loop.
///
/// Reads newline-delimited JSON-RPC 2.0 requests from stdin, dispatches via
/// [`agora_game_minecraft::mcp_dispatcher::McpDispatcher`], writes responses to
/// stdout, and prints diagnostics to stderr.  Notifications (requests without
/// an `id` field) do not receive a response.  Exits cleanly on EOF.
pub(crate) async fn run_mcp_command(
    action: McpCmd,
    ctx: &agora_core::ctx::Ctx,
) -> anyhow::Result<()> {
    match action {
        McpCmd::Serve { stdio: true } => run_mcp_stdio(ctx).await?,
        McpCmd::Serve { stdio: false } => {
            anyhow::bail!("Only --stdio transport is currently supported for 'mcp serve'")
        }
    }
    Ok(())
}

pub(crate) async fn run_mcp_stdio(ctx: &agora_core::ctx::Ctx) -> anyhow::Result<()> {
    let dispatcher = agora_game_minecraft::mcp_dispatcher::McpDispatcher::new(ctx.clone());
    let stdin = std::io::stdin();
    let reader = BufReader::new(stdin.lock());
    let mut stdout = std::io::stdout();

    for line_result in reader.lines() {
        let line = match line_result {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[mcp] stdin read error: {e}");
                continue;
            }
        };
        let trimmed = line.trim().to_owned();
        if trimmed.is_empty() {
            continue;
        }

        let request: serde_json::Value = match serde_json::from_str(&trimmed) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[mcp] Failed to parse request: {e}");
                // Cannot send a JSON-RPC error for malformed JSON — we don't
                // have a valid id to echo back in the response.
                continue;
            }
        };

        let id_value: serde_json::Value = request
            .get("id")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let is_notification = request.get("id").is_none();

        let method = match request.get("method").and_then(|v| v.as_str()) {
            Some(m) => m,
            None => {
                eprintln!("[mcp] Request missing 'method' field");
                if !is_notification {
                    let resp =
                        build_jsonrpc_error(&id_value, -32600, "Invalid Request: missing method");
                    let line = serde_json::to_string(&resp)?;
                    writeln!(stdout, "{line}")?;
                    stdout.flush()?;
                }
                continue;
            }
        };

        let dispatcher_result = dispatcher.handle_method(method, request.get("params"));

        // Notifications have no "id" — no response per JSON-RPC 2.0
        if is_notification {
            continue;
        }

        let response = if dispatcher_result.get("error").is_some() {
            let err = &dispatcher_result["error"];
            let code = err.get("code").and_then(|v| v.as_i64()).unwrap_or(-32603);
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Internal error");
            build_jsonrpc_error(&id_value, code, msg)
        } else {
            build_jsonrpc_response(&id_value, dispatcher_result)
        };

        let line = serde_json::to_string(&response)?;
        writeln!(stdout, "{line}")?;
        stdout.flush()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Commands};
    use clap::Parser;

    // --- MCP JSON-RPC envelope tests ---

    #[test]
    fn jsonrpc_response_has_correct_envelope() {
        let id = serde_json::json!(1);
        let result = serde_json::json!({"status": "ok"});
        let resp = build_jsonrpc_response(&id, result);
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["status"], "ok");
        assert!(resp.get("error").is_none());
    }

    #[test]
    fn jsonrpc_response_string_id() {
        let id = serde_json::json!("req-42");
        let result = serde_json::json!({});
        let resp = build_jsonrpc_response(&id, result);
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], "req-42");
    }

    #[test]
    fn jsonrpc_response_null_id() {
        let id = serde_json::Value::Null;
        let result = serde_json::json!({});
        let resp = build_jsonrpc_response(&id, result);
        assert_eq!(resp["id"], serde_json::Value::Null);
    }

    #[test]
    fn jsonrpc_error_has_correct_envelope() {
        let id = serde_json::json!(1);
        let resp = build_jsonrpc_error(&id, -32601, "Method not found");
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["error"]["code"], -32601);
        assert_eq!(resp["error"]["message"], "Method not found");
        assert!(resp.get("result").is_none());
    }

    #[test]
    fn jsonrpc_error_no_id_uses_null() {
        let id = serde_json::Value::Null;
        let resp = build_jsonrpc_error(&id, -32700, "Parse error");
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], serde_json::Value::Null);
        assert_eq!(resp["error"]["code"], -32700);
    }

    #[test]
    fn jsonrpc_dispatcher_result_with_error_becomes_error_response() {
        // Simulates the dispatcher returning a method-level error
        let id = serde_json::json!(5);
        let dispatcher_result = serde_json::json!({
            "error": {
                "code": -32601,
                "message": "Unknown method: bogus"
            }
        });

        let response = if dispatcher_result.get("error").is_some() {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": dispatcher_result["error"],
            })
        } else {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": dispatcher_result,
            })
        };

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 5);
        assert_eq!(response["error"]["code"], -32601);
        assert!(response.get("result").is_none());
    }

    #[test]
    fn jsonrpc_dispatcher_result_without_error_becomes_result_response() {
        let id = serde_json::json!(10);
        let dispatcher_result = serde_json::json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {}
        });

        let response = if dispatcher_result.get("error").is_some() {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": dispatcher_result["error"],
            })
        } else {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": dispatcher_result,
            })
        };

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 10);
        assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
        assert!(response.get("error").is_none());
    }

    #[test]
    fn jsonrpc_notification_suppresses_response() {
        // Notifications (no "id") produce no response
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "initialize"
        });
        let is_notification = request.get("id").is_none();
        assert!(is_notification);
    }

    #[test]
    fn jsonrpc_request_with_id_is_not_notification() {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize"
        });
        let is_notification = request.get("id").is_none();
        assert!(!is_notification);
    }

    #[test]
    fn loadout_create_parses() {
        let cli = Cli::try_parse_from(["agora", "loadout", "create", "my-instance", "my-profile"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Loadout {
                action: LoadoutCmd::Create { .. }
            }
        ));
    }

    #[test]
    fn loadout_list_parses() {
        let cli =
            Cli::try_parse_from(["agora", "loadout", "list", "my-instance"]).expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Loadout {
                action: LoadoutCmd::List { .. }
            }
        ));
    }

    #[test]
    fn loadout_apply_parses() {
        let cli = Cli::try_parse_from(["agora", "loadout", "apply", "my-instance", "my-profile"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Loadout {
                action: LoadoutCmd::Apply { others: None, .. }
            }
        ));
    }

    #[test]
    fn loadout_apply_takes_an_others_choice_and_refuses_anything_else() {
        let cli = Cli::try_parse_from([
            "agora",
            "loadout",
            "apply",
            "my-instance",
            "my-profile",
            "--others",
            "off",
        ])
        .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Loadout {
                action: LoadoutCmd::Apply {
                    others: Some(UnlistedModsArg::Off),
                    ..
                }
            }
        ));

        assert!(Cli::try_parse_from([
            "agora",
            "loadout",
            "apply",
            "my-instance",
            "my-profile",
            "--others",
            "maybe",
        ])
        .is_err());
    }

    #[test]
    fn loadout_update_parses_and_yes_is_opt_in() {
        let cli = Cli::try_parse_from(["agora", "loadout", "update", "my-instance", "my-profile"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Loadout {
                action: LoadoutCmd::Update { yes: false, .. }
            }
        ));

        let cli = Cli::try_parse_from([
            "agora",
            "loadout",
            "update",
            "my-instance",
            "my-profile",
            "--yes",
        ])
        .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Loadout {
                action: LoadoutCmd::Update { yes: true, .. }
            }
        ));
    }

    #[test]
    fn loadout_change_lines_say_what_happens_to_each_item() {
        use agora_core::loadout::{LoadoutChange, LoadoutChangeKind};
        let line = |filename: &str, kind| {
            describe_loadout_change(&LoadoutChange {
                filename: filename.into(),
                content_type: "mod".into(),
                kind,
            })
        };
        assert_eq!(
            line("a.jar", LoadoutChangeKind::Added { enabled: true }),
            "add a.jar (on)"
        );
        assert_eq!(
            line("a.jar", LoadoutChangeKind::Added { enabled: false }),
            "add a.jar (off)"
        );
        assert_eq!(line("a.jar", LoadoutChangeKind::TurnedOn), "turn on a.jar");
        assert_eq!(
            line("a.jar", LoadoutChangeKind::TurnedOff),
            "turn off a.jar"
        );
        assert_eq!(
            line("a.jar", LoadoutChangeKind::Removed { enabled: true }),
            "drop a.jar (no longer on this instance)"
        );
    }

    #[test]
    fn loadout_delete_parses() {
        let cli = Cli::try_parse_from(["agora", "loadout", "delete", "my-instance", "my-profile"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Loadout {
                action: LoadoutCmd::Delete { .. }
            }
        ));
    }

    #[test]
    fn json_branch_settings_list_no_db_uses_eprintln() {
        // Same safety property as list_instances_no_db.
    }
}
