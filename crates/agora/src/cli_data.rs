use std::path::{Path, PathBuf};

use crate::OutputFormat;

/// Report the local database's health without changing it.
///
/// `agora doctor` is the place to look when startup refused the database or
/// recovered from a damaged one: it names the file, the schema version, the
/// integrity result, the backups that can be restored, and the old files kept
/// aside.
///
/// Returns `false` when it found a problem (damage, an unreadable store, or a
/// database from a newer Agora). The caller exits 10 in that case, keeping the
/// whole report on standard output.
/// The recovery section of `agora doctor`: one short block per unresolved crash journal.
///
/// Plain and short on purpose — a journal is the kind of thing a user meets while something is
/// wrong, so the line says what the journal covers, what recovery would do, and what to run.
fn print_recovery_report(report: &agora_core::recovery_report::RecoveryReport) {
    use agora_core::recovery_report::RecoveryOutcome;
    for note in &report.notes {
        println!("{note}");
    }
    // A kind that could not be read may be hiding the journal that blocks startup, so it is said
    // out loud. A kind with nothing in it yet is already covered by the note above.
    let could_not_tell: Vec<_> = report
        .not_searched
        .iter()
        .filter(|missing| missing.blocking)
        .collect();
    if report.entries.is_empty() && could_not_tell.is_empty() {
        println!("Recovery journals: none");
    } else {
        if !report.entries.is_empty() {
            match report.entries.len() {
                1 => println!(
                    "Recovery journal (1 found): what a start would do with it, read-only:"
                ),
                count => println!(
                    "Recovery journals ({count} found): what a start would do with each, read-only:"
                ),
            }
            for entry in &report.entries {
                let decision = match entry.outcome {
                    RecoveryOutcome::NothingToDo => "nothing to do",
                    RecoveryOutcome::WouldFinish => "recovery would finish it",
                    RecoveryOutcome::WouldUndo => "recovery would undo it",
                    RecoveryOutcome::Busy => "busy: an operation may still be running",
                    RecoveryOutcome::NeedsHand => "needs a hand",
                    RecoveryOutcome::Undecided => "this build does not decide it yet",
                };
                let state = entry
                    .state
                    .as_deref()
                    .map(|state| format!(", state {state}"))
                    .unwrap_or_default();
                println!(
                    "- {} {}{state}: {decision}",
                    entry.kind.as_str(),
                    entry.resource
                );
                println!("  journal: {}", entry.path);
                println!("  {}", entry.reason);
                if let Some(command) = &entry.command {
                    println!("  Resolve it now: `{command}`");
                }
            }
        }
        for missing in could_not_tell {
            println!(
                "Recovery journals of kind {}: could not tell — {}",
                missing.kind.as_str(),
                missing.reason
            );
        }
    }
    if report.needs_a_hand() {
        println!(
            "At least one journal needs a hand; a start will not settle it on its own. This \
             report changed nothing."
        );
    }
}

pub(crate) fn run_doctor(
    paths: &agora_core::app_paths::AppPaths,
    json: bool,
) -> anyhow::Result<bool> {
    use agora_core::db::{inspect_local_state, LocalStateIntegrity};
    let info = inspect_local_state(&paths.local_state_db());
    // Reuse the check `agora auth status` runs rather than reading the marker
    // here: the account store is not part of the local database.
    let account = agora_game_minecraft::msa::account_store_status();
    let mut backups = info.backups.clone();
    backups.reverse();
    let newer = info
        .schema_version
        .is_some_and(|version| version > info.supported_version);
    // The database part of the report is core's, shared with the desktop's data health panel.
    let report = agora_core::db::local_state_report(&paths.local_state_db());
    // What recovery would do about every unresolved crash journal, decided read-only: `doctor`
    // runs before core initialises, so this is the one place a recovery that blocks startup can
    // be explained without a start happening first (MASTER_SPEC §32.11).
    let recovery = agora_core::recovery_report::report(paths);
    // A journal a start cannot settle on its own is a problem with the local state, in exactly the
    // sense this command already uses: it will not go away by itself, and someone has to act.
    let problems = report.problems || account.needs_repair || recovery.needs_a_hand();
    if json {
        let mut out = serde_json::to_value(&report)?;
        out["problems"] = serde_json::json!(problems);
        out["recovery"] = serde_json::to_value(&recovery)?;
        out["accountStore"] = serde_json::json!({
            "needsRepair": account.needs_repair,
            "corruptFile": account.corrupt_file,
            "detectedAt": account.detected_at,
            "message": account.message,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(!problems);
    }
    println!("Local database: {}", info.path.display());
    match info.integrity {
        LocalStateIntegrity::Ok => println!("Integrity: ok"),
        LocalStateIntegrity::Corrupt(ref reason) => {
            println!("Integrity: corrupt ({reason})");
            println!(
                "The next start keeps this file aside and restores the newest backup that \
                 passes the check, or starts with a fresh database if none does."
            );
        }
        LocalStateIntegrity::Missing => {
            println!("Integrity: not created yet (the next start creates it)")
        }
        LocalStateIntegrity::Unreadable(ref reason) => {
            println!("Integrity: could not read ({reason}). This is not reported as healthy.")
        }
    }
    match info.schema_version {
        Some(version) if newer => println!(
            "Schema version: {version} (this build supports up to {}). The next start refuses \
             it unless --fresh-database is given.",
            info.supported_version
        ),
        Some(version) => println!(
            "Schema version: {version} (supported up to {})",
            info.supported_version
        ),
        None => println!("Schema version: could not read"),
    }
    if let Some(error) = &info.backups_error {
        println!(
            "Backups: could not read the backups folder ({error}). This is not the same as \
             \"none\"."
        );
    } else if backups.is_empty() {
        println!("Backups: none yet");
    } else {
        println!(
            "Backups (newest first; the newest {} are kept, older ones are deleted after a new \
             backup is written):",
            agora_core::db::LOCAL_STATE_BACKUP_RETENTION
        );
        for backup in &backups {
            println!("- {}", backup.display());
        }
    }
    if let Some(error) = &info.kept_aside_error {
        println!(
            "Files kept aside after a previous start: could not read the data folder ({error}). \
             This is not the same as \"none\"."
        );
    } else if info.kept_aside.is_empty() {
        println!("Files kept aside after a previous start: none");
    } else {
        println!("Files kept aside after a previous start (never deleted by Agora):");
        for path in &info.kept_aside {
            println!("- {}", path.display());
        }
    }
    if account.needs_repair {
        println!("Account store: needs repair");
        if let Some(path) = &account.corrupt_file {
            print!("  The unreadable account list was kept as {path}");
            if let Some(detected) = account.detected_at {
                print!(" (detected {detected})");
            }
            println!();
        }
        println!(
            "  The active account still works, but accounts cannot be switched or added until \
             it is repaired. Run `agora auth repair`."
        );
    } else {
        println!("Account store: ok");
    }
    print_recovery_report(&recovery);
    if problems {
        println!(
            "Agora found problems with the local state (exit code 10). The report above \
             names every one."
        );
    } else {
        println!("Agora found no problems with the local state.");
    }
    Ok(!problems)
}

pub(crate) fn run_data_migration(
    paths: &agora_core::app_paths::AppPaths,
    from: &Path,
    yes: bool,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    if !from.exists() {
        anyhow::bail!("Source path '{}' does not exist", from.display());
    }

    let service = agora_core::data_migration::DataMigrationService::new(paths.clone());
    let plan = service.plan(from)?;
    if !plan.can_proceed {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": "conflict",
                    "sourceInventory": plan.source_inventory,
                    "conflicts": plan.conflicts,
                }))?
            );
        } else {
            println!("Source: {}", plan.source_inventory.source_root);
            println!(
                "Files:  {} ({:.2} MB)",
                plan.source_inventory.files.len(),
                plan.source_inventory.total_size_bytes as f64 / 1_048_576.0
            );
            println!("CONFLICTS - migration cannot proceed:");
            for conflict in &plan.conflicts {
                println!("  - {}: {}", conflict.rel_path, conflict.reason);
            }
        }
        return Err(agora_core::error::LauncherError::MigrationConflict {
            message: format!("Migration blocked by {} conflict(s)", plan.conflicts.len()),
        }
        .into());
    }

    if !yes {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": "dry-run",
                    "sourceInventory": plan.source_inventory,
                    "conflicts": plan.conflicts,
                }))?
            );
        } else {
            println!("Dry-run: migration would copy the following:");
            println!("  Source:   {}", plan.source_inventory.source_root);
            println!(
                "  Files:    {} ({:.2} MB)",
                plan.source_inventory.files.len(),
                plan.source_inventory.total_size_bytes as f64 / 1_048_576.0
            );
            if !plan.source_inventory.instance_ids.is_empty() {
                println!(
                    "  Instances: {}",
                    plan.source_inventory.instance_ids.join(", ")
                );
            }
            println!("Pass --yes to execute this migration.");
        }
        return Ok(());
    }

    let result = service.execute(from)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!(
            "Migration complete: {} file(s), {:.2} MB, {} instance(s)",
            result.files_migrated,
            result.total_bytes as f64 / 1_048_576.0,
            result.instance_ids.len(),
        );
        println!("Backup: {}", result.backup_path);
        if !result.instance_ids.is_empty() {
            println!("Instances: {}", result.instance_ids.join(", "));
        }
    }
    Ok(())
}

pub(crate) fn run_paths_command(
    paths: &agora_core::app_paths::AppPaths,
    json: bool,
) -> anyhow::Result<()> {
    let values = serde_json::json!({
        "root": paths.root().display().to_string(),
        "local_state_db": paths.local_state_db().display().to_string(),
        "registry_db": paths.registry_db().display().to_string(),
        "registry_signature": paths.registry_signature().display().to_string(),
        "instances": paths.instances_root().display().to_string(),
        "minecraft_runtime": paths.minecraft_runtime_root().display().to_string(),
        "loader_cache": paths.loader_cache().display().to_string(),
        "loader_receipts": paths.loader_receipts().display().to_string(),
        "java_runtimes": paths.java_runtimes_root().display().to_string(),
        "snapshots": paths.snapshots_root().display().to_string(),
        "staging": paths.staging_root().display().to_string(),
        "locks": paths.locks_root().display().to_string(),
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&values)?);
    } else {
        if let Some(object) = values.as_object() {
            for (key, value) in object {
                println!("{key}: {}", value.as_str().unwrap_or_default());
            }
        }
    }
    Ok(())
}

pub(crate) fn run_migrate_data_command(
    paths: &agora_core::app_paths::AppPaths,
    from: PathBuf,
    yes: bool,
    json: bool,
) -> anyhow::Result<()> {
    let svc = agora_core::data_migration::DataMigrationService::new(paths.clone());

    if !from.exists() {
        anyhow::bail!("Source path '{}' does not exist", from.display());
    }

    // Always produce a plan (dry-run inventory).
    let plan = svc.plan(&from)?;

    if !plan.can_proceed {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": "conflict",
                    "sourceInventory": plan.source_inventory,
                    "conflicts": plan.conflicts,
                }))?
            );
        } else {
            println!("Source: {}", plan.source_inventory.source_root);
            println!(
                "Files:  {} ({:.2} MB)",
                plan.source_inventory.files.len(),
                plan.source_inventory.total_size_bytes as f64 / 1_048_576.0
            );
            println!(
                "DBs:   local_state.db={}, registry.db={}",
                plan.source_inventory.has_local_state_db, plan.source_inventory.has_registry_db,
            );
            println!(
                "Instances: {}",
                plan.source_inventory.instance_ids.join(", ")
            );
            println!();
            println!("CONFLICTS — migration cannot proceed:");
            for c in &plan.conflicts {
                println!("  - {}: {}", c.rel_path, c.reason);
            }
            println!();
            println!("Resolve conflicts (remove or rename destination data) and retry.");
        }
        anyhow::bail!("Migration blocked by {} conflict(s)", plan.conflicts.len());
    }

    // Dry-run: show what would happen but don't execute.
    if !yes {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": "dry-run",
                    "sourceInventory": plan.source_inventory,
                    "conflicts": plan.conflicts,
                }))?
            );
        } else {
            println!("Dry-run: migration would copy the following:");
            println!("  Source:   {}", plan.source_inventory.source_root);
            println!(
                "  Files:    {} ({:.2} MB)",
                plan.source_inventory.files.len(),
                plan.source_inventory.total_size_bytes as f64 / 1_048_576.0
            );
            println!(
                "  DBs:      local_state.db={}, registry.db={}",
                plan.source_inventory.has_local_state_db, plan.source_inventory.has_registry_db,
            );
            if !plan.source_inventory.instance_ids.is_empty() {
                println!(
                    "  Instances: {}",
                    plan.source_inventory.instance_ids.join(", ")
                );
            }
            println!();
            println!("Pass --yes to execute this migration.");
        }
        return Ok(());
    }

    // Execute.
    let result = svc.execute(&from)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!(
            "Migration complete: {} file(s), {:.2} MB, {} instance(s)",
            result.files_migrated,
            result.total_bytes as f64 / 1_048_576.0,
            result.instance_ids.len(),
        );
        println!("Backup: {}", result.backup_path);
        if !result.instance_ids.is_empty() {
            println!("Instances: {}", result.instance_ids.join(", "));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn doctor_parses_as_a_command() {
        let cli = Cli::try_parse_from(["agora", "doctor"]).expect("doctor is a command");
        assert!(matches!(cli.command, Commands::Doctor));
    }
}
