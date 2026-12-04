//! `agora mod`: search, install, remove, update, enable, or disable content.

use std::path::Path;

use agora_core::crash_service::CrashService;
use agora_core::registry::RegistryService;
use agora_game_minecraft::install_service::InstallService;
use clap::{Subcommand, ValueEnum};

use crate::{cli_content_parity, OutputFormat};

/// A silent progress reporter for the CLI — no progress events are emitted.
pub(crate) struct SilentReporter;

impl agora_game_minecraft::install_pipeline::ProgressReporter for SilentReporter {
    fn report(&self, _event: agora_game_minecraft::install_pipeline::ProgressEvent) {}
}

#[derive(Subcommand)]
pub(crate) enum ModsCmd {
    List {
        instance: String,
    },
    Install {
        project: String,
        instance: String,
        #[arg(short, long)]
        version: Option<String>,
        #[arg(
            long,
            value_enum,
            default_value_t = ModSourceArg::Curated,
            help = "Artifact source: curated registry strategy or raw Modrinth project"
        )]
        source: ModSourceArg,
        #[arg(long, help = "Allow replacing existing files")]
        allow_replace: bool,
        #[arg(long, help = "Skip health scan after install")]
        skip_health_scan: bool,
        #[arg(
            long,
            help = "Install a file that does not match its curator pin or the hash recorded on an earlier install, after checking it yourself"
        )]
        install_anyway: bool,
        #[arg(
            long,
            help = "Install although a required dependency is missing or could not be checked. The mod may not start without it"
        )]
        allow_missing_dependencies: bool,
        #[arg(
            long,
            conflicts_with = "exclude_optional",
            help = "Include specific optional dependencies (comma-separated)"
        )]
        include_optional: Option<String>,
        #[arg(
            long,
            conflicts_with = "include_optional",
            help = "Exclude all optional dependencies"
        )]
        exclude_optional: bool,
        #[arg(long, help = "Resolve all conflicts by replacing")]
        replace_conflicts: bool,
        #[arg(long, help = "Abort on any unresolved conflict")]
        abort_conflicts: bool,
        #[arg(long, help = "Resolve plan and print it without executing")]
        dry_run: bool,
        #[arg(
            long,
            help = "Change the instance even while its game is running (the running game keeps the files it opened)"
        )]
        while_running: bool,
    },
    Remove {
        project: String,
        instance: String,
        #[arg(long, help = "Allow replacing existing files")]
        allow_replace: bool,
        #[arg(long, help = "Skip health scan after removal")]
        skip_health_scan: bool,
        #[arg(long, help = "Resolve all conflicts by replacing")]
        replace_conflicts: bool,
        #[arg(long, help = "Abort on any unresolved conflict")]
        abort_conflicts: bool,
        #[arg(
            long,
            conflicts_with = "abort_conflicts",
            help = "Remove the file even if an installed mod still requires it (those mods will show a health alert)"
        )]
        remove_anyway: bool,
        #[arg(long, help = "Resolve plan and print it without executing")]
        dry_run: bool,
        #[arg(
            long,
            help = "Change the instance even while its game is running (the running game keeps the files it opened)"
        )]
        while_running: bool,
    },
    /// Search the curated registry for items matching a query.
    Search {
        query: String,
        #[arg(
            short,
            long,
            help = "Content type filter (mod, resourcepack, shader, datapack, world)"
        )]
        content_type: Option<String>,
        #[arg(short = 'V', long, help = "Minecraft version filter")]
        mc_version: Option<String>,
    },
    /// Update a single installed item to a newer version.
    Update {
        instance: String,
        item: String,
        #[arg(short, long, help = "Target version (default: latest)")]
        version: Option<String>,
        #[arg(
            long,
            help = "Install a file that does not match its curator pin or the hash recorded on an earlier install, after checking it yourself"
        )]
        install_anyway: bool,
        #[arg(
            long,
            help = "Install provider files that publish no integrity information, for this command only. Agora cannot tell whether they were changed on the way; the Allow low security downloads setting answers this for every install"
        )]
        allow_unverified: bool,
        #[arg(
            long,
            conflicts_with = "exclude_optional",
            help = "Include specific optional dependencies (comma-separated)"
        )]
        include_optional: Option<String>,
        #[arg(
            long,
            conflicts_with = "include_optional",
            help = "Exclude all optional dependencies"
        )]
        exclude_optional: bool,
        #[arg(long, help = "Resolve all conflicts by replacing")]
        replace_conflicts: bool,
        #[arg(long, help = "Abort on any unresolved conflict")]
        abort_conflicts: bool,
        #[arg(long, help = "Resolve plan and print it without executing")]
        dry_run: bool,
        #[arg(
            long,
            help = "Change the instance even while its game is running (the running game keeps the files it opened)"
        )]
        while_running: bool,
    },
    /// Update all installed items with a registry identity to their latest versions.
    UpdateAll {
        instance: String,
        #[arg(
            long,
            conflicts_with = "exclude_optional",
            help = "Include specific optional dependencies (comma-separated)"
        )]
        include_optional: Option<String>,
        #[arg(
            long,
            conflicts_with = "include_optional",
            help = "Exclude all optional dependencies"
        )]
        exclude_optional: bool,
        #[arg(long, help = "Resolve all conflicts by replacing")]
        replace_conflicts: bool,
        #[arg(long, help = "Abort on any unresolved conflict")]
        abort_conflicts: bool,
        #[arg(long, help = "Resolve plan and print it without executing")]
        dry_run: bool,
        #[arg(
            long,
            help = "Change the instance even while its game is running (the running game keeps the files it opened)"
        )]
        while_running: bool,
    },
    /// Enable a previously disabled mod by renaming <file>.disabled back to <file>.
    Enable {
        instance: String,
        file: String,
        #[arg(
            long,
            help = "Also re-enable the required dependencies that are switched off"
        )]
        with_deps: bool,
    },
    /// Disable a mod by renaming <file> to <file>.disabled.
    Disable {
        instance: String,
        file: String,
    },
    /// Choose which worlds a data pack is copied into (default: all worlds).
    Worlds {
        instance: String,
        /// The installed data pack file, for example veinminer-1.3.4.zip.
        file: String,
        #[arg(
            long,
            value_delimiter = ',',
            conflicts_with = "all",
            required_unless_present = "all",
            help = "Only these world folders (comma-separated)"
        )]
        worlds: Option<Vec<String>>,
        #[arg(long, help = "Sync into every world, including ones created later")]
        all: bool,
    },
    /// Copy the enabled data packs into the instance's worlds now.
    SyncDatapacks {
        instance: String,
    },
    /// Keep an installed file out of update checks until it is unpinned.
    Pin {
        instance: String,
        /// Installed file name, as shown by `mod list`.
        file: String,
    },
    /// Let an installed file be offered for updates again.
    Unpin {
        instance: String,
        /// Installed file name, as shown by `mod list`.
        file: String,
    },
    /// Show the changelog between an installed file and its pending update.
    Changelog {
        instance: String,
        /// Installed file name, as shown by `mod list`.
        file: String,
    },
    /// Dependency graph, orphans, why a mod is here, and disable impact (read-only).
    #[command(flatten)]
    Tools(crate::cli_tools::ModsToolsCmd),
    #[command(flatten)]
    Parity(crate::cli_content_parity::ModsParityCmd),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ModSourceArg {
    Curated,
    Modrinth,
}

pub(crate) fn install_service(ctx: &agora_core::ctx::Ctx, while_running: bool) -> InstallService {
    let service = InstallService::new(ctx.clone());
    if while_running {
        service.while_running()
    } else {
        service
    }
}

pub(crate) async fn run_mods_command(
    action: ModsCmd,
    data_dir: &Path,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        ModsCmd::List { instance } => {
            let manifest_path = agora_core::paths::instance_manifest_path(data_dir, &instance)?;
            if !manifest_path.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let manifest = agora_core::helpers::read_manifest(&manifest_path)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&manifest.mods)?);
            } else {
                let rows: Vec<Vec<String>> = manifest
                    .mods
                    .iter()
                    .map(|m| {
                        vec![
                            m.filename.clone(),
                            m.source.clone(),
                            m.version.clone().unwrap_or_default(),
                            m.modrinth_id.clone().unwrap_or_default(),
                        ]
                    })
                    .collect();
                crate::print_table(&["Filename", "Source", "Version", "Modrinth ID"], &rows);
            }
        }
        ModsCmd::Install {
            project,
            instance,
            version,
            source,
            allow_replace,
            skip_health_scan,
            install_anyway,
            allow_missing_dependencies,
            include_optional,
            exclude_optional,
            replace_conflicts,
            abort_conflicts,
            dry_run,
            while_running,
        } => {
            let svc = install_service(ctx, while_running);
            let requested_version = version.clone().unwrap_or_else(|| "selected".into());
            let optional_deps = resolve_optional_deps(include_optional, exclude_optional);
            let intent = agora_game_minecraft::install_pipeline::InstallIntent {
                action: agora_game_minecraft::install_pipeline::InstallAction::Install {
                    source_type: match source {
                        ModSourceArg::Curated => {
                            agora_game_minecraft::install_pipeline::SourceType::Curated
                        }
                        ModSourceArg::Modrinth => {
                            agora_game_minecraft::install_pipeline::SourceType::Modrinth
                        }
                    },
                    item_id: project.clone(),
                    candidate_version: version,
                },
                target_instance: instance.clone(),
                optional_deps,
                requested_by: agora_game_minecraft::install_pipeline::RequestSource::CLI,
                overrides: agora_game_minecraft::install_pipeline::PlanOverrides {
                    allow_replace,
                    skip_health_scan,
                    accept_hash_confirmation: install_anyway,
                    allow_missing_dependencies,
                    ..Default::default()
                },
            };

            let reporter = SilentReporter;
            let cancel = agora_game_minecraft::install_pipeline::CancellationToken::new();

            let mut plan = svc.resolve(intent, &reporter).await?;

            // Apply --replace-conflicts / --abort-conflicts override
            apply_conflict_overrides(&mut plan, replace_conflicts, abort_conflicts)?;

            // Dry-run: print the plan and exit
            if dry_run {
                print_plan(&plan, json)?;
                if !json && blocked_by_missing_dependency(&plan.blocking_errors) {
                    eprintln!("{MISSING_DEPENDENCY_HINT}");
                }
                return Ok(());
            }

            // Preview / error gate — fail closed on unresolved plans
            if !plan.is_fully_resolved() {
                let has_choices = !plan.pending_choices.is_empty()
                    || plan
                        .conflicts
                        .iter()
                        .any(|c| c.blocking && c.chosen.is_none());
                report_unresolved_plan(&plan, json);
                if !json && blocked_by_missing_dependency(&plan.blocking_errors) {
                    eprintln!("{MISSING_DEPENDENCY_HINT}");
                }
                if has_choices {
                    return Err(agora_core::error::LauncherError::UserDecisionRequired.into());
                }
                anyhow::bail!("Install blocked: unresolved errors, conflicts, or pending choices");
            }

            // Execute the plan with snapshot, verifiable staging, and health gate
            let outcome = svc.execute(&plan, &reporter, &cancel).await;

            match outcome {
                agora_game_minecraft::install_pipeline::InstallOutcome::Success {
                    warnings,
                    snapshot_id,
                    ..
                } => {
                    if json {
                        let summary = installed_summary(&plan, &requested_version, &project);
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "status": "success",
                                "filename": summary.filename,
                                "version": summary.version,
                                "dependencies": summary.dependencies,
                                "snapshotId": snapshot_id,
                                "warnings": warnings,
                            }))?
                        );
                    } else {
                        for line in installed_message_lines(&plan, &requested_version, &project) {
                            println!("{}", line);
                        }
                        // Names what --allow-missing-dependencies went past, among the rest.
                        for warning in &warnings {
                            eprintln!("Warning: {}", warning.message);
                        }
                    }
                }
                agora_game_minecraft::install_pipeline::InstallOutcome::HealthRollback {
                    health_report,
                    snapshot_id,
                    warnings,
                } => {
                    if json {
                        eprintln!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "status": "health_rollback",
                                "blockers": health_report.blockers,
                                "snapshotId": snapshot_id,
                                "warnings": warnings,
                            }))?
                        );
                    } else {
                        eprintln!(
                            "Install completed but post-install health check found {} blocker(s) — install kept, snapshot {} kept for manual rollback.",
                            health_report.blockers.len(),
                            snapshot_id
                        );
                        for b in &health_report.blockers {
                            eprintln!("  [BLOCK] {}", b.message);
                            if let Some(action) = &b.suggested_action {
                                eprintln!("    suggestion: {}", action);
                            }
                        }
                        for w in &warnings {
                            eprintln!("  [WARN] {}", w.message);
                        }
                    }
                    anyhow::bail!(
                        "Install has {} health blocker(s) (install kept; snapshot {} available for rollback)",
                        health_report.blockers.len(),
                        snapshot_id
                    );
                }
                agora_game_minecraft::install_pipeline::InstallOutcome::Cancelled {
                    phase, ..
                } => {
                    anyhow::bail!("Install was cancelled during {}.", phase);
                }
                agora_game_minecraft::install_pipeline::InstallOutcome::Failed {
                    error,
                    rollback_performed,
                    hash_confirmation,
                    ..
                } => {
                    if json {
                        eprintln!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "status": "failed",
                                "error": error,
                                "rollbackPerformed": rollback_performed,
                            }))?
                        );
                    } else {
                        if hash_confirmation.is_some() {
                            eprintln!(
                                "Pass --install-anyway to install it anyway, once you have checked the file."
                            );
                        }
                        eprintln!("Install failed: {}", error);
                    }
                    anyhow::bail!("Install failed and rolled back: {}", error);
                }
            }
        }
        ModsCmd::Remove {
            project,
            instance,
            allow_replace,
            skip_health_scan,
            replace_conflicts,
            abort_conflicts,
            remove_anyway,
            dry_run,
            while_running,
        } => {
            let svc = install_service(ctx, while_running);
            let load = svc.load_instance(&instance)?;

            let prepared = InstallService::prepare_removal(
                &load.manifest,
                &project,
                load.registry_revision.clone(),
            );

            let target_filename = match &prepared.operation {
                agora_game_minecraft::install_pipeline::ResolvedOperation::Remove {
                    target_filename,
                    ..
                } => target_filename.clone(),
                _ => project.clone(),
            };

            let intent = agora_game_minecraft::install_pipeline::InstallIntent {
                action: agora_game_minecraft::install_pipeline::InstallAction::Remove {
                    filename: target_filename.clone(),
                },
                target_instance: instance.clone(),
                optional_deps:
                    agora_game_minecraft::install_pipeline::OptionalDepsPolicy::ExcludeAll,
                requested_by: agora_game_minecraft::install_pipeline::RequestSource::CLI,
                overrides: remove_overrides(
                    &target_filename,
                    allow_replace,
                    skip_health_scan,
                    remove_anyway,
                ),
            };

            let reporter = SilentReporter;
            let cancel = agora_game_minecraft::install_pipeline::CancellationToken::new();

            let mut plan = svc.resolve(intent, &reporter).await?;

            // Apply --replace-conflicts / --abort-conflicts override
            apply_conflict_overrides(&mut plan, replace_conflicts, abort_conflicts)?;

            // --remove-anyway: the core already resolved the broken
            // dependency conflict as RemoveAnyway; say what that means.
            if remove_anyway && !json {
                for warning in plan
                    .warnings
                    .iter()
                    .filter(|warning| warning.code == "WARN_BROKEN_REVERSE_DEP")
                {
                    eprintln!("[WARN] {}", warning.message);
                }
            }

            // Dry-run: print the plan and exit
            if dry_run {
                print_plan(&plan, json)?;
                return Ok(());
            }

            // Preview / error gate — fail closed on unresolved plans
            if !plan.is_fully_resolved() {
                let has_choices = !plan.pending_choices.is_empty()
                    || plan
                        .conflicts
                        .iter()
                        .any(|c| c.blocking && c.chosen.is_none());
                report_unresolved_plan(&plan, json);
                if has_choices {
                    return Err(agora_core::error::LauncherError::UserDecisionRequired.into());
                }
                anyhow::bail!("Remove blocked: unresolved errors");
            }

            // Execute the remove plan with snapshot, file removal, and health gate
            let outcome = svc.execute(&plan, &reporter, &cancel).await;

            match outcome {
                agora_game_minecraft::install_pipeline::InstallOutcome::Success { .. } => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "status": "removed",
                                "filename": target_filename,
                            }))?
                        );
                    } else {
                        println!("Removed {}", target_filename);
                    }
                }
                agora_game_minecraft::install_pipeline::InstallOutcome::Failed {
                    error, ..
                } => {
                    if json {
                        eprintln!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "status": "failed",
                                "error": error,
                            }))?
                        );
                    } else {
                        eprintln!("Remove failed: {}", error);
                    }
                    anyhow::bail!("Remove failed: {}", error);
                }
                other => {
                    let err_msg = format!("Remove encountered unexpected state: {:?}", other);
                    if json {
                        eprintln!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "status": "unexpected",
                                "error": err_msg,
                            }))?
                        );
                    } else {
                        eprintln!("{}", err_msg);
                    }
                    anyhow::bail!("{}", err_msg);
                }
            }
        }
        ModsCmd::Search {
            query,
            content_type,
            mc_version,
        } => {
            let svc = RegistryService::new(ctx.clone());
            if !ctx.paths.registry_db().exists() {
                anyhow::bail!("Registry database not found. Run 'agora registry sync' first.");
            }
            let sort = agora_core::registry::SortOption::NetScore;
            let curated_strategies: Vec<String> = agora_core::registry::CURATED_DOWNLOAD_STRATEGIES
                .iter()
                .map(|strategy| strategy.to_string())
                .collect();
            let items = svc.browse_items(
                content_type.as_deref(),
                None,
                &sort,
                &curated_strategies,
                mc_version.as_deref(),
                None,
                Some(&query),
                false,
                50,
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                let rows: Vec<Vec<String>> = items
                    .iter()
                    .map(|i| {
                        vec![
                            i.id.clone(),
                            i.name.clone(),
                            i.content_type.clone(),
                            i.description.clone().unwrap_or_default(),
                            i.page_url.clone().unwrap_or_default(),
                        ]
                    })
                    .collect();
                crate::print_table(&["ID", "Name", "Type", "Description", "URL"], &rows);
            }
        }
        action @ (ModsCmd::Update { .. } | ModsCmd::UpdateAll { .. }) => {
            Box::pin(crate::cli_updates::run_mod_update_command(
                action, ctx, json,
            ))
            .await?
        }

        ModsCmd::Enable {
            instance,
            file,
            with_deps: true,
        } => {
            crate::cli_tools::enable_with_deps(ctx, &instance, &file, output_fmt)?;
        }
        ModsCmd::Enable {
            instance,
            file,
            with_deps: false,
        } => {
            CrashService::new(ctx.clone()).enable_mod(&instance, &file)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "enabled", "instanceId": instance, "file": file})
                );
            } else {
                println!("Enabled {} in '{}'", file, instance);
            }
        }
        ModsCmd::Disable { instance, file } => {
            CrashService::new(ctx.clone()).disable_mod(&instance, &file)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "disabled", "instanceId": instance, "file": file})
                );
            } else {
                println!("Disabled {} in '{}'", file, instance);
            }
        }
        ModsCmd::Worlds {
            instance,
            file,
            worlds,
            all,
        } => {
            let worlds = if all { None } else { worlds };
            let report = agora_game_minecraft::datapack_sync::set_world_scope(
                ctx, &instance, &file, worlds,
            )?;
            print_datapack_sync(&instance, &report, json)?;
        }
        ModsCmd::SyncDatapacks { instance } => {
            let report = agora_game_minecraft::datapack_sync::sync_instance(ctx, &instance)?;
            print_datapack_sync(&instance, &report, json)?;
        }
        ModsCmd::Pin { instance, file } => {
            crate::cli_updates::set_mod_pin(ctx, &instance, &file, true, json)?
        }
        ModsCmd::Unpin { instance, file } => {
            crate::cli_updates::set_mod_pin(ctx, &instance, &file, false, json)?
        }
        ModsCmd::Changelog { instance, file } => {
            crate::cli_updates::mod_changelog(ctx, &instance, &file, json).await?
        }
        ModsCmd::Tools(action) => crate::cli_tools::run_mods_tools(action, ctx, output_fmt)?,
        ModsCmd::Parity(action) => cli_content_parity::run_mods(action, ctx, output_fmt).await?,
    }
    Ok(())
}

fn print_datapack_sync(
    instance: &str,
    report: &agora_game_minecraft::datapack_sync::DatapackSyncReport,
    json: bool,
) -> anyhow::Result<()> {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "status": "synced",
                "instanceId": instance,
                "worlds": report.worlds,
                "copied": report.copied,
                "removed": report.removed,
                "warnings": report.warnings,
            })
        );
    } else {
        println!(
            "Data packs in '{instance}': {} world(s), {} added or updated, {} removed.",
            report.worlds, report.copied, report.removed
        );
        for warning in &report.warnings {
            eprintln!("warning: {warning}");
        }
    }
    Ok(())
}

/// Resolve optional deps policy from CLI flags.
pub(crate) fn resolve_optional_deps(
    include: Option<String>,
    exclude: bool,
) -> agora_game_minecraft::install_pipeline::OptionalDepsPolicy {
    if exclude {
        return agora_game_minecraft::install_pipeline::OptionalDepsPolicy::ExcludeAll;
    }
    if let Some(list) = include {
        let deps: Vec<String> = list
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        return agora_game_minecraft::install_pipeline::OptionalDepsPolicy::Include { deps };
    }
    agora_game_minecraft::install_pipeline::OptionalDepsPolicy::Prompt
}

/// Overrides for `mod remove`. `--remove-anyway` pre-selects RemoveAnyway for
/// the broken-required-dependency conflict of the file being removed, and for
/// no other conflict.
fn remove_overrides(
    target_filename: &str,
    allow_replace: bool,
    skip_health_scan: bool,
    remove_anyway: bool,
) -> agora_game_minecraft::install_pipeline::PlanOverrides {
    let mut overrides = agora_game_minecraft::install_pipeline::PlanOverrides {
        allow_replace,
        skip_health_scan,
        ..Default::default()
    };
    if remove_anyway {
        overrides.force_conflict_resolution.insert(
            format!("broken-dependency:{target_filename}"),
            agora_game_minecraft::install_pipeline::ConflictResolution::RemoveAnyway,
        );
    }
    overrides
}

/// Apply --replace-conflicts / --abort-conflicts to a resolved plan.
pub(crate) fn apply_conflict_overrides(
    plan: &mut agora_game_minecraft::install_pipeline::ResolvedInstallPlan,
    replace: bool,
    abort: bool,
) -> anyhow::Result<()> {
    for conflict in &mut plan.conflicts {
        if conflict.chosen.is_some() {
            continue;
        }
        if replace {
            if conflict
                .resolution_options
                .contains(&agora_game_minecraft::install_pipeline::ConflictResolution::Replace)
            {
                conflict.chosen =
                    Some(agora_game_minecraft::install_pipeline::ConflictResolution::Replace);
            }
        } else if abort {
            conflict.chosen =
                Some(agora_game_minecraft::install_pipeline::ConflictResolution::Abort);
        }
    }
    Ok(())
}

/// Print unresolved plan diagnostics to stderr.
/// What `mod install` says when only `--allow-missing-dependencies` can get past a block. The plan's
/// own messages say "Install Anyway", which is the desktop app's button.
const MISSING_DEPENDENCY_HINT: &str = "Add what is missing, or pass --allow-missing-dependencies to install without it. The mod may not start until you add it.";

/// Whether the plan is blocked by a required dependency `--allow-missing-dependencies` would accept.
/// The same three codes that offer "Install Anyway" in the desktop app's review.
fn blocked_by_missing_dependency(
    errors: &[agora_game_minecraft::install_pipeline::PlanError],
) -> bool {
    errors.iter().any(|error| {
        matches!(
            error.code.as_str(),
            "ERR_MISSING_DEPENDENCY" | "ERR_UNCHECKED_REQUIREMENTS" | "ERR_REQUIRED_DEPENDENCY"
        )
    })
}

pub(crate) fn report_unresolved_plan(
    plan: &agora_game_minecraft::install_pipeline::ResolvedInstallPlan,
    json: bool,
) {
    if json {
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "status": "blocked",
                "blockingErrors": plan.blocking_errors,
                "pendingChoices": plan.pending_choices,
                "conflicts": plan.conflicts,
            }))
            .unwrap_or_default()
        );
    } else {
        for err in &plan.blocking_errors {
            eprintln!("[BLOCK] {}: {}", err.code, err.message);
        }
        for conflict in &plan.conflicts {
            if conflict.chosen.is_none() {
                eprintln!("[CONFLICT] {}", conflict.message);
            }
        }
        for choice in &plan.pending_choices {
            let label: std::borrow::Cow<'_, str> = match choice {
                agora_game_minecraft::install_pipeline::PendingChoice::OptionalDependencies {
                    ..
                } => "Optional dependencies".into(),
                agora_game_minecraft::install_pipeline::PendingChoice::Conflict { .. } => {
                    "Conflict resolution".into()
                }
                agora_game_minecraft::install_pipeline::PendingChoice::LoaderChange {
                    current_version,
                    recommended_version,
                    ..
                } => format!(
                    "Loader change {} -> {}",
                    current_version, recommended_version
                )
                .into(),
            };
            eprintln!("[CHOICE] {} requires user input", label);
        }
    }
}

/// The mod the player asked for with its version, and the dependencies the
/// same install brought along.
///
/// `files_to_add` is in plan order, so its first entry is not necessarily what
/// the player asked for. The requested mod is the file added for the
/// operation's own artifact; a leftover plan names it as the one file that is
/// not a dependency.
struct InstalledSummary {
    filename: String,
    version: String,
    dependencies: Vec<String>,
}

fn installed_summary(
    plan: &agora_game_minecraft::install_pipeline::ResolvedInstallPlan,
    requested_version: &str,
    requested_project: &str,
) -> InstalledSummary {
    use agora_game_minecraft::install_pipeline::{ResolvedArtifact, ResolvedOperation};

    let requested_artifact = match &plan.operation {
        ResolvedOperation::Install { artifact } => Some(artifact),
        ResolvedOperation::Update { new_artifact, .. } => Some(new_artifact),
        _ => None,
    };
    let artifact_item_id = |artifact: &ResolvedArtifact| match artifact {
        ResolvedArtifact::Download(download) => download.item_id.clone(),
        ResolvedArtifact::LocalFile(local) => local.item_id.clone(),
    };
    let requested_item_id = requested_artifact.map(artifact_item_id);
    let requested_file = plan
        .files_to_add
        .iter()
        .find(|file| {
            requested_item_id
                .as_deref()
                .is_some_and(|id| artifact_item_id(&file.artifact) == id)
        })
        .or_else(|| {
            plan.files_to_add
                .iter()
                .find(|file| !file.installed_as_dependency)
        })
        .or_else(|| plan.files_to_add.first());

    let version = match requested_artifact {
        Some(ResolvedArtifact::Download(_)) => requested_file
            .and_then(|file| match &file.artifact {
                ResolvedArtifact::Download(download) => download
                    .metadata
                    .version
                    .clone()
                    .filter(|version| !version.is_empty())
                    .or_else(|| {
                        Some(download.version_id.clone())
                            .filter(|version_id| !version_id.is_empty())
                    }),
                ResolvedArtifact::LocalFile(_) => None,
            })
            .unwrap_or_else(|| requested_version.to_string()),
        Some(ResolvedArtifact::LocalFile(_)) => "local".to_string(),
        None => requested_version.to_string(),
    };

    InstalledSummary {
        filename: requested_file
            .map(|file| file.target_filename.clone())
            .unwrap_or_else(|| requested_project.to_string()),
        version,
        dependencies: plan
            .files_to_add
            .iter()
            .filter(|file| file.installed_as_dependency)
            .map(|file| file.target_filename.clone())
            .collect(),
    }
}

/// The two lines a successful `mod install` prints, the second only when the
/// install also added dependencies.
pub(crate) fn installed_message_lines(
    plan: &agora_game_minecraft::install_pipeline::ResolvedInstallPlan,
    requested_version: &str,
    requested_project: &str,
) -> Vec<String> {
    let summary = installed_summary(plan, requested_version, requested_project);
    let mut lines = vec![format!(
        "Installed {} ({})",
        summary.filename, summary.version
    )];
    if !summary.dependencies.is_empty() {
        lines.push(format!(
            "Also installed {} {}: {}",
            summary.dependencies.len(),
            if summary.dependencies.len() == 1 {
                "dependency"
            } else {
                "dependencies"
            },
            summary.dependencies.join(", ")
        ));
    }
    lines
}

/// Print a resolved plan (used by --dry-run).
pub(crate) fn print_plan(
    plan: &agora_game_minecraft::install_pipeline::ResolvedInstallPlan,
    json: bool,
) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(plan)?);
    } else {
        println!("=== Dry-run plan ({}): ===", plan.fingerprint);
        print!("  Operation: ");
        use agora_game_minecraft::install_pipeline::ResolvedArtifact;
        fn artifact_id(artifact: &ResolvedArtifact) -> String {
            match artifact {
                ResolvedArtifact::Download(d) => d.item_id.clone(),
                ResolvedArtifact::LocalFile(l) => l.item_id.clone(),
            }
        }
        fn artifact_version(artifact: &ResolvedArtifact) -> String {
            match artifact {
                ResolvedArtifact::Download(d) => d.version_id.clone(),
                ResolvedArtifact::LocalFile(_) => "local".into(),
            }
        }
        match &plan.operation {
            agora_game_minecraft::install_pipeline::ResolvedOperation::Install { artifact } => {
                println!(
                    "install {} v{}",
                    artifact_id(artifact),
                    artifact_version(artifact)
                );
            }
            agora_game_minecraft::install_pipeline::ResolvedOperation::Update {
                new_artifact,
                ..
            } => {
                println!(
                    "update {} v{}",
                    artifact_id(new_artifact),
                    artifact_version(new_artifact)
                );
            }
            agora_game_minecraft::install_pipeline::ResolvedOperation::Remove {
                target_filename,
                ..
            } => {
                println!("remove {}", target_filename);
            }
            other => {
                println!("{:?}", other);
            }
        }
        if !plan.files_to_add.is_empty() {
            println!("  Add: {} file(s)", plan.files_to_add.len());
            for f in &plan.files_to_add {
                println!("    + {}", f.target_filename);
            }
        }
        if !plan.files_to_remove.is_empty() {
            println!("  Remove: {} file(s)", plan.files_to_remove.len());
            for f in &plan.files_to_remove {
                println!("    - {}", f.filename);
            }
        }
        if !plan.files_to_disable.is_empty() {
            println!("  Disable: {} file(s)", plan.files_to_disable.len());
            for f in &plan.files_to_disable {
                println!("    ~ {}", f.filename);
            }
        }
        if !plan.conflicts.is_empty() {
            println!("  Conflicts:");
            for c in &plan.conflicts {
                let resolution = c
                    .chosen
                    .as_ref()
                    .map(|r| format!("{:?}", r))
                    .unwrap_or_else(|| "unresolved".into());
                println!("    ! {} -> {}", c.message, resolution);
            }
        }
        if !plan.dependencies.is_empty() {
            println!("  Dependencies: {}", plan.dependencies.len());
        }
        println!(
            "  Disk: {} download, {} additional, {} delta",
            plan.disk_estimate.download_bytes,
            plan.disk_estimate.peak_additional_bytes,
            plan.disk_estimate.post_commit_delta_bytes
        );
        if !plan.blocking_errors.is_empty() {
            println!("  Blocking errors: {}", plan.blocking_errors.len());
            for err in &plan.blocking_errors {
                println!("    [BLOCK] {}: {}", err.code, err.message);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Commands};
    use agora_core::dependency_ops;
    use agora_core::models::InstalledMod;
    use agora_game_minecraft::install_pipeline::{
        ArtifactMetadata, ArtifactSource, ConflictKind, ConflictResolution, DepConflict,
        DiskSpaceEstimate, HashSpec, InstallAction, InstallIntent, OptionalDepsPolicy,
        PlanOverrides, ProgressEvent, ProgressPhase, ProgressReporter, RequestSource,
        ResolvedArtifact, ResolvedDownload, ResolvedInstallPlan, ResolvedOperation, SnapshotPlan,
        SourceType,
    };
    use clap::Parser;

    #[test]
    fn silent_reporter_accepts_progress_events() {
        let reporter = SilentReporter;
        // Should not panic
        reporter.report(ProgressEvent {
            plan_id: "test".into(),
            phase: ProgressPhase::Resolving,
            step: 0,
            total_steps: 1,
            bytes_downloaded: 0,
            bytes_total: 0,
            message: "test".into(),
        });
    }

    #[test]
    fn silent_reporter_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SilentReporter>();
    }

    #[test]
    fn removal_plan_detects_reverse_dependents() {
        let target = InstalledMod {
            provider: None,
            update_pinned: false,
            pack_managed: false,
            installed_as_dependency: false,
            filename: "core-lib.jar".into(),
            registry_id: Some("core-lib".into()),
            modrinth_id: None,
            source: "modrinth".into(),
            source_url: None,
            version: Some("1.0.0".into()),
            sha256: "a".repeat(64),
            hash_verified: true,
            installed_at: "2024-01-01T00:00:00Z".into(),
            java_packages: vec![],
            mod_jar_id: Some("core-lib".into()),
            provided_mod_ids: vec![],
            enabled: true,
            content_type: "mod".into(),
            depends_on: vec![],
            optional_deps: vec![],
            incompatible_deps: vec![],

            content_item_id: None,
            object_sha256: None,
        };

        let dependent = InstalledMod {
            provider: None,
            update_pinned: false,
            pack_managed: false,
            installed_as_dependency: false,
            filename: "dependent-mod.jar".into(),
            registry_id: Some("dependent-mod".into()),
            modrinth_id: None,
            source: "modrinth".into(),
            source_url: None,
            version: Some("2.0.0".into()),
            sha256: "b".repeat(64),
            hash_verified: true,
            installed_at: "2024-01-01T00:00:00Z".into(),
            java_packages: vec![],
            mod_jar_id: Some("dependent-mod".into()),
            provided_mod_ids: vec![],
            enabled: true,
            content_type: "mod".into(),
            depends_on: vec!["core-lib".into()],
            optional_deps: vec![],
            incompatible_deps: vec![],

            content_item_id: None,
            object_sha256: None,
        };

        let installed = vec![target.clone(), dependent];
        let plan = dependency_ops::build_removal_plan(&installed, &target);
        assert_eq!(plan.dependents.len(), 1);
        assert_eq!(plan.dependents[0].mod_id, "dependent-mod");
        assert_eq!(
            plan.dependents[0].requirement,
            agora_game_minecraft::install_pipeline::Requirement::Required
        );
    }

    #[test]
    fn removal_plan_empty_for_unreferenced_mod() {
        let target = InstalledMod {
            provider: None,
            update_pinned: false,
            pack_managed: false,
            installed_as_dependency: false,
            filename: "standalone.jar".into(),
            registry_id: None,
            modrinth_id: None,
            source: "manual".into(),
            source_url: None,
            version: None,
            sha256: "c".repeat(64),
            hash_verified: true,
            installed_at: "2024-01-01T00:00:00Z".into(),
            java_packages: vec![],
            mod_jar_id: None,
            provided_mod_ids: vec![],
            enabled: true,
            content_type: "mod".into(),
            depends_on: vec![],
            optional_deps: vec![],
            incompatible_deps: vec![],

            content_item_id: None,
            object_sha256: None,
        };

        let other = InstalledMod {
            provider: None,
            update_pinned: false,
            pack_managed: false,
            installed_as_dependency: false,
            filename: "other.jar".into(),
            registry_id: Some("other".into()),
            modrinth_id: None,
            source: "modrinth".into(),
            source_url: None,
            version: Some("1.0.0".into()),
            sha256: "d".repeat(64),
            hash_verified: true,
            installed_at: "2024-01-01T00:00:00Z".into(),
            java_packages: vec![],
            mod_jar_id: Some("other".into()),
            provided_mod_ids: vec![],
            enabled: true,
            content_type: "mod".into(),
            depends_on: vec![],
            optional_deps: vec![],
            incompatible_deps: vec![],

            content_item_id: None,
            object_sha256: None,
        };

        let installed = vec![target.clone(), other];
        let plan = dependency_ops::build_removal_plan(&installed, &target);
        assert!(plan.dependents.is_empty());
    }

    // --- CLI parser tests for new mod commands ---

    #[test]
    fn mod_search_parses_query() {
        let cli = Cli::try_parse_from(["agora", "mod", "search", "sodium"]).expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Mods {
                action: ModsCmd::Search { .. }
            }
        ));
    }

    #[test]
    fn mod_search_parses_with_filters() {
        let cli = Cli::try_parse_from([
            "agora",
            "mod",
            "search",
            "sodium",
            "--content-type",
            "mod",
            "--mc-version",
            "1.21",
        ])
        .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Mods {
                action: ModsCmd::Search { .. }
            }
        ));
    }

    // --- mod enable / disable parser tests ---

    #[test]
    fn mod_enable_parses() {
        let cli = Cli::try_parse_from(["agora", "mod", "enable", "my-instance", "sodium.jar"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Mods {
                action: ModsCmd::Enable { .. }
            }
        ));
    }

    #[test]
    fn mod_worlds_parses_a_chosen_set_or_all() {
        let cli = Cli::try_parse_from([
            "agora", "mod", "worlds", "inst", "vm.zip", "--worlds", "A,B",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Mods {
                action: ModsCmd::Worlds { worlds, all, .. },
            } => {
                assert_eq!(worlds, Some(vec!["A".to_string(), "B".to_string()]));
                assert!(!all);
            }
            _ => panic!("unexpected command"),
        }
        assert!(Cli::try_parse_from(["agora", "mod", "worlds", "inst", "vm.zip", "--all"]).is_ok());
        assert!(
            Cli::try_parse_from(["agora", "mod", "worlds", "inst", "vm.zip"]).is_err(),
            "choosing nothing is not a scope"
        );
        assert!(Cli::try_parse_from(["agora", "mod", "sync-datapacks", "inst"]).is_ok());
    }

    #[test]
    fn mod_disable_parses() {
        let cli = Cli::try_parse_from(["agora", "mod", "disable", "my-instance", "sodium.jar"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Mods {
                action: ModsCmd::Disable { .. }
            }
        ));
    }

    // --- integration-style test for enable / disable via CrashService ---

    #[test]
    fn mod_enable_disable_roundtrip() {
        use agora_core::crash_service::CrashService;
        use agora_core::ctx::CoreContext;
        use agora_core::models::{InstalledMod, InstanceManifest};
        use std::fs;

        static TEST_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let seq = TEST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp =
            std::env::temp_dir().join(format!("agora-cli-mod-test-{}-{}", std::process::id(), seq));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("create tmp");

        let ctx = CoreContext::for_testing(tmp.clone());
        agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).expect("init db");
        let instance_dir = ctx.paths.instance_dir("test-instance").unwrap();
        fs::create_dir_all(instance_dir.join("mods")).expect("create mods dir");
        let mod_path = instance_dir.join("mods").join("test-mod.jar");
        fs::write(&mod_path, b"fake mod content").expect("write mod file");

        let manifest = InstanceManifest {
            manifest_version: agora_core::models::CURRENT_MANIFEST_VERSION,
            game_data: Default::default(),
            pack_origin: None,
            instance_id: "test-instance".into(),
            name: "Test".into(),
            created_from_pack: None,
            minecraft_version: "1.21".into(),
            loader: "fabric".into(),
            loader_version: "0.16.0".into(),
            is_locked: false,
            mods: vec![InstalledMod {
                provider: None,
                update_pinned: false,
                pack_managed: false,
                installed_as_dependency: false,
                filename: "test-mod.jar".into(),
                source: "manual".into(),
                source_url: None,
                version: Some("1.0.0".into()),
                sha256: "a".repeat(64),
                hash_verified: true,
                installed_at: "2024-01-01T00:00:00Z".into(),
                java_packages: vec![],
                modrinth_id: None,
                registry_id: None,
                mod_jar_id: None,
                provided_mod_ids: vec![],
                enabled: true,
                content_type: "mod".into(),
                depends_on: vec![],
                optional_deps: vec![],
                incompatible_deps: vec![],

                content_item_id: None,
                object_sha256: None,
            }],
            resourcepacks: vec![],
            shaders: vec![],
            datapacks: vec![],
            worlds: vec![],
            user_preferences: serde_json::Value::Null,
        };
        let manifest_path = ctx.paths.instance_manifest("test-instance").unwrap();
        fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .expect("write manifest");

        let svc = CrashService::new(ctx.clone());

        // DISABLE: rename test-mod.jar -> test-mod.jar.disabled
        svc.disable_mod("test-instance", "test-mod.jar")
            .expect("disable");
        assert!(
            !instance_dir.join("mods").join("test-mod.jar").exists(),
            "original gone"
        );
        assert!(
            instance_dir
                .join("mods")
                .join("test-mod.jar.disabled")
                .exists(),
            "disabled file exists"
        );

        // Asserts on the bytes actually written, so it must not heal.
        // allow-raw-instance-manifest
        let updated: InstanceManifest =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert!(!updated.mods[0].enabled, "mod disabled in manifest");

        // Idempotent
        svc.disable_mod("test-instance", "test-mod.jar")
            .expect("re-disable ok");

        // ENABLE: rename back
        svc.enable_mod("test-instance", "test-mod.jar")
            .expect("enable");
        assert!(
            instance_dir.join("mods").join("test-mod.jar").exists(),
            "original back"
        );
        assert!(
            !instance_dir
                .join("mods")
                .join("test-mod.jar.disabled")
                .exists(),
            "disabled file gone"
        );

        // Asserts on the bytes actually written, so it must not heal.
        // allow-raw-instance-manifest
        let updated2: InstanceManifest =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert!(updated2.mods[0].enabled, "mod enabled in manifest");

        // Idempotent
        svc.enable_mod("test-instance", "test-mod.jar")
            .expect("re-enable ok");

        let _ = fs::remove_dir_all(&tmp);
    }

    // --- New policy flag tests ---

    #[test]
    fn mod_install_defaults_to_curated_source() {
        let cli = Cli::try_parse_from(["agora", "mod", "install", "lithium", "my-instance"])
            .expect("should parse");
        match cli.command {
            Commands::Mods {
                action: ModsCmd::Install { source, .. },
            } => assert_eq!(source, ModSourceArg::Curated),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn mod_install_accepts_raw_modrinth_source() {
        let cli = Cli::try_parse_from([
            "agora",
            "mod",
            "install",
            "sodium",
            "my-instance",
            "--source",
            "modrinth",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Mods {
                action: ModsCmd::Install { source, .. },
            } => assert_eq!(source, ModSourceArg::Modrinth),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn mod_install_with_include_optional_parses() {
        let cli = Cli::try_parse_from([
            "agora",
            "mod",
            "install",
            "sodium",
            "my-instance",
            "--include-optional",
            "fabric-api,indium",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Mods {
                action:
                    ModsCmd::Install {
                        include_optional, ..
                    },
            } => {
                assert_eq!(include_optional, Some("fabric-api,indium".into()));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn mod_install_with_exclude_optional_parses() {
        let cli = Cli::try_parse_from([
            "agora",
            "mod",
            "install",
            "sodium",
            "my-instance",
            "--exclude-optional",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Mods {
                action:
                    ModsCmd::Install {
                        exclude_optional, ..
                    },
            } => {
                assert!(exclude_optional);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn mod_install_with_replace_conflicts_parses() {
        let cli = Cli::try_parse_from([
            "agora",
            "mod",
            "install",
            "sodium",
            "my-instance",
            "--replace-conflicts",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Mods {
                action:
                    ModsCmd::Install {
                        replace_conflicts, ..
                    },
            } => {
                assert!(replace_conflicts);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn mod_install_with_abort_conflicts_parses() {
        let cli = Cli::try_parse_from([
            "agora",
            "mod",
            "install",
            "sodium",
            "my-instance",
            "--abort-conflicts",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Mods {
                action: ModsCmd::Install {
                    abort_conflicts, ..
                },
            } => {
                assert!(abort_conflicts);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn mod_remove_with_remove_anyway_parses_and_excludes_abort() {
        let cli = Cli::try_parse_from([
            "agora",
            "mod",
            "remove",
            "fabric-api",
            "my-instance",
            "--remove-anyway",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Mods {
                action: ModsCmd::Remove { remove_anyway, .. },
            } => assert!(remove_anyway),
            _ => panic!("wrong variant"),
        }
        assert!(Cli::try_parse_from([
            "agora",
            "mod",
            "remove",
            "fabric-api",
            "my-instance",
            "--remove-anyway",
            "--abort-conflicts",
        ])
        .is_err());
    }

    #[test]
    fn remove_anyway_only_selects_the_broken_dependency_conflict() {
        use agora_game_minecraft::install_pipeline::ConflictResolution;
        let overrides = remove_overrides("fabric-api.jar", false, true, true);
        assert_eq!(overrides.force_conflict_resolution.len(), 1);
        assert_eq!(
            overrides
                .force_conflict_resolution
                .get("broken-dependency:fabric-api.jar"),
            Some(&ConflictResolution::RemoveAnyway)
        );
        assert!(overrides.skip_health_scan);
        assert!(remove_overrides("fabric-api.jar", false, false, false)
            .force_conflict_resolution
            .is_empty());
    }

    #[test]
    fn mod_install_with_dry_run_parses() {
        let cli = Cli::try_parse_from([
            "agora",
            "mod",
            "install",
            "sodium",
            "my-instance",
            "--dry-run",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Mods {
                action: ModsCmd::Install { dry_run, .. },
            } => {
                assert!(dry_run);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn mod_install_include_exclude_optional_are_mutually_exclusive() {
        assert!(Cli::try_parse_from([
            "agora",
            "mod",
            "install",
            "sodium",
            "my-instance",
            "--include-optional",
            "fabric-api",
            "--exclude-optional"
        ])
        .is_err());
    }

    #[test]
    fn mod_remove_with_conflict_flags_parses() {
        let cli = Cli::try_parse_from([
            "agora",
            "mod",
            "remove",
            "sodium",
            "my-instance",
            "--replace-conflicts",
            "--dry-run",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Mods {
                action:
                    ModsCmd::Remove {
                        replace_conflicts,
                        dry_run,
                        ..
                    },
            } => {
                assert!(replace_conflicts);
                assert!(dry_run);
            }
            _ => panic!("wrong variant"),
        }
    }

    // --- resolve_optional_deps tests ---

    #[test]
    fn resolve_optional_deps_include_list() {
        use agora_game_minecraft::install_pipeline::OptionalDepsPolicy;
        let policy = resolve_optional_deps(Some("fabric-api,indium".into()), false);
        match policy {
            OptionalDepsPolicy::Include { deps } => {
                assert_eq!(deps, vec!["fabric-api", "indium"]);
            }
            _ => panic!("expected Include"),
        }
    }

    #[test]
    fn resolve_optional_deps_exclude_all() {
        use agora_game_minecraft::install_pipeline::OptionalDepsPolicy;
        let policy = resolve_optional_deps(None, true);
        assert_eq!(policy, OptionalDepsPolicy::ExcludeAll);
    }

    #[test]
    fn resolve_optional_deps_prompt_when_no_flags() {
        use agora_game_minecraft::install_pipeline::OptionalDepsPolicy;
        let policy = resolve_optional_deps(None, false);
        assert_eq!(policy, OptionalDepsPolicy::Prompt);
    }

    #[test]
    fn resolve_optional_deps_empty_include_is_exclude() {
        use agora_game_minecraft::install_pipeline::OptionalDepsPolicy;
        let policy = resolve_optional_deps(Some(String::new()), false);
        match policy {
            OptionalDepsPolicy::Include { deps } => {
                assert!(deps.is_empty());
            }
            _ => panic!("expected Include"),
        }
    }

    // --- apply_conflict_overrides tests ---

    #[test]
    fn apply_replace_resolves_conflicts() {
        use agora_game_minecraft::install_pipeline::*;
        let mut plan = ResolvedInstallPlan {
            fingerprint: "test".into(),
            intent: todo_placeholder_intent(),
            operation: ResolvedOperation::Install {
                artifact: ResolvedArtifact::Download(ResolvedDownload {
                    item_id: "test".into(),
                    version_id: "1.0".into(),
                    filename: "test.jar".into(),
                    source: ArtifactSource::Download {
                        url: "https://example.com/test.jar".into(),
                    },
                    hashes: HashSpec {
                        values: vec![],
                        ..Default::default()
                    },
                    size: 0,
                    metadata: ArtifactMetadata {
                        provider: None,
                        source_type: SourceType::Modrinth,
                        registry_id: None,
                        modrinth_id: None,
                        content_type: "mod".into(),
                        version: None,
                        download_strategy: None,
                        pinned_host: None,
                    },
                }),
            },
            dependencies: vec![],
            conflicts: vec![DepConflict {
                conflict_id: "c1".into(),
                kind: ConflictKind::DuplicateMod,
                existing_mod_jar_id: "existing".into(),
                incoming_mod_jar_id: "incoming".into(),
                message: "conflict".into(),
                blocking: true,
                resolution_options: vec![ConflictResolution::Replace, ConflictResolution::Skip],
                chosen: None,
            }],
            files_to_add: vec![],
            files_to_remove: vec![],
            files_to_disable: vec![],
            files_to_promote: vec![],
            files_to_enable: vec![],
            snapshot: SnapshotPlan {
                label: "".into(),
                estimated_bytes: 0,
            },
            disk_estimate: DiskSpaceEstimate::zero(),
            warnings: vec![],
            blocking_errors: vec![],
            pending_choices: vec![],
            loader_change: None,
            created_at: "".into(),
            instance_state_hash: "".into(),
            registry_revision: "".into(),
        };
        apply_conflict_overrides(&mut plan, true, false).unwrap();
        assert_eq!(plan.conflicts[0].chosen, Some(ConflictResolution::Replace));
        assert!(plan.is_fully_resolved());
    }

    #[test]
    fn apply_abort_resolves_conflicts() {
        let mut plan = ResolvedInstallPlan {
            fingerprint: "test".into(),
            intent: todo_placeholder_intent(),
            operation: ResolvedOperation::Install {
                artifact: ResolvedArtifact::Download(ResolvedDownload {
                    item_id: "test".into(),
                    version_id: "1.0".into(),
                    filename: "test.jar".into(),
                    source: ArtifactSource::Download {
                        url: "https://example.com/test.jar".into(),
                    },
                    hashes: HashSpec {
                        values: vec![],
                        ..Default::default()
                    },
                    size: 0,
                    metadata: ArtifactMetadata {
                        provider: None,
                        source_type: SourceType::Modrinth,
                        registry_id: None,
                        modrinth_id: None,
                        content_type: "mod".into(),
                        version: None,
                        download_strategy: None,
                        pinned_host: None,
                    },
                }),
            },
            dependencies: vec![],
            conflicts: vec![DepConflict {
                conflict_id: "c1".into(),
                kind: ConflictKind::DuplicateMod,
                existing_mod_jar_id: "existing".into(),
                incoming_mod_jar_id: "incoming".into(),
                message: "conflict".into(),
                blocking: true,
                resolution_options: vec![ConflictResolution::Replace, ConflictResolution::Skip],
                chosen: None,
            }],
            files_to_add: vec![],
            files_to_remove: vec![],
            files_to_disable: vec![],
            files_to_promote: vec![],
            files_to_enable: vec![],
            snapshot: SnapshotPlan {
                label: "".into(),
                estimated_bytes: 0,
            },
            disk_estimate: DiskSpaceEstimate::zero(),
            warnings: vec![],
            blocking_errors: vec![],
            pending_choices: vec![],
            loader_change: None,
            created_at: "".into(),
            instance_state_hash: "".into(),
            registry_revision: "".into(),
        };
        apply_conflict_overrides(&mut plan, false, true).unwrap();
        // Abort is not in resolution_options, so chosen may be set but
        // is_fully_resolved will still return true (chosen is Some).
        assert_eq!(plan.conflicts[0].chosen, Some(ConflictResolution::Abort));
        assert!(plan.is_fully_resolved());
    }

    fn todo_placeholder_intent() -> InstallIntent {
        InstallIntent {
            action: InstallAction::Install {
                source_type: SourceType::Modrinth,
                item_id: "test".into(),
                candidate_version: None,
            },
            target_instance: "test".into(),
            optional_deps: OptionalDepsPolicy::ExcludeAll,
            requested_by: RequestSource::CLI,
            overrides: PlanOverrides::default(),
        }
    }

    #[test]
    fn the_missing_dependency_override_is_its_own_flag_and_off_by_default() {
        let parsed = |args: &[&str]| {
            let cli = Cli::try_parse_from(
                ["agora", "mod", "install", "sodium", "inst"]
                    .iter()
                    .chain(args),
            )
            .expect("should parse");
            let Commands::Mods {
                action:
                    ModsCmd::Install {
                        install_anyway,
                        allow_missing_dependencies,
                        ..
                    },
            } = cli.command
            else {
                panic!("expected mod install");
            };
            (install_anyway, allow_missing_dependencies)
        };
        assert_eq!(parsed(&[]), (false, false));
        // The hash override does not imply this one, nor this one the hash override.
        assert_eq!(parsed(&["--install-anyway"]), (true, false));
        assert_eq!(parsed(&["--allow-missing-dependencies"]), (false, true));
    }

    #[test]
    fn the_hint_names_the_flag_only_for_a_block_the_flag_can_pass() {
        use agora_game_minecraft::install_pipeline::PlanError;
        let error = |code: &str| PlanError {
            code: code.into(),
            message: "blocked".into(),
            item_id: None,
        };
        for code in [
            "ERR_MISSING_DEPENDENCY",
            "ERR_UNCHECKED_REQUIREMENTS",
            "ERR_REQUIRED_DEPENDENCY",
        ] {
            assert!(blocked_by_missing_dependency(&[
                error("ERR_FILE_CONFLICT"),
                error(code)
            ]));
        }
        for code in [
            "ERR_OPTIONAL_DEPENDENCY",
            "ERR_FILE_CONFLICT",
            "ERR_HASH_UNAVAILABLE",
        ] {
            assert!(!blocked_by_missing_dependency(&[error(code)]));
        }
        assert!(!blocked_by_missing_dependency(&[]));
        assert!(MISSING_DEPENDENCY_HINT.contains("--allow-missing-dependencies"));
    }

    // --- installed_message_lines: what a successful install says ---

    fn planned_download(
        item_id: &str,
        version_id: &str,
        display_version: &str,
        filename: &str,
        installed_as_dependency: bool,
    ) -> (
        agora_game_minecraft::install_pipeline::FileAdd,
        ResolvedArtifact,
    ) {
        let artifact = ResolvedArtifact::Download(ResolvedDownload {
            item_id: item_id.into(),
            version_id: version_id.into(),
            filename: filename.into(),
            source: ArtifactSource::Download {
                url: format!("https://cdn.modrinth.com/{filename}"),
            },
            hashes: HashSpec {
                values: vec![],
                ..Default::default()
            },
            size: 0,
            metadata: ArtifactMetadata {
                provider: None,
                source_type: SourceType::Modrinth,
                registry_id: None,
                modrinth_id: Some(item_id.into()),
                content_type: "mod".into(),
                version: Some(display_version.into()),
                download_strategy: None,
                pinned_host: None,
            },
        });
        let file = agora_game_minecraft::install_pipeline::FileAdd {
            target_filename: filename.into(),
            staging_filename: filename.into(),
            artifact: artifact.clone(),
            hashes: HashSpec {
                values: vec![],
                ..Default::default()
            },
            size: 0,
            installed_as_dependency,
            replaces_missing_file: false,
        };
        (file, artifact)
    }

    #[test]
    fn install_message_names_the_requested_mod_and_the_dependencies_it_brought() {
        // `agora mod install modmenu <instance> --source modrinth -v xhN1IvHi`
        // installs Mod Menu and two dependencies; the plan lists Fabric API's
        // file first. The message must name the mod the player asked for, then
        // what else came along (the old message named Fabric API and Mod
        // Menu's version id).
        let (fabric_api, _) = planned_download(
            "P7dR8mSH",
            "fabric-api-version",
            "0.116.18+1.21.1",
            "fabric-api-0.116.18+1.21.1.jar",
            true,
        );
        let (mod_menu, mod_menu_artifact) = planned_download(
            "mOgUt4GM",
            "xhN1IvHi",
            "15.0.0",
            "modmenu-15.0.0.jar",
            false,
        );
        let (placeholder_api, _) = planned_download(
            "placeholder-project",
            "placeholder-version",
            "2.4.1",
            "placeholder-api-2.4.1.jar",
            true,
        );
        let plan = ResolvedInstallPlan {
            fingerprint: "test".into(),
            intent: todo_placeholder_intent(),
            operation: ResolvedOperation::Install {
                artifact: mod_menu_artifact,
            },
            dependencies: vec![],
            conflicts: vec![],
            files_to_add: vec![fabric_api, mod_menu, placeholder_api],
            files_to_remove: vec![],
            files_to_disable: vec![],
            files_to_promote: vec![],
            files_to_enable: vec![],
            snapshot: SnapshotPlan {
                label: "".into(),
                estimated_bytes: 0,
            },
            disk_estimate: DiskSpaceEstimate::zero(),
            warnings: vec![],
            blocking_errors: vec![],
            pending_choices: vec![],
            loader_change: None,
            created_at: "".into(),
            instance_state_hash: "".into(),
            registry_revision: "".into(),
        };

        let lines = installed_message_lines(&plan, "xhN1IvHi", "modmenu");
        assert_eq!(
            lines,
            vec![
                "Installed modmenu-15.0.0.jar (15.0.0)".to_string(),
                "Also installed 2 dependencies: fabric-api-0.116.18+1.21.1.jar, placeholder-api-2.4.1.jar"
                    .to_string(),
            ]
        );
    }
}
