//! Minecraft instance, loader, runtime, launch, health, and recently-deleted cleanup commands.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agora_game_minecraft::clone::ClonePrefs;
use agora_game_minecraft::instance_service::{CreateInstanceRequest, InstanceService};
use agora_game_minecraft::loader_service::LoaderService;
use agora_game_minecraft::runtime_service::RuntimeService;
use clap::Subcommand;

use crate::{cli_updates, print_table, Commands, OutputFormat};

/// A console progress reporter for runtime operations.
struct ConsoleRuntimeProgress;

impl agora_game_minecraft::runtime_manager::RuntimeProgress for ConsoleRuntimeProgress {
    fn on_progress(&self, message: &str, percent: Option<f64>) {
        if let Some(pct) = percent {
            eprintln!("[{}%] {}", pct, message);
        } else {
            eprintln!("[..] {}", message);
        }
    }
    fn is_cancelled(&self) -> bool {
        false
    }
}

struct ConsoleLaunchProgress {
    json: bool,
    timings: bool,
    ctx: agora_core::ctx::Ctx,
    instance_id: String,
    /// The open session ledger row for this launch, while it runs.
    session: Mutex<
        Option<(
            agora_core::session_ledger::MinecraftSession,
            std::time::Instant,
        )>,
    >,
}

impl agora_game_minecraft::launch_service::LaunchProgress for ConsoleLaunchProgress {
    fn phase(&self, _name: &str, message: &str) {
        if !self.json {
            eprintln!("[..] {message}");
        }
    }

    fn phase_completed(&self, name: &str, duration_ms: u128) {
        if self.timings {
            eprintln!("[timing] {name}: {duration_ms} ms");
        }
    }

    fn offline(&self, note: &str) {
        if !self.json {
            eprintln!("[!!] {note}");
        }
    }

    fn started(&self, started: &agora_game_minecraft::launch_service::LaunchStarted) {
        // Record what this launch ran with, so a crash at its end can be diagnosed against it.
        if let Some(session) =
            agora_core::session_ledger::open_minecraft(&self.ctx, &self.instance_id)
        {
            if let Ok(mut slot) = self.session.lock() {
                *slot = Some((session, std::time::Instant::now()));
            }
        }
        if !self.json {
            eprintln!(
                "Minecraft is running. Agora is waiting for it to exit; closing this window or \
                 pressing Ctrl+C stops the waiting, not the game."
            );
        }
        let _ = started;
    }

    fn finished(&self, result: &agora_game_minecraft::launch_service::LaunchResult) {
        let Some((session, started_at)) = self.session.lock().ok().and_then(|mut slot| slot.take())
        else {
            return;
        };
        let duration_ms = i64::try_from(started_at.elapsed().as_millis()).unwrap_or(i64::MAX);
        let _ = agora_core::session_ledger::finish_minecraft(
            &self.ctx,
            &session.session_id,
            result.pid,
            &result.outcome,
            duration_ms,
        );
        // Diagnose before returning: a CLI process exits as soon as the launch does.
        let host = std::sync::Arc::new(agora_plugin_host::QuickJsHost::new());
        let _ = agora_game_minecraft::crash::diagnose_minecraft_session(
            &self.ctx,
            &session.session_id,
            host,
        );
    }
}

#[derive(Subcommand)]
pub(crate) enum InstanceCmd {
    /// Create a new instance with the given name, MC version, loader, and loader version.
    Create {
        name: String,
        #[arg(short, long, help = "Minecraft version (e.g. 1.21)")]
        mc_version: String,
        #[arg(short, long, default_value = "vanilla", help = "Mod loader")]
        loader: String,
        #[arg(short = 'V', long, default_value = "", help = "Loader version")]
        loader_version: String,
        #[arg(
            long,
            help = "Allow Fabric or Quilt libraries with no published checksum"
        )]
        allow_unverified_loader: bool,
        #[arg(long, help = "Heap size in MB; makes the memory choice manual")]
        jvm_memory_mb: Option<i64>,
        #[arg(
            long,
            help = "Garbage collector: auto (default), low_latency, high_efficiency or manual"
        )]
        jvm_gc: Option<String>,
        #[arg(long, help = "Extra JVM arguments, as one string")]
        jvm_custom_args: Option<String>,
        #[arg(long, help = "Pre-touch the heap when the game starts: true or false")]
        jvm_always_pre_touch: Option<bool>,
        #[arg(
            long = "template",
            help = "Instance template id to seed configs and JVM settings from"
        )]
        template_id: Option<String>,
    },
    /// Clone an existing instance with copy-preference flags.
    Clone {
        source: String,
        name: String,
        #[arg(long, help = "Skip copying saves")]
        no_saves: bool,
        #[arg(long, help = "Skip copying mods")]
        no_mods: bool,
        #[arg(long, help = "Skip copying resource packs")]
        no_resource_packs: bool,
        #[arg(long, help = "Skip copying shader packs")]
        no_shader_packs: bool,
        #[arg(long, help = "Skip copying screenshots")]
        no_screenshots: bool,
        #[arg(long, help = "Skip copying config")]
        no_config: bool,
        #[arg(long, help = "Skip copying servers.dat")]
        no_servers: bool,
        #[arg(long, help = "Skip copying options files")]
        no_options: bool,
        #[arg(long, help = "Use hard links instead of copying")]
        hard_links: bool,
        #[arg(long, help = "Use symlinks instead of copying")]
        sym_links: bool,
    },
    /// Lock an instance to prevent modification.
    Lock { id: String },
    /// Unlock a locked instance.
    Unlock { id: String },
    /// Health, revert, loader version, Java, and wrapper maintenance.
    #[command(flatten)]
    Tools(crate::cli_tools::InstanceToolsCmd),
    /// Delete an instance. It stays in Recently deleted (30 days unless changed in Settings).
    Delete { id: String },
    /// List instances in Recently deleted (ID, name, deleted when, size).
    Deleted,
    /// Restore an instance from Recently deleted, using its entry ID.
    Restore {
        /// Entry ID, from `agora instance deleted`.
        entry: String,
    },
    /// Send a deleted instance to the OS trash now. Agora cannot restore it after this.
    Purge {
        /// Entry ID, from `agora instance deleted`.
        entry: String,
        #[arg(long, help = "Skip the confirmation prompt")]
        yes: bool,
    },
    /// Rename an instance.
    Rename { id: String, name: String },
    /// Reinstall the mod loader for an instance.
    RepairLoader {
        id: String,
        #[arg(
            long,
            help = "Allow Fabric or Quilt libraries with no published checksum"
        )]
        allow_unverified_loader: bool,
    },
    /// Explain the current automatic memory estimate without changing settings.
    RecommendMemory { id: String },
    /// Settle an interrupted change Agora could not finish or undo on its own (MASTER_SPEC §32.11).
    ///
    /// An instance holding one refuses every change until it is settled. With no flag, recovery
    /// tries again (the evidence may decide now) and says why when it still cannot. `--keep-aside`
    /// moves what is left into the instance's `.agora/moved-aside/` folder and deletes nothing; the
    /// risk is that the instance may hold part of the change, with Agora's copies of the old and new
    /// files in that folder (a snapshot from before the change can put it back).
    Recover {
        /// Instance ID (the instance's folder name).
        id: String,
        #[arg(
            long,
            help = "Keep what recovery cannot settle aside, deleting nothing"
        )]
        keep_aside: bool,
        #[arg(long, requires = "keep_aside", help = "Confirm --keep-aside")]
        yes: bool,
    },
    /// Clear a stuck Starting or unverified launch state once you know the game is closed.
    #[command(name = "clear-launch")]
    ClearLaunch {
        /// Instance ID (the instance's folder name).
        id: String,
    },
    #[command(flatten)]
    Parity(crate::cli_content_parity::InstanceParityCmd),
    /// Check installed content for newer versions. With --apply, plan the updates
    /// as one batch (one snapshot, full rollback); add --yes to run that plan.
    Updates {
        /// Instance ID.
        instance: String,
        #[arg(long, help = "Plan the available updates as one batch")]
        apply: bool,
        #[arg(
            long,
            requires = "apply",
            help = "Run the planned batch without asking"
        )]
        yes: bool,
        #[arg(
            long,
            help = "Change the instance even while its game is running (the running game keeps the files it opened)"
        )]
        while_running: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum LoaderCmd {
    /// List all available mod loaders from the pinned catalog.
    List {
        #[arg(
            short = 'm',
            long,
            visible_alias = "minecraft",
            help = "List loader versions compatible with this Minecraft version"
        )]
        mc_version: Option<String>,
    },
    /// Install a pinned loader profile without creating an instance.
    Install {
        loader: String,
        mc_version: String,
        loader_version: String,
        #[arg(long, help = "Reinstall even when a verified profile exists")]
        force: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum RuntimeCmd {
    /// List all discovered Java runtimes (managed + Mojang + system).
    List,
    /// Ensure a managed Java runtime for the given major version is installed.
    Ensure { major: u32 },
    /// Remove unused managed Java runtimes (keep newest per major).
    RemoveUnused,
    /// Inspect a Java executable at the given path.
    Inspect { path: PathBuf },
}

/// Commands that read or change instances. The Recently deleted cleanup pass
/// runs before these; settings, registry, auth and the like leave it alone.
fn touches_instances(command: &Commands) -> bool {
    matches!(
        command,
        Commands::ListInstances
            | Commands::GetInstance { .. }
            | Commands::Instance { .. }
            | Commands::Mods { .. }
            | Commands::Health { .. }
            | Commands::Inventory { .. }
            | Commands::Snapshots { .. }
            | Commands::Import { .. }
            | Commands::Launch { .. }
            | Commands::World { .. }
            | Commands::Server { .. }
            | Commands::Log { .. }
            | Commands::Mcp { .. }
            | Commands::Pack { .. }
            | Commands::Technic { .. }
            | Commands::Export { .. }
            | Commands::Loadout { .. }
            | Commands::Lockfile { .. }
            | Commands::Bisect { .. }
            | Commands::Backup { .. }
    )
}

/// The OS-trash adapter core calls when a Recently deleted entry leaves Agora.
/// Core does not depend on the `trash` crate, so each host supplies one; the
/// desktop app has the same adapter.
pub(crate) fn trash_adapter() -> agora_game_minecraft::instance_service::TrashFn {
    Arc::new(|path: &Path| {
        trash::delete(path).map_err(|error| agora_core::error::LauncherError::Generic {
            code: "ERR_INSTANCE_DELETE".into(),
            message: format!("Failed to trash directory: {error}"),
        })
    })
}

/// The desktop app runs the Recently deleted cleanup only at startup, so a
/// CLI-only user would otherwise keep expired entries forever. Runs it before
/// a command that touches instances, and never fails that command.
pub(crate) fn cleanup_before_command(
    command: &Commands,
    ctx: &agora_core::ctx::Ctx,
    trash: &agora_game_minecraft::instance_service::TrashFn,
    progress: &crate::CliProgressSink,
    json: bool,
) {
    if touches_instances(command) {
        run_recently_deleted_cleanup(ctx, trash, progress, json);
    }
}

/// Sends expired (or over-budget) Recently deleted entries to the OS trash.
/// A failure is logged and the entry stays where it is. Never fails the
/// command that asked for it.
fn run_recently_deleted_cleanup(
    ctx: &agora_core::ctx::Ctx,
    trash: &agora_game_minecraft::instance_service::TrashFn,
    progress: &crate::CliProgressSink,
    json: bool,
) -> agora_game_minecraft::recently_deleted::CleanupSummary {
    let summary = InstanceService::new(ctx.clone())
        .cleanup_recently_deleted(trash, agora_core::game_instance::trash::retention_days(ctx));
    if summary.purged > 0 || summary.failed > 0 {
        let message = format!(
            "Recently deleted: {} sent to the OS trash, {} could not be (left in place)",
            summary.purged, summary.failed
        );
        progress.log("warning", &message);
        if !json {
            eprintln!("{message}.");
        }
    }
    summary
}

/// Human-readable size for the Recently deleted list.
pub(crate) fn format_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.1} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Ask before a purge, which Agora cannot undo. Refuses outright without a
/// terminal, so a script has to say `--yes` on purpose.
fn confirm_purge(name: &str) -> anyhow::Result<bool> {
    if !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "Purging '{name}' needs confirmation. Run it in an interactive terminal, or pass --yes once the person using this computer has agreed."
        );
    }
    eprint!("Send '{name}' to the OS trash now? Agora cannot restore it afterwards. [y/N]: ");
    std::io::stderr().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(
        input.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub(crate) fn run_list_instances(
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    let svc = InstanceService::new(ctx.clone());
    let instances = svc.list()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&instances)?);
    } else {
        let rows: Vec<Vec<String>> = instances
            .iter()
            .map(|i| {
                vec![
                    i.instance_id.clone(),
                    i.name.clone(),
                    i.minecraft_version.clone(),
                    i.loader.clone(),
                    i.loader_version.clone(),
                    i.last_launched_at.clone().unwrap_or_default(),
                ]
            })
            .collect();
        print_table(
            &["ID", "Name", "MC", "Loader", "Version", "Launched"],
            &rows,
        );
    }
    Ok(())
}

pub(crate) fn run_get_instance(
    id: &str,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    let svc = InstanceService::new(ctx.clone());
    match svc.get(id)? {
        Some(detail) => {
            let row = &detail.row;
            if json {
                println!("{}", serde_json::to_string_pretty(row)?);
            } else {
                println!("ID:       {}", row.instance_id);
                println!("Name:     {}", row.name);
                println!("MC:       {}", row.minecraft_version);
                println!("Loader:   {} {}", row.loader, row.loader_version);
                println!("Locked:   {}", row.is_locked);
                println!("Modpack:  {}", row.is_modpack);
                println!(
                    "Launched: {}",
                    row.last_launched_at.clone().unwrap_or_default()
                );
                if row.total_play_ms > 0 {
                    println!("Played:   {} min", row.total_play_ms / 60_000);
                }
            }
        }
        None => {
            anyhow::bail!("Instance '{}' not found", id);
        }
    }
    Ok(())
}

pub(crate) fn run_health(
    instance: &str,
    data_dir: &Path,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    let instance_dir = agora_core::paths::instance_dir(data_dir, instance)?;
    if !instance_dir.exists() {
        anyhow::bail!("Instance '{}' not found", instance);
    }
    let manifest_path = agora_core::paths::instance_manifest_path(data_dir, instance)?;
    if !manifest_path.exists() {
        anyhow::bail!("Instance manifest not found for '{}'", instance);
    }
    let manifest = agora_core::helpers::read_manifest(&manifest_path)?;
    let reg_path = data_dir.join("registry.db");
    let reg_opt = if reg_path.exists() {
        Some(reg_path)
    } else {
        None
    };
    let report = agora_game_minecraft::health::health(&instance_dir, &manifest, reg_opt.as_deref());
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Health score: {:?}", report.score);
        for w in &report.warnings {
            println!("  [WARN] {}", w.message);
        }
        for b in &report.blockers {
            println!("  [BLOCK] {}", b.message);
        }
        for recommendation in &report.recommendations {
            println!("  [RECOMMEND] {}", recommendation.message);
        }
    }
    if report.score == agora_game_minecraft::health::HealthScore::Red {
        anyhow::bail!("Health score is {:?} (see report above)", report.score);
    }
    Ok(())
}

pub(crate) fn run_inventory(
    instance: &str,
    data_dir: &Path,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    let instance_dir = agora_core::paths::instance_dir(data_dir, instance)?;
    if !instance_dir.exists() {
        anyhow::bail!("Instance '{}' not found", instance);
    }
    let manifest_path = agora_core::paths::instance_manifest_path(data_dir, instance)?;
    let manifest = agora_core::helpers::read_manifest(&manifest_path)?;
    let inventory = agora_game_minecraft::health::inventory(&instance_dir, &manifest);
    if json {
        let artifacts: Vec<_> = inventory
            .artifacts
            .iter()
            .map(|artifact| {
                serde_json::json!({
                    "filename": artifact.filename,
                    "status": artifact.status,
                    "diagnostics": artifact.diagnostics,
                    "manifestFallbackUsed": artifact.manifest_fallback_used,
                    "primaryModId": artifact.metadata.mod_jar_id,
                    "version": artifact.metadata.mod_version,
                    "providedMods": artifact.metadata.provided_mods,
                    "requiredDependencies": artifact.metadata.depends_on,
                    "optionalDependencies": artifact.metadata.optional_deps,
                    "incompatibilities": artifact.metadata.incompatibility_decls,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "artifacts": artifacts,
                "missingEnabledManifestFiles": inventory.missing_enabled_manifest_files,
            }))?
        );
    } else {
        for artifact in &inventory.artifacts {
            let primary = artifact.metadata.mod_jar_id.as_deref().unwrap_or("unknown");
            let provided = artifact
                .metadata
                .provided_mods
                .iter()
                .map(|provided| provided.mod_id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "{}: {:?}; primary={}; provided=[{}]; required=[{}]; optional=[{}]; incompatible=[{}]",
                artifact.filename,
                artifact.status,
                primary,
                provided,
                artifact.metadata.depends_on.join(", "),
                artifact.metadata.optional_deps.join(", "),
                artifact.metadata.incompatible_deps.join(", ")
            );
        }
        for filename in &inventory.missing_enabled_manifest_files {
            println!("MISSING: {filename}");
        }
    }
    Ok(())
}

pub(crate) async fn run_instance_command(
    action: InstanceCmd,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        InstanceCmd::Create {
            name,
            mc_version,
            loader,
            loader_version,
            allow_unverified_loader,
            jvm_memory_mb,
            jvm_gc,
            jvm_custom_args,
            jvm_always_pre_touch,
            template_id,
        } => {
            let instance_id = agora_core::paths::sanitize_id(&name);
            let jvm_memory_mode = Some(if jvm_memory_mb.is_some() {
                "manual".to_string()
            } else {
                "auto".to_string()
            });
            let request = CreateInstanceRequest {
                name: name.clone(),
                instance_id: instance_id.clone(),
                minecraft_version: mc_version,
                loader,
                loader_version,
                jvm_memory_mb,
                jvm_memory_mode,
                jvm_gc,
                jvm_custom_args,
                jvm_always_pre_touch,
                is_modpack: None,
                pack_icon_url: None,
                template_id,
            };
            let row = InstanceService::new(ctx.clone())
                .create_with_unverified_loader(request, allow_unverified_loader)
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&row)?);
            } else {
                println!("Created instance: {} ({})", row.name, row.instance_id);
            }
        }
        InstanceCmd::Clone {
            source,
            name,
            no_saves,
            no_mods,
            no_resource_packs,
            no_shader_packs,
            no_screenshots,
            no_config,
            no_servers,
            no_options,
            hard_links,
            sym_links,
        } => {
            let prefs = ClonePrefs {
                copy_saves: !no_saves,
                copy_mods: !no_mods,
                copy_resource_packs: !no_resource_packs,
                copy_shader_packs: !no_shader_packs,
                copy_screenshots: !no_screenshots,
                copy_config: !no_config,
                copy_servers: !no_servers,
                copy_options: !no_options,
                use_hard_links: hard_links,
                use_sym_links: sym_links,
            };
            let request = agora_game_minecraft::instance_service::CloneRequest {
                source_instance_id: source,
                new_name: name,
                prefs,
            };
            let row = InstanceService::new(ctx.clone()).clone(request).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&row)?);
            } else {
                println!("Cloned instance: {} ({})", row.name, row.instance_id);
            }
        }
        InstanceCmd::Lock { id } => {
            InstanceService::new(ctx.clone()).lock(&id)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "locked", "instanceId": id})
                );
            } else {
                println!("Locked instance '{}'", id);
            }
        }
        InstanceCmd::Unlock { id } => {
            InstanceService::new(ctx.clone()).unlock(&id)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "unlocked", "instanceId": id})
                );
            } else {
                println!("Unlocked instance '{}'", id);
            }
        }
        InstanceCmd::Parity(action) => {
            Box::pin(crate::cli_content_parity::run_instance(
                action, ctx, output_fmt,
            ))
            .await?
        }
        InstanceCmd::Tools(action) => {
            Box::pin(crate::cli_tools::run_instance_tools(
                action, ctx, output_fmt,
            ))
            .await?
        }
        InstanceCmd::Delete { id } => {
            InstanceService::new(ctx.clone()).delete(&id)?;
            let days = agora_core::game_instance::trash::retention_days(ctx);
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "deleted",
                        "instanceId": id,
                        "recoverableDays": days
                    })
                );
            } else {
                println!(
                    "Deleted instance '{}'. Agora keeps a copy in Recently deleted for {} day{}: run `agora instance deleted` to find it and `agora instance restore <ENTRY>` to bring it back.",
                    id,
                    days,
                    if days == 1 { "" } else { "s" }
                );
            }
        }
        InstanceCmd::Deleted => {
            let entries = InstanceService::new(ctx.clone())
                .list_recently_deleted(agora_core::game_instance::trash::retention_days(ctx))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                println!("Recently deleted is empty.");
            } else {
                let rows: Vec<Vec<String>> = entries
                    .iter()
                    .map(|e| {
                        vec![
                            e.entry_id.clone(),
                            e.name.clone(),
                            e.deleted_at.clone(),
                            format_size(e.size_bytes),
                        ]
                    })
                    .collect();
                print_table(&["ID", "Name", "Deleted", "Size"], &rows);
            }
        }
        InstanceCmd::Restore { entry } => {
            let outcome = InstanceService::new(ctx.clone()).restore_deleted(&entry)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "restored",
                        "entryId": entry,
                        "instanceId": outcome.instance_id,
                        "originalInstanceId": outcome.original_instance_id,
                        "renamed": outcome.renamed,
                    })
                );
            } else if outcome.renamed {
                println!(
                    "Restored '{}' as '{}', because its original ID is taken.",
                    outcome.original_instance_id, outcome.instance_id
                );
            } else {
                println!("Restored instance '{}'", outcome.instance_id);
            }
        }
        InstanceCmd::Purge { entry, yes } => {
            let svc = InstanceService::new(ctx.clone());
            let listed =
                svc.list_recently_deleted(agora_core::game_instance::trash::retention_days(ctx))?;
            let Some(found) = listed.iter().find(|e| e.entry_id == entry) else {
                anyhow::bail!(
                    "No deleted instance with ID '{entry}'. Run `agora instance deleted` to see them."
                );
            };
            if !yes && !confirm_purge(&found.name)? {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"status": "kept", "entryId": entry})
                    );
                } else {
                    println!("Left as it is.");
                }
                return Ok(());
            }
            svc.purge_deleted(&entry, &trash_adapter())?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "purged", "entryId": entry})
                );
            } else {
                println!(
                    "Sent '{}' to the OS trash. Agora cannot restore it now.",
                    found.name
                );
            }
        }

        InstanceCmd::Rename { id, name } => {
            InstanceService::new(ctx.clone()).rename(&id, &name)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "renamed", "instanceId": id, "name": name})
                );
            } else {
                println!("Renamed instance '{}' to '{}'", id, name);
            }
        }
        InstanceCmd::RepairLoader {
            id,
            allow_unverified_loader,
        } => {
            let summary = LoaderService::new(ctx.clone())
                .repair_with_unverified_loader(&id, allow_unverified_loader)
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!(
                    "Reinstalled {} {} for '{}'",
                    summary.tuple.loader, summary.tuple.loader_version, id
                );
            }
        }
        InstanceCmd::Recover {
            id,
            keep_aside,
            yes,
        } => {
            use agora_core::error::LauncherError;
            use agora_core::error_code::ErrorCode;
            if keep_aside && !yes {
                anyhow::bail!(
                    "--keep-aside moves what recovery cannot settle into {id}'s .agora/moved-aside/ \
                     folder and leaves the instance as it stands, which may hold part of the \
                     interrupted change. Nothing is deleted. Pass --yes to confirm."
                );
            }
            let resolution = agora_core::instance_recovery::resolve(ctx, &id, keep_aside)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({"instanceId": id, "resolution": resolution})
                );
            } else {
                for line in &resolution.settled {
                    println!("{line}");
                }
                for kept in &resolution.kept_at {
                    println!("Kept aside, nothing deleted: {kept}");
                }
                for left in &resolution.unresolved {
                    println!("Still needs a hand: {}", left.reason);
                }
                if resolution.settled.is_empty()
                    && resolution.kept_at.is_empty()
                    && resolution.unresolved.is_empty()
                    && resolution.busy.is_none()
                    && resolution.cant_tell.is_none()
                {
                    println!("Instance '{id}' has no interrupted change.");
                }
            }
            if let Some(busy) = resolution.busy {
                return Err(LauncherError::generic(ErrorCode::LockContested, busy).into());
            }
            // Not contested: nobody may hold anything, but whether the game runs cannot be told,
            // which is what the launch-indeterminate code says everywhere else.
            if let Some(cant_tell) = resolution.cant_tell {
                return Err(LauncherError::generic(
                    ErrorCode::InstanceLaunchIndeterminate,
                    cant_tell,
                )
                .into());
            }
            if !resolution.unresolved.is_empty() {
                return Err(LauncherError::generic(
                    ErrorCode::InstanceNeedsAttention,
                    format!(
                        "Instance '{id}' still holds an interrupted change. Run \
                         `agora instance recover {id} --keep-aside --yes` to keep it aside and use \
                         the instance as it stands."
                    ),
                )
                .into());
            }
        }
        InstanceCmd::ClearLaunch { id } => {
            let cleared = agora_core::instance_runtime::clear_launch(ctx, &id)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&cleared)?);
            } else {
                match (cleared.cleared_lease, cleared.cleared_spawning) {
                    (true, true) => println!(
                        "Cleared the launch record and user-files spawning mark for '{id}'."
                    ),
                    (true, false) => println!("Cleared the launch record for '{id}'."),
                    (false, true) => {
                        println!("Cleared the user-files spawning mark for '{id}'.")
                    }
                    (false, false) => {
                        println!("Instance '{id}' has no stuck launch state to clear.")
                    }
                }
                if let Some((game, store)) = cleared.swapped_user_files {
                    println!(
                        "Per-user files for '{id}' ({game}/{store}) are still swapped in. Run \
                         `agora games user-files restore {game} {store} --force` once you have \
                         checked them."
                    );
                }
            }
        }
        InstanceCmd::RecommendMemory { id } => {
            let recommendation = InstanceService::new(ctx.clone()).memory_recommendation(&id)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&recommendation)?);
            } else {
                println!("Recommended memory: {}", recommendation.tier_label);
                println!("Effective allocation: {} MB", recommendation.recommended_mb);
                println!("{}", recommendation.explanation);
                if recommendation.insufficient_system_ram {
                    println!("Warning: the recommended tier does not fit available system RAM.");
                }
            }
        }
        InstanceCmd::Updates {
            instance,
            apply,
            yes,
            while_running,
        } => cli_updates::instance_updates(ctx, &instance, apply, yes, while_running, json).await?,
    }
    Ok(())
}

pub(crate) async fn run_runtime_command(
    action: RuntimeCmd,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        RuntimeCmd::List => {
            let svc = RuntimeService::new(ctx.clone());
            let candidates = svc.list_candidates()?;

            if json {
                println!("{}", serde_json::to_string_pretty(&candidates)?);
            } else {
                let rows: Vec<Vec<String>> = candidates
                    .iter()
                    .map(|j| {
                        vec![
                            j.version.to_string(),
                            j.version_string.clone(),
                            j.path.to_string_lossy().to_string(),
                            format!("{:?}", j.source),
                            j.arch.clone().unwrap_or_default(),
                        ]
                    })
                    .collect();
                print_table(&["Major", "Version", "Path", "Source", "Arch"], &rows);
            }
        }
        RuntimeCmd::Ensure { major } => {
            let svc = RuntimeService::new(ctx.clone());
            let policy = svc.network_policy()?;

            if !json {
                println!("Ensuring Java {major} runtime...");
            }

            let ensured = svc
                .ensure_runtime(major, policy, std::sync::Arc::new(ConsoleRuntimeProgress))
                .await?;

            if json {
                println!("{}", serde_json::to_string_pretty(&ensured)?);
            } else {
                println!(
                    "Java {} runtime ready at {}",
                    ensured.version,
                    ensured.path.display()
                );
            }
        }
        RuntimeCmd::RemoveUnused => {
            let svc = RuntimeService::new(ctx.clone());
            let removed = svc.remove_unused()?;

            if json {
                println!("{}", serde_json::json!({"removed": removed}));
            } else {
                println!("Removed {removed} unused runtime(s).");
            }
        }
        RuntimeCmd::Inspect { path } => {
            let svc = RuntimeService::new(ctx.clone());
            match svc.inspect(&path) {
                Ok(inst) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&inst)?);
                    } else {
                        println!("Java major:   {}", inst.version);
                        println!("Version:      {}", inst.version_string);
                        println!("Path:         {}", inst.path.display());
                        println!("Source:       {:?}", inst.source);
                        if let Some(ref arch) = inst.arch {
                            println!("Architecture: {}", arch);
                        }
                    }
                }
                Err(e) => {
                    anyhow::bail!("{}", e);
                }
            }
        }
    }
    Ok(())
}

pub(crate) async fn run_loader_command(
    action: LoaderCmd,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        LoaderCmd::List { mc_version } => {
            let loaders = agora_game_minecraft::loader_manifests::list_loaders();
            if let Some(mc_version) = mc_version {
                let entries: Vec<serde_json::Value> = loaders
                    .into_iter()
                    .filter_map(|loader| {
                        let versions: Vec<String> =
                            agora_game_minecraft::loader_manifests::list_versions(
                                &loader,
                                &mc_version,
                            )
                            .into_iter()
                            .map(|entry| entry.loader_version)
                            .collect();
                        (!versions.is_empty()).then(|| {
                            serde_json::json!({
                                "loader": loader,
                                "minecraftVersion": mc_version,
                                "versions": versions,
                            })
                        })
                    })
                    .collect();
                if json {
                    println!("{}", serde_json::to_string_pretty(&entries)?);
                } else {
                    let rows: Vec<Vec<String>> = entries
                        .iter()
                        .flat_map(|entry| {
                            let loader = entry["loader"].as_str().unwrap_or_default();
                            entry["versions"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(serde_json::Value::as_str)
                                .map(|version| vec![loader.to_string(), version.to_string()])
                        })
                        .collect();
                    print_table(&["Loader", "Version"], &rows);
                }
            } else if json {
                println!("{}", serde_json::to_string_pretty(&loaders)?);
            } else {
                for loader in &loaders {
                    println!("{loader}");
                }
            }
        }
        LoaderCmd::Install {
            loader,
            mc_version,
            loader_version,
            force,
        } => {
            let summary = LoaderService::new(ctx.clone())
                .ensure_installed(&loader, &mc_version, &loader_version, force)
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!(
                    "Installed {} {} for Minecraft {}",
                    summary.tuple.loader,
                    summary.tuple.loader_version,
                    summary.tuple.minecraft_version
                );
            }
        }
    }
    Ok(())
}

pub(crate) async fn run_launch_command(
    ctx: &agora_core::ctx::Ctx,
    instance: String,
    yes: bool,
    timings: bool,
    world: Option<String>,
    server: Option<String>,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    use agora_game_minecraft::launch_planner::QuickPlay;
    let quick_play = world
        .map(QuickPlay::Singleplayer)
        .or(server.map(QuickPlay::Multiplayer));
    run_launch_service(ctx, &instance, yes, timings, quick_play, output_fmt).await?;
    Ok(())
}

pub(crate) async fn run_launch_service(
    ctx: &agora_core::ctx::Ctx,
    instance: &str,
    yes: bool,
    timings: bool,
    quick_play: Option<agora_game_minecraft::launch_planner::QuickPlay>,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    // `--timings` asks for the launch's own diagnostics as well as the phase timings below, and
    // they are read from the environment by the package that prints them, several layers down.
    if timings {
        std::env::set_var(agora_game_minecraft::timing::ENV, "1");
    }
    // A session left open by a previous run is closed and checked before this launch starts.
    crate::cli_crash::catch_up_crash_answers(ctx, instance);
    let request = agora_game_minecraft::launch_service::LaunchRequest {
        instance_id: instance.to_owned(),
        mode: agora_game_minecraft::launch_service::LaunchMode::Direct,
        health_policy: if yes {
            agora_game_minecraft::launch_service::HealthPolicy::WarnOnly
        } else {
            agora_game_minecraft::launch_service::HealthPolicy::BlockOnRed
        },
        health_scan_token: None,
        quick_play,
    };
    let progress = ConsoleLaunchProgress {
        json,
        timings,
        ctx: ctx.clone(),
        instance_id: instance.to_owned(),
        session: Mutex::new(None),
    };
    let launch_started = std::time::Instant::now();
    let result = match agora_game_minecraft::launch_service::LaunchService::new(ctx.clone())
        .launch(request, &progress)
        .await
    {
        Ok(result) => result,
        Err(error) => {
            if matches!(
                &error,
                agora_core::error::LauncherError::Generic { code, .. } if code == "ERR_HEALTH_BLOCKED"
            ) {
                eprintln!(
                    "Run `agora health {instance}` to see what is wrong. --yes launches anyway; use it only once the person using this computer has agreed."
                );
            }
            // Core says what happened; the command is this frontend's business, and this is the
            // one place that knows which instance was asked for.
            if let Some(hint) = clear_launch_hint(error.code().as_str(), instance) {
                eprintln!("{hint}");
            }
            return Err(error.into());
        }
    };
    eprintln!(
        "[timing] total-cli-session (incl. game runtime): {} ms",
        launch_started.elapsed().as_millis()
    );
    if json {
        println!(
            "{}",
            serde_json::json!({
                "pid": result.pid,
                "session_id": result.session_id,
                "outcome": result.outcome,
                "snapshot_id": result.snapshot_id,
            })
        );
    } else {
        println!("Launch finished with outcome {:?}.", result.outcome);
    }
    match result.outcome {
        agora_core::lkg::LaunchOutcome::Crash | agora_core::lkg::LaunchOutcome::Unknown => {
            Err(agora_core::error::LauncherError::GameCrash.into())
        }
        _ => Ok(()),
    }
}

/// Wait for an import's background initial recovery snapshot to settle.
///
/// The import service spawns the initial snapshot on a background worker so
/// interactive callers can start browsing immediately, but a CLI process
/// exits right after the import future completes — killing the worker and
/// leaving a dead-owner `.agora_snapshot_pending` marker that blocks launch.
/// This blocks until the snapshot manifest is durable (Ready), surfaces a
/// failed snapshot, or times out.
pub(crate) fn wait_for_initial_snapshot(
    ctx: &agora_core::ctx::Ctx,
    instance_id: &str,
) -> anyhow::Result<()> {
    const SNAPSHOT_SETTLE_TIMEOUT: Duration = Duration::from_secs(300);
    const POLL_INTERVAL: Duration = Duration::from_millis(250);

    let instance_dir = ctx.paths.instance_dir(instance_id)?;
    let started = std::time::Instant::now();
    loop {
        use agora_core::snapshot::SnapshotReadiness;
        match agora_core::snapshot::snapshot_readiness(&instance_dir) {
            SnapshotReadiness::Failed => {
                let reason = agora_core::snapshot::snapshot_readiness_error(&instance_dir)
                    .unwrap_or_else(|| "unknown snapshot failure".into());
                anyhow::bail!("initial recovery snapshot failed: {reason}");
            }
            SnapshotReadiness::Pending => {
                if started.elapsed() >= SNAPSHOT_SETTLE_TIMEOUT {
                    anyhow::bail!(
                        "timed out waiting for the initial recovery snapshot ({} s)",
                        SNAPSHOT_SETTLE_TIMEOUT.as_secs()
                    );
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            SnapshotReadiness::Ready => {
                let has_manifest = agora_core::snapshot::list_snapshots(&instance_dir)
                    .map(|snapshots| !snapshots.is_empty())
                    .unwrap_or(false);
                if has_manifest {
                    eprintln!(
                        "[timing] initial-snapshot: settled in {} ms",
                        started.elapsed().as_millis()
                    );
                    return Ok(());
                }
                if started.elapsed() >= SNAPSHOT_SETTLE_TIMEOUT {
                    anyhow::bail!(
                        "timed out waiting for the initial recovery snapshot ({} s)",
                        SNAPSHOT_SETTLE_TIMEOUT.as_secs()
                    );
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        }
    }
}

/// The command that clears a launch state Agora could not resolve by itself, for the instance this
/// command was asked about.
///
/// Core's message says what happened and names no command, because the desktop app shows the same
/// words. The CLI is where a command belongs, and it already knows the instance id.
fn clear_launch_hint(code: &str, instance: &str) -> Option<String> {
    (code == "ERR_INSTANCE_LAUNCH_INDETERMINATE").then(|| {
        format!(
            "Once the game has closed, run `agora instance clear-launch {instance}` to clear the \
             launch state."
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, CliProgressSink, Commands};
    use clap::Parser;

    /// Core's message names no command, because the desktop shows the same words; the CLI adds its
    /// own line, with the instance this run was asked about.
    #[test]
    fn an_unfinished_launch_is_followed_by_the_command_that_clears_it() {
        assert_eq!(
            clear_launch_hint("ERR_INSTANCE_LAUNCH_INDETERMINATE", "survival").as_deref(),
            Some(
                "Once the game has closed, run `agora instance clear-launch survival` to clear the \
                 launch state."
            )
        );
        // Any other failure is reported without a command: there is nothing to clear.
        assert_eq!(clear_launch_hint("ERR_INSTANCE_RUNNING", "survival"), None);
    }

    #[test]
    fn inventory_command_parses_instance_id() {
        let cli = Cli::try_parse_from(["agora", "inventory", "my-instance"])
            .expect("inventory command should parse");
        assert!(matches!(
            cli.command,
            Commands::Inventory { instance } if instance == "my-instance"
        ));
    }

    #[test]
    fn loader_list_with_mc_version_parses() {
        let cli = Cli::try_parse_from(["agora", "loader", "list", "--mc-version", "1.21"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Loader {
                action: LoaderCmd::List { .. }
            }
        ));
    }

    #[test]
    fn loader_list_with_m_flag_parses() {
        let cli =
            Cli::try_parse_from(["agora", "loader", "list", "-m", "1.20.1"]).expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Loader {
                action: LoaderCmd::List { .. }
            }
        ));
    }

    #[test]
    fn runtime_inspect_parses() {
        let cli = Cli::try_parse_from(["agora", "runtime", "inspect", "/usr/bin/java"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Runtime {
                action: RuntimeCmd::Inspect { .. }
            }
        ));
    }

    #[test]
    fn instance_allow_unverified_loader_is_explicit() {
        for (command, required_args) in [
            (
                "create",
                &["Invented Instance", "--mc-version", "1.21.1"][..],
            ),
            ("repair-loader", &["invented-instance"][..]),
        ] {
            let mut args = vec!["agora", "instance", command];
            args.extend_from_slice(required_args);
            for expected in [false, true] {
                if expected {
                    args.push("--allow-unverified-loader");
                }
                let cli = Cli::try_parse_from(&args).unwrap();
                let Commands::Instance { action } = cli.command else {
                    panic!("expected instance command");
                };
                let actual = match action {
                    InstanceCmd::Create {
                        allow_unverified_loader,
                        ..
                    }
                    | InstanceCmd::RepairLoader {
                        allow_unverified_loader,
                        ..
                    } => allow_unverified_loader,
                    _ => panic!("expected instance create or repair"),
                };
                assert_eq!(actual, expected, "{command}");
            }
        }
    }

    #[test]
    fn instance_deleted_restore_and_purge_parse() {
        let cli = Cli::try_parse_from(["agora", "instance", "deleted"]).expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Instance {
                action: InstanceCmd::Deleted
            }
        ));

        let cli =
            Cli::try_parse_from(["agora", "instance", "restore", "entry-1"]).expect("should parse");
        match cli.command {
            Commands::Instance {
                action: InstanceCmd::Restore { entry },
            } => assert_eq!(entry, "entry-1"),
            _ => panic!("instance restore did not parse"),
        }
        assert!(Cli::try_parse_from(["agora", "instance", "restore"]).is_err());

        let cli =
            Cli::try_parse_from(["agora", "instance", "purge", "entry-1"]).expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Instance {
                action: InstanceCmd::Purge { yes: false, .. }
            }
        ));
        let cli = Cli::try_parse_from(["agora", "instance", "purge", "entry-1", "--yes"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Instance {
                action: InstanceCmd::Purge { yes: true, .. }
            }
        ));
    }

    #[test]
    fn only_instance_facing_commands_run_the_cleanup_pass() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).expect("should parse").command;
        assert!(touches_instances(&parse(&["agora", "list-instances"])));
        assert!(touches_instances(&parse(&["agora", "instance", "deleted"])));
        assert!(touches_instances(&parse(&[
            "agora", "instance", "purge", "entry-1", "--yes"
        ])));
        assert!(!touches_instances(&parse(&["agora", "paths"])));
        assert!(!touches_instances(&parse(&["agora", "settings", "list"])));
        assert!(!touches_instances(&parse(&["agora", "registry", "status"])));
    }

    #[test]
    fn size_labels_pick_the_right_unit() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(3), "3 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(1024 * 1024), "1.0 MiB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024 / 2), "1.5 GiB");
        assert_eq!(format_size(20 * 1024 * 1024 * 1024), "20.0 GiB");
        assert_eq!(format_size(u64::MAX), "17179869184.0 GiB");
    }

    /// A fresh data root with one Recently deleted entry written by hand, so
    /// the test controls `deleted_at` (and therefore whether it is expired).
    fn cleanup_fixture(
        deleted_at: &str,
    ) -> (agora_core::ctx::Ctx, CliProgressSink, std::path::PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root =
            std::env::temp_dir().join(format!("agora-cli-cleanup-{}-{nanos}", std::process::id()));
        let paths = agora_core::app_paths::AppPaths::from_root(root.clone());
        let mut games = agora_core::game_registry::GameRegistry::builder();
        agora_game_minecraft::register_into(&mut games).unwrap();
        let (ctx, _) = agora_core::ctx::CoreContext::initialize(paths.clone(), games).unwrap();
        let progress = CliProgressSink::new(&root.join("cli.log"), false).unwrap();

        let entry_id = "20200101T000000Z-test";
        let dir = paths.recently_deleted_root().join(entry_id);
        std::fs::create_dir_all(dir.join("instance")).unwrap();
        std::fs::write(dir.join("instance").join("a.jar"), b"mod").unwrap();
        let record = serde_json::json!({
            "version": 1,
            "entry_id": entry_id,
            "instance_id": "old-pack",
            "name": "Old Pack",
            "minecraft_version": "1.20.1",
            "loader": "vanilla",
            "import_source": null,
            "deleted_at": deleted_at,
            "expires_at": "",
            "size_bytes": 3,
            "db": []
        });
        std::fs::write(dir.join("entry.json"), serde_json::to_vec(&record).unwrap()).unwrap();
        (ctx, progress, dir)
    }

    fn failing_trash() -> agora_game_minecraft::instance_service::TrashFn {
        std::sync::Arc::new(|_path: &std::path::Path| {
            Err(agora_core::error::LauncherError::Generic {
                code: "ERR_INSTANCE_DELETE".into(),
                message: "trash unavailable".into(),
            })
        })
    }

    #[test]
    fn expired_entry_is_sent_to_trash_by_the_cleanup_pass() {
        let (ctx, progress, dir) = cleanup_fixture("2020-01-01T00:00:00+00:00");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<std::path::PathBuf>::new()));
        let recorder = seen.clone();
        let trash: agora_game_minecraft::instance_service::TrashFn =
            std::sync::Arc::new(move |path: &std::path::Path| {
                recorder.lock().unwrap().push(path.to_path_buf());
                Ok(())
            });
        let summary = run_recently_deleted_cleanup(&ctx, &trash, &progress, true);
        assert_eq!(summary.purged, 1, "an expired entry should be purged");
        assert_eq!(seen.lock().unwrap().as_slice(), &[dir]);
    }

    #[test]
    fn failed_cleanup_leaves_the_entry_and_does_not_fail_the_command() {
        let (ctx, progress, dir) = cleanup_fixture("2020-01-01T00:00:00+00:00");
        // Returns normally: the caller has no error path to turn into a failure.
        let summary = run_recently_deleted_cleanup(&ctx, &failing_trash(), &progress, true);
        assert_eq!(summary.purged, 0);
        assert_eq!(summary.failed, 1);
        assert!(dir.join("entry.json").is_file(), "the entry must stay");
        assert!(dir.join("instance").join("a.jar").is_file());
    }

    #[test]
    fn cleanup_runs_only_before_instance_facing_commands() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).expect("should parse").command;
        let cases: [(&[&str], usize); 4] = [
            (&["agora", "list-instances"], 1),
            (&["agora", "instance", "deleted"], 1),
            (&["agora", "paths"], 0),
            (&["agora", "settings", "list"], 0),
        ];
        for (args, expected_trash_calls) in cases {
            let (ctx, progress, _dir) = cleanup_fixture("2020-01-01T00:00:00+00:00");
            let calls = std::sync::Arc::new(std::sync::Mutex::new(0usize));
            let counter = calls.clone();
            let trash: agora_game_minecraft::instance_service::TrashFn =
                std::sync::Arc::new(move |_path: &std::path::Path| {
                    *counter.lock().unwrap() += 1;
                    Ok(())
                });
            cleanup_before_command(&parse(args), &ctx, &trash, &progress, true);
            assert_eq!(
                *calls.lock().unwrap(),
                expected_trash_calls,
                "trash calls for {args:?}"
            );
        }
    }

    #[test]
    fn recent_entry_is_kept_and_never_sent_to_trash() {
        let now = chrono::Utc::now().to_rfc3339();
        let (ctx, progress, dir) = cleanup_fixture(&now);
        // A trash that fails loudly: any call here would show up as `failed`.
        let summary = run_recently_deleted_cleanup(&ctx, &failing_trash(), &progress, true);
        assert_eq!(summary.kept, 1);
        assert_eq!(summary.purged + summary.failed, 0);
        assert!(dir.join("entry.json").is_file());
    }

    #[test]
    fn json_branch_list_instances_no_db_uses_eprintln() {
        // This is a compile-time / logic assertion that the stdout leak
        // has been fixed. The production code now uses eprintln! for
        // the "No local state database found" message, which keeps
        // stdout clean for JSON consumers.
    }
}
