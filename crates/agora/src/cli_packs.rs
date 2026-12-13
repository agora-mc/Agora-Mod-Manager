//! `agora pack export|review|import`, `agora import launchers|plan|run` and
//! `agora backup ...`: thin adapters over the same core services the desktop uses.

use crate::cli_instances::wait_for_initial_snapshot;
use crate::{print_table, OutputFormat};
use agora_core::ctx::Ctx;
use agora_game_minecraft::agora_pack_import::{PackImportPlan, PlannedSource};
use agora_game_minecraft::launcher_import::{CandidateStatus, ImportCandidate, LauncherKind};
use agora_game_minecraft::launcher_import_service::{
    ImportSelection, LauncherImportPlan, LauncherImportService, PerItemOutcome,
};
use clap::{Args, Subcommand, ValueEnum};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub(crate) enum PackCmd {
    /// Export an instance as a .mrpack, an Agora pack, or a lockfile.
    Export(PackExportArgs),
    /// Show what importing a pack file would do and stage the reviewed copy.
    Review(PackReviewArgs),
    /// Import a pack file that `pack review` staged.
    Import(PackImportArgs),
    /// Review a pack manifest JSON file for merging into an existing instance, or install a
    /// content provider's modpack as a new instance (with --provider).
    Install {
        /// Path to the pack manifest JSON file (omit with --provider).
        #[arg(required_unless_present = "provider", conflicts_with = "provider")]
        path: Option<PathBuf>,
        /// Target instance ID (omit with --provider).
        #[arg(required_unless_present = "provider", conflicts_with = "provider")]
        instance: Option<String>,
        /// Content provider to install from, e.g. `modrinth`.
        #[arg(long, requires = "project")]
        provider: Option<String>,
        /// Project ID on that provider (with --provider).
        #[arg(long, requires = "provider")]
        project: Option<String>,
        /// Version ID on that provider (with --provider; omit to let the provider choose).
        #[arg(long, requires = "provider")]
        version: Option<String>,
        /// Name for the new instance (with --provider).
        #[arg(long, requires = "provider")]
        name: Option<String>,
        /// For this command, accept missing provider digests or pack archives outside the
        /// provider's declared download hosts.
        #[arg(long, requires = "provider")]
        allow_unverified: bool,
        #[command(flatten)]
        local: crate::cli_pack_merge::LocalArchiveFlags,
        #[command(flatten)]
        change: crate::cli_pack_merge::ChangeFlags,
    },
    /// List a curated registry pack's locked releases, newest first.
    Versions {
        /// Curated pack ID.
        pack: String,
    },
    /// Review a curated registry pack for merging into an existing instance.
    Curated {
        /// Curated pack ID.
        pack: String,
        /// Target instance ID.
        instance: String,
        #[arg(long, help = "Locked release to install (default: flexible recipe)")]
        release: Option<String>,
        #[command(flatten)]
        change: crate::cli_pack_merge::ChangeFlags,
    },
    /// Preview what a newer .mrpack would change in an instance. Changes nothing.
    ///
    /// This is the older name for `agora pack update <INSTANCE> <MEMBER> --file
    /// <MRPACK> --dry-run`, which prints the same review: it updates the base
    /// pack, and no other member.
    UpdatePreview {
        /// Target instance ID.
        instance: String,
        /// The newer .mrpack file.
        mrpack: PathBuf,
    },
    /// List, add, update, remove and detach the packs merged into an instance.
    #[command(flatten)]
    Merge(crate::cli_pack_merge::PackMergeCmd),
    #[command(flatten)]
    Parity(crate::cli_content_parity::PackParityCmd),
}

#[derive(Subcommand)]
pub(crate) enum LockfileCmd {
    /// Export a lockfile from the current state of an instance.
    Export {
        instance: String,
        #[arg(long = "out", short = 'o', help = "Write path (default: stdout)")]
        out: Option<PathBuf>,
    },
    /// Verify a lockfile's structure and content hash.
    Verify {
        /// Path to the lockfile JSON.
        path: PathBuf,
    },
    /// Repair an instance's lockfile by re-exporting.
    Repair {
        instance: String,
        #[arg(long = "out", short = 'o', help = "Write path (default: stdout)")]
        out: Option<PathBuf>,
    },
    /// Restore an instance so it matches a lockfile: install, replace and remove
    /// files until the instance is what the lockfile describes.
    Import {
        /// Path to the lockfile JSON.
        path: PathBuf,
        /// Instance to restore.
        instance: String,
        /// Restore without the health check that normally runs afterwards.
        #[arg(long)]
        skip_health_scan: bool,
    },
}

// ---------------------------------------------------------------------------
// pack export
// ---------------------------------------------------------------------------

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackExportFormat {
    /// Modrinth modpack (.mrpack); bundles files Modrinth does not host.
    Mrpack,
    /// Agora pack (.agora-pack.json); lists mods only.
    Agora,
    /// Reproduction lockfile (.json).
    Lockfile,
}

#[derive(Args)]
pub struct PackExportArgs {
    /// Instance to export.
    pub instance: String,
    #[arg(long, value_enum, help = "Export format")]
    pub format: PackExportFormat,
    #[arg(long = "out", short = 'o', help = "File to write")]
    pub out: PathBuf,
    #[arg(
        long,
        help = "Export even when some mods would be left out of the pack, without asking"
    )]
    pub yes: bool,
}

#[derive(Args)]
pub struct PackReviewArgs {
    /// A .mrpack or .agora-pack.json file.
    pub file: PathBuf,
}

#[derive(Args)]
pub struct PackImportArgs {
    /// The review id `agora pack review` printed.
    pub review_id: String,
    #[arg(
        long,
        help = "Name for the new instance (default: the pack's own name)"
    )]
    pub name: Option<String>,
    #[arg(
        long,
        help = "Import even though some files cannot be fetched; they are left out"
    )]
    pub import_anyway: bool,
    #[arg(
        long,
        help = "Install files that fail the hashes the pack lists, or that it lists none for \
                (Agora packs and .mrpack). Without it they are not installed and are printed"
    )]
    pub install_anyway: bool,
}

fn confirm(question: &str, refusal: &str) -> anyhow::Result<bool> {
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("{refusal}");
    }
    eprint!("{question} [y/N]: ");
    std::io::stderr().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(
        input.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn require_instance(data_dir: &Path, instance: &str) -> anyhow::Result<PathBuf> {
    let dir = agora_core::paths::instance_dir(data_dir, instance)?;
    if !dir.exists() {
        anyhow::bail!("Instance '{}' not found", instance);
    }
    Ok(dir)
}

pub async fn pack_export(
    args: PackExportArgs,
    data_dir: &Path,
    ctx: &Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    let instance_dir = require_instance(data_dir, &args.instance)?;
    let mut left_out: Vec<String> = Vec::new();
    let format_name = match args.format {
        PackExportFormat::Lockfile => {
            let lockfile = agora_game_minecraft::lockfile::build_from_instance(&instance_dir)
                .map_err(|e| anyhow::anyhow!("Failed to build lockfile: {e}"))?;
            let text = lockfile
                .to_pretty_json()
                .map_err(|e| anyhow::anyhow!("Failed to serialize lockfile: {e}"))?;
            std::fs::write(&args.out, text)
                .map_err(|e| anyhow::anyhow!("Failed to write lockfile: {e}"))?;
            "lockfile"
        }
        PackExportFormat::Mrpack | PackExportFormat::Agora => {
            let core_format = if args.format == PackExportFormat::Agora {
                "json"
            } else {
                "mrpack"
            };
            left_out = agora_game_minecraft::export_service::sourceless_mods_of_instance(
                ctx,
                &args.instance,
                core_format,
            )
            .await?;
            if !left_out.is_empty() && !args.yes {
                eprintln!(
                    "These mods have no catalog or Modrinth source, so a friend importing this pack cannot get them:"
                );
                for name in &left_out {
                    eprintln!("  {name}");
                }
                let refusal = format!(
                    "{} mod(s) would be missing for anyone importing this pack. Use --format mrpack to bundle them, or rerun with --yes to export anyway.",
                    left_out.len()
                );
                if !confirm("Export anyway?", &refusal)? {
                    anyhow::bail!("Export cancelled; nothing was written.");
                }
            }
            agora_game_minecraft::export_service::export_pack_of_instance(
                ctx,
                &args.instance,
                core_format,
                &args.out,
            )
            .await?;
            core_format
        }
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "status": "exported",
                "format": format_name,
                "path": args.out.display().to_string(),
                "modsWithoutSource": left_out,
            })
        );
    } else {
        println!("Exported {} to {}", format_name, args.out.display());
        if !left_out.is_empty() {
            println!(
                "Warning: {} mod(s) have no source and are missing from the pack: {}",
                left_out.len(),
                left_out.join(", ")
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// pack review / import
// ---------------------------------------------------------------------------

fn source_word(source: PlannedSource) -> &'static str {
    match source {
        PlannedSource::Curated => "catalog",
        PlannedSource::Modrinth => "modrinth",
        PlannedSource::CannotGet => "unavailable",
        PlannedSource::Download => "download",
        PlannedSource::Bundled => "bundled",
    }
}

fn print_plan(plan: &PackImportPlan) {
    println!("Pack: {}", plan.pack_name);
    println!(
        "  Minecraft {} on {} {}",
        plan.instance.minecraft_version, plan.instance.loader, plan.instance.loader_version
    );
    if plan.name_taken {
        println!(
            "  An instance named '{}' already exists. Suggested name: {}",
            plan.pack_name, plan.suggested_name
        );
    } else {
        println!("  Suggested name: {}", plan.suggested_name);
    }
    let rows: Vec<Vec<String>> = plan
        .entries
        .iter()
        .map(|entry| {
            vec![
                entry
                    .display_name
                    .clone()
                    .unwrap_or_else(|| entry.name.clone()),
                entry.content_type.clone(),
                source_word(entry.source).to_string(),
                entry.reason.clone().unwrap_or_default(),
            ]
        })
        .collect();
    print_table(&["Name", "Type", "Source", "Note"], &rows);
    for (title, lines) in [
        ("Left out", &plan.left_out),
        ("Problems (the import will refuse)", &plan.problems),
        (
            "Files that cannot be fetched (--import-anyway leaves them out)",
            &plan.soft_problems,
        ),
        ("Notes", &plan.notes),
    ] {
        if !lines.is_empty() {
            println!("{title}:");
            for line in lines {
                println!("  - {line}");
            }
        }
    }
}

pub async fn pack_review(
    args: PackReviewArgs,
    ctx: &Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    if !args.file.is_file() {
        anyhow::bail!("Pack file '{}' does not exist", args.file.display());
    }
    let path = args.file.to_string_lossy().into_owned();
    let plan = agora_game_minecraft::pack_file_import::plan_pack_file(ctx, &path)?;
    if !path.to_ascii_lowercase().ends_with(".mrpack") {
        // A .mrpack is staged by the review itself. Stage the Agora pack the
        // same way so the import runs on exactly the bytes reviewed.
        let (_, staged_sha, _) =
            agora_game_minecraft::import_service::ImportService::new(ctx.clone())
                .stage_for_review(&args.file)?;
        if !staged_sha.eq_ignore_ascii_case(&plan.file_sha256) {
            anyhow::bail!("The pack file changed while it was being reviewed. Review it again.");
        }
    }
    if json {
        let mut value = serde_json::to_value(&plan)?;
        value["reviewId"] = serde_json::Value::String(plan.file_sha256.clone());
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        print_plan(&plan);
        println!("Review id: {}", plan.file_sha256);
        if plan.problems.is_empty() {
            println!("Import it with: agora pack import {}", plan.file_sha256);
        } else {
            println!("This pack cannot be imported until the problems above are fixed.");
        }
    }
    Ok(())
}

pub async fn pack_import(
    args: PackImportArgs,
    ctx: &Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    let svc = agora_game_minecraft::import_service::ImportService::new(ctx.clone());
    let review_id = args.review_id.trim().to_ascii_lowercase();
    let staged = svc.take_reviewed_copy(Some(&review_id))?;
    let staged_path = staged.to_string_lossy().into_owned();
    // Re-plan the staged copy: hard problems always refuse, whatever the flags.
    let plan = agora_game_minecraft::pack_file_import::plan_pack_file(ctx, &staged_path)?;
    if !plan.problems.is_empty() {
        anyhow::bail!(
            "This pack cannot be imported:\n  - {}",
            plan.problems.join("\n  - ")
        );
    }
    if !plan.soft_problems.is_empty() && !args.import_anyway {
        anyhow::bail!(
            "Some files cannot be fetched:\n  - {}\nRerun with --import-anyway to import without them.",
            plan.soft_problems.join("\n  - ")
        );
    }
    let outcome = agora_game_minecraft::pack_file_import::import_pack_file(
        ctx,
        &staged_path,
        Some(&review_id),
        args.name.as_deref(),
        args.import_anyway,
        args.install_anyway,
        &|_instance_id: &str| ctx.progress_sink.clone(),
    )
    .await
    .map_err(|error| {
        if error.code() == "ERR_INSTANCE_EXISTS" {
            anyhow::anyhow!("{error} Re-run with --name \"<new name>\" to import it as a copy.")
        } else if error.code() == agora_game_minecraft::import::MRPACK_HASH_STOP_CODE {
            anyhow::anyhow!(
                "{error}\nRe-run `agora pack import {review_id} --install-anyway` to import it as it is."
            )
        } else {
            anyhow::Error::from(error)
        }
    })?;
    // A mod stopped on the pack's hash can still be installed with --install-anyway,
    // which needs the reviewed copy again, so keep it until nothing is waiting.
    let stopped_on_hash = outcome.report.as_ref().is_some_and(|report| {
        report.outcomes.iter().any(|o| {
            o.action == Some(agora_game_minecraft::agora_pack_import::PackNeedsAction::ConfirmHash)
        })
    });
    if !stopped_on_hash {
        svc.discard_reviewed_copy(&review_id);
    }
    wait_for_initial_snapshot(ctx, &outcome.instance_id)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&outcome)?);
    } else {
        println!("Imported: {}", outcome.instance_id);
        if let Some(report) = &outcome.report {
            println!(
                "  {} of {} mod(s) installed",
                report.installed, report.total
            );
            for outcome in &report.outcomes {
                use agora_game_minecraft::agora_pack_import::PackEntryStatus;
                let reason = outcome.reason.as_deref().unwrap_or("");
                match outcome.status {
                    PackEntryStatus::Installed if !reason.is_empty() => {
                        println!("  Note: {}: {reason}", outcome.name)
                    }
                    PackEntryStatus::Installed => {}
                    PackEntryStatus::Failed => {
                        println!("  Not installed: {}: {reason}", outcome.name)
                    }
                    PackEntryStatus::NeedsAction => {
                        println!("  Needs action, not installed: {}: {reason}", outcome.name)
                    }
                }
            }
            for warning in &report.warnings {
                println!("  Note: {warning}");
            }
            if stopped_on_hash {
                println!(
                    "  To install the mods that differ from the pack's hash, trust the pack and run: \
                     agora pack import {review_id} --name \"<new name>\" --install-anyway \
                     (this makes a second instance)"
                );
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// import launchers | plan | run
// ---------------------------------------------------------------------------

#[derive(Subcommand)]
pub enum ImportCmd {
    /// Detect Prism, CurseForge and Modrinth instances that can be imported.
    Launchers {
        #[arg(long, help = "Also look in this launcher data folder")]
        root: Option<PathBuf>,
    },
    /// Show what importing launcher instances would do. Writes nothing.
    Plan(LauncherSelectArgs),
    /// Import launcher instances. Items commit independently.
    Run {
        #[command(flatten)]
        select: LauncherSelectArgs,
        #[arg(long, help = "Only run if the plan still has this fingerprint")]
        fingerprint: Option<String>,
    },
}

#[derive(Args)]
pub struct LauncherSelectArgs {
    /// Instance keys from `agora import launchers`, optionally `prism:KEY`,
    /// `curseforge:KEY` or `modrinth:KEY` when the key alone is ambiguous.
    #[arg(required = true)]
    pub sources: Vec<String>,
    #[arg(long, help = "Also look in this launcher data folder")]
    pub root: Option<PathBuf>,
    #[arg(long, help = "Name for the imported instance (one source only)")]
    pub name: Option<String>,
    #[arg(long, help = "Do not copy the source's memory/JVM/Java settings")]
    pub no_settings: bool,
}

fn kind_word(kind: LauncherKind) -> &'static str {
    match kind {
        LauncherKind::Prism => "prism",
        LauncherKind::CurseForge => "curseforge",
        LauncherKind::Modrinth => "modrinth",
    }
}

fn status_word(status: &CandidateStatus) -> String {
    match status {
        CandidateStatus::Ready => "ready".into(),
        CandidateStatus::NeedsReview => "needs review".into(),
        CandidateStatus::Unsupported { reasons } => format!("unsupported: {}", reasons.join("; ")),
    }
}

pub async fn run_import(
    action: ImportCmd,
    ctx: &Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        ImportCmd::Launchers { root } => {
            let discovery = LauncherImportService::new(ctx.clone()).discover(root);
            if json {
                println!("{}", serde_json::to_string_pretty(&discovery)?);
                return Ok(());
            }
            let candidates = discovery.all_candidates();
            if candidates.is_empty() {
                println!("No importable launcher instances found.");
                return Ok(());
            }
            let rows: Vec<Vec<String>> = candidates
                .iter()
                .map(|c| {
                    vec![
                        format!("{}:{}", kind_word(c.launcher), c.source_key),
                        c.display_name.clone(),
                        status_word(&c.status),
                    ]
                })
                .collect();
            print_table(&["Key", "Name", "Status"], &rows);
        }
        ImportCmd::Plan(select) => {
            let (_, plan) = build_plan(ctx, &select)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&plan)?);
            } else {
                print_launcher_plan(&plan);
            }
        }
        ImportCmd::Run {
            select,
            fingerprint,
        } => {
            let (service, plan) = build_plan(ctx, &select)?;
            if let Some(expected) = fingerprint {
                if !plan.batch_fingerprint.eq_ignore_ascii_case(expected.trim()) {
                    anyhow::bail!(
                        "The plan changed since it was reviewed (now {}). Run `agora import plan` again.",
                        plan.batch_fingerprint
                    );
                }
            }
            let mut blockers: Vec<String> = plan.batch_blockers.clone();
            for item in &plan.items {
                for blocker in &item.blockers {
                    blockers.push(format!("{}: {blocker}", item.destination_name));
                }
            }
            if !blockers.is_empty() {
                anyhow::bail!("Cannot import:\n  - {}", blockers.join("\n  - "));
            }
            let result = service.execute(plan).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            }
            let mut failed = 0;
            for outcome in &result.outcomes {
                match outcome {
                    PerItemOutcome::Imported {
                        instance_id,
                        warnings,
                    } if !json => {
                        println!("Imported: {instance_id}");
                        for warning in warnings {
                            println!("  Note: {warning}");
                        }
                    }
                    PerItemOutcome::Updated {
                        instance_id,
                        warnings,
                    } if !json => {
                        println!("Updated: {instance_id}");
                        for warning in warnings {
                            println!("  Note: {warning}");
                        }
                    }
                    PerItemOutcome::Skipped { reason } if !json => println!("Skipped: {reason}"),
                    PerItemOutcome::Cancelled { reason } if !json => {
                        println!("Cancelled: {reason}")
                    }
                    PerItemOutcome::Failed { error, .. } => {
                        failed += 1;
                        if !json {
                            println!("Failed: {error}");
                        }
                    }
                    _ => {}
                }
            }
            if failed > 0 {
                anyhow::bail!("{failed} item(s) failed to import");
            }
        }
    }
    Ok(())
}

fn find_candidate<'a>(
    candidates: &[&'a ImportCandidate],
    source: &str,
) -> anyhow::Result<&'a ImportCandidate> {
    let (kind, key) = match source.split_once(':') {
        Some((prefix, key))
            if matches!(
                prefix.to_ascii_lowercase().as_str(),
                "prism" | "curseforge" | "modrinth"
            ) =>
        {
            (Some(prefix.to_ascii_lowercase()), key)
        }
        _ => (None, source),
    };
    let matches: Vec<&&ImportCandidate> = candidates
        .iter()
        .filter(|c| {
            c.source_key == key && kind.as_deref().is_none_or(|k| k == kind_word(c.launcher))
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok(**one),
        [] => anyhow::bail!("No launcher instance '{source}'. Run `agora import launchers`."),
        many => anyhow::bail!(
            "'{source}' matches {} launchers; use one of: {}",
            many.len(),
            many.iter()
                .map(|c| format!("{}:{}", kind_word(c.launcher), c.source_key))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn build_plan(
    ctx: &Ctx,
    select: &LauncherSelectArgs,
) -> anyhow::Result<(LauncherImportService, LauncherImportPlan)> {
    if select.name.is_some() && select.sources.len() != 1 {
        anyhow::bail!("--name can only be used with one source");
    }
    let service = LauncherImportService::new(ctx.clone());
    let discovery = service.discover(select.root.clone());
    let candidates = discovery.all_candidates();
    let mut selections = Vec::new();
    for source in &select.sources {
        let candidate = find_candidate(&candidates, source)?;
        selections.push(ImportSelection {
            source_key: candidate.source_key.clone(),
            launcher_kind: candidate.launcher,
            installation_key: candidate.launcher_installation_key.clone(),
            destination_name: select.name.clone(),
            preserve_settings: !select.no_settings,
        });
    }
    let plan = service.plan(selections)?;
    Ok((service, plan))
}

fn print_launcher_plan(plan: &LauncherImportPlan) {
    let rows: Vec<Vec<String>> = plan
        .items
        .iter()
        .map(|item| {
            vec![
                item.destination_name.clone(),
                format!("{:?}", item.action).to_ascii_lowercase(),
                item.total_files.to_string(),
                item.total_bytes.to_string(),
            ]
        })
        .collect();
    print_table(&["Becomes", "Action", "Files", "Bytes"], &rows);
    for item in &plan.items {
        for warning in &item.warnings {
            println!("Warning ({}): {warning}", item.destination_name);
        }
        for blocker in &item.blockers {
            println!("Blocked ({}): {blocker}", item.destination_name);
        }
    }
    for blocker in &plan.batch_blockers {
        println!("Blocked: {blocker}");
    }
    println!("Plan fingerprint: {}", plan.batch_fingerprint);
}

// ---------------------------------------------------------------------------
// backup
// ---------------------------------------------------------------------------

#[derive(Subcommand)]
pub enum BackupCmd {
    /// Write a snapshot of an instance to a folder as one self-contained zip.
    Export {
        instance: String,
        #[arg(long = "out", short = 'o', help = "Folder to write the backup into")]
        out: PathBuf,
        #[arg(long, help = "Snapshot to export (default: take a new one now)")]
        snapshot: Option<String>,
        #[arg(
            long,
            help = "Include the mod bytes. Without this the backup holds the instance's state and each item's hash and source, so a setup of tens of GB stays small"
        )]
        with_bytes: bool,
    },
    /// Read a backup zip into an instance as a restorable snapshot. The live
    /// instance is not changed; restore it with `agora snapshots restore`.
    Import {
        file: PathBuf,
        #[arg(
            long,
            help = "Instance to add the snapshot to (default: the backup's own)"
        )]
        instance: Option<String>,
        #[arg(
            long,
            help = "Fetch content objects the backup does not carry, through the hash-checked catalog download path. Off by default because it can download a lot"
        )]
        fetch_missing: bool,
    },
    /// Delete old snapshots beyond a retention limit.
    Prune {
        instance: String,
        #[arg(long, default_value_t = 10, help = "Newest snapshots to keep")]
        keep: u32,
        #[arg(long, help = "Delete without asking")]
        yes: bool,
    },
}

pub async fn run_backup(
    action: BackupCmd,
    data_dir: &Path,
    ctx: &Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        BackupCmd::Export {
            instance,
            out,
            snapshot,
            with_bytes,
        } => {
            let instance_dir = require_instance(data_dir, &instance)?;
            let game = agora_core::game_instance::get(ctx, &instance)?;
            if let Some(_record) = game {
                let snapshot_id = match snapshot {
                    Some(id) => id,
                    None => {
                        agora_core::snapshot_service::SnapshotService::new(ctx.clone())
                            .create(&instance, Some("backup export"))
                            .map_err(|e| anyhow::anyhow!("{e}"))?
                            .id
                    }
                };
                if with_bytes {
                    let bytes = agora_core::backup::game_instance_backup_content_bytes(
                        ctx,
                        &instance,
                        &snapshot_id,
                    )?;
                    eprintln!(
                        "Including the mod bytes: {bytes} bytes ({:.1} MB). Without --with-bytes the backup would hold only the state and each item's hash and source.",
                        bytes as f64 / 1_000_000.0
                    );
                }
                std::fs::create_dir_all(&out)?;
                let path = agora_core::backup::export_game_instance_backup(
                    ctx,
                    &instance,
                    &snapshot_id,
                    &out,
                    with_bytes,
                )
                .await?;
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"status": "exported", "instanceId": instance, "snapshotId": snapshot_id, "path": path, "withBytes": with_bytes})
                    );
                } else {
                    println!("Backed up '{instance}' (snapshot {snapshot_id}) to {path}");
                }
            } else {
                let snapshot_id = match snapshot {
                    Some(id) => id,
                    None => {
                        agora_core::snapshot::create_snapshot_with_origin(
                            &instance_dir,
                            Some("backup export"),
                            agora_game_minecraft::snapshot_scope::tracked_entries(),
                            agora_core::snapshot::SnapshotOrigin::User,
                        )
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                        .id
                    }
                };
                std::fs::create_dir_all(&out)?;
                let path = agora_core::backup::export_instance_backup(
                    ctx,
                    &instance,
                    &snapshot_id,
                    &out,
                    agora_game_minecraft::snapshot_scope::tracked_entries(),
                )
                .await?;
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"status": "exported", "instanceId": instance, "snapshotId": snapshot_id, "path": path})
                    );
                } else {
                    println!("Backed up '{instance}' (snapshot {snapshot_id}) to {path}");
                }
            }
        }
        BackupCmd::Import {
            file,
            instance,
            fetch_missing,
        } => {
            let instance = match instance {
                Some(id) => id,
                None => agora_core::backup::backup_artifact_instance_id(&file)?,
            };
            if fetch_missing {
                let preview = agora_core::backup::preview_backup_import(ctx, &instance, &file)?;
                if !preview.missing_items.is_empty() {
                    eprintln!(
                        "Fetching {} missing content item(s), {} object(s), {} bytes before importing: {}",
                        preview.missing_items.len(),
                        preview.missing_objects,
                        preview.missing_bytes,
                        preview.missing_items.join(", ")
                    );
                }
            }
            let snapshot = agora_core::backup::import_instance_backup_fetching(
                ctx,
                &instance,
                &file,
                fetch_missing,
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
            } else {
                println!(
                    "Imported backup into '{instance}' as snapshot {}. Restore it with: agora snapshots restore {instance} {}",
                    snapshot.id, snapshot.id
                );
            }
        }
        BackupCmd::Prune {
            instance,
            keep,
            yes,
        } => {
            require_instance(data_dir, &instance)?;
            let policy = agora_core::backup::BackupRetentionPolicy::keep_last(keep);
            let doomed = agora_core::backup::preview_instance_retention(ctx, &instance, &policy)?;
            let (removed, collection) = if doomed.is_empty() {
                (Vec::new(), None)
            } else {
                if !yes {
                    eprintln!("These snapshots would be deleted:");
                    for id in &doomed {
                        eprintln!("  {id}");
                    }
                    let refusal = format!(
                        "Pruning {} snapshot(s) of '{instance}' needs confirmation. Rerun with --yes once the person using this computer has agreed.",
                        doomed.len()
                    );
                    if !confirm("Delete them?", &refusal)? {
                        anyhow::bail!("Prune cancelled; nothing was deleted.");
                    }
                }
                agora_core::backup::apply_instance_retention_with_report(ctx, &instance, policy)
                    .await?
            };
            if json {
                println!(
                    "{}",
                    serde_json::json!({"status": "pruned", "instanceId": instance, "removed": removed, "collection": collection.map(|report| report.outcome())})
                );
            } else {
                println!("Removed {} snapshot(s) from '{instance}'", removed.len());
                if let Some(report) = collection {
                    println!("{}", report.summary());
                }
            }
        }
    }
    Ok(())
}

/// `agora pack update-preview <INSTANCE> <MRPACK>`: the older name for
/// `agora pack update <INSTANCE> <MEMBER> --file <MRPACK> --dry-run`, whose own
/// review it prints, because it is that command (MASTER_SPEC 34.7).
///
/// The base member is the one the legacy three-way merge compared against: the
/// instance's own pack baseline (§34.3). An instance with no base — no pack at
/// all, or only packs the player added — previews what `pack update
/// <INSTANCE> <MRPACK>` does there, which is `pack add` of the archive.
async fn pack_update_preview(
    ctx: &Ctx,
    instance: &str,
    mrpack: PathBuf,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let dir = ctx.paths.instance_dir(instance)?;
    if !dir.is_dir() {
        anyhow::bail!("Instance '{instance}' not found");
    }
    let base = {
        let conn = ctx.db_read_only()?;
        agora_core::pack_state::read_instance(&dir, &conn, instance)?
            .members
            .into_iter()
            .find(|member| member.role == agora_core::pack_state::PackRole::Base)
            .map(|member| member.member_id)
    };
    let mut update = crate::cli_pack_merge::UpdateArgs {
        release: None,
        instance: instance.to_string(),
        members: Vec::new(),
        file: None,
        allow_unverified: false,
        local: Default::default(),
        change: crate::cli_pack_merge::ChangeFlags {
            dry_run: true,
            ..Default::default()
        },
    };
    match base {
        Some(base) => {
            update.members = vec![base];
            update.file = Some(mrpack);
        }
        None => update.members = vec![mrpack.display().to_string()],
    }
    Box::pin(crate::cli_pack_merge::run(
        crate::cli_pack_merge::PackMergeCmd::Update(update),
        ctx,
        output_fmt,
    ))
    .await
}

pub(crate) async fn run_pack_command(
    action: PackCmd,
    data_dir: &Path,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        PackCmd::Export(args) => pack_export(args, data_dir, ctx, output_fmt).await?,
        PackCmd::Parity(action) => {
            Box::pin(crate::cli_content_parity::run_pack(action, ctx, output_fmt)).await?
        }
        PackCmd::Review(args) => pack_review(args, ctx, output_fmt).await?,
        PackCmd::Import(args) => pack_import(args, ctx, output_fmt).await?,
        PackCmd::Install {
            provider: Some(provider),
            project: Some(project),
            version,
            name,
            allow_unverified,
            local,
            change,
            ..
        } => {
            if local != Default::default() || change != Default::default() {
                anyhow::bail!("Merge flags require a manifest path and an existing instance.");
            }
            crate::cli_govniche::install_provider_pack(
                ctx,
                &provider,
                &project,
                version.as_deref(),
                name.as_deref(),
                allow_unverified,
                json,
            )
            .await?;
        }
        PackCmd::Install {
            path: Some(path),
            instance: Some(instance),
            local,
            change,
            ..
        } => {
            crate::cli_pack_merge::add_local(ctx, &instance, path, true, &local, &change, json)
                .await?;
        }
        PackCmd::Install { .. } => {
            anyhow::bail!(
                "Give a pack manifest path and an instance, or --provider with --project."
            );
        }
        PackCmd::Versions { pack } => {
            let releases = agora_game_minecraft::curated_pack::CuratedPackService::new(ctx.clone())
                .versions(&pack)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&releases)?);
            } else if releases.is_empty() {
                println!("'{pack}' has no locked releases; it installs in flexible mode only.");
            } else {
                let rows: Vec<Vec<String>> = releases
                    .iter()
                    .map(|release| {
                        vec![
                            release.version.clone(),
                            release.minecraft_version.clone(),
                            format!("{} {}", release.loader, release.loader_version),
                        ]
                    })
                    .collect();
                print_table(&["Release", "Minecraft", "Loader"], &rows);
            }
        }
        PackCmd::Curated {
            pack,
            instance,
            release,
            change,
        } => {
            use agora_game_minecraft::pack_service::CatalogSelection;
            let selection = release.map_or(CatalogSelection::Recipe, CatalogSelection::Release);
            crate::cli_pack_merge::add_catalog(
                ctx,
                &instance,
                pack,
                selection,
                crate::cli_pack_merge::CatalogSource::default(),
                &change,
                json,
            )
            .await?;
        }
        PackCmd::UpdatePreview { instance, mrpack } => {
            pack_update_preview(ctx, &instance, mrpack, output_fmt).await?
        }
        PackCmd::Merge(action) => {
            Box::pin(crate::cli_pack_merge::run(action, ctx, output_fmt)).await?
        }
    }
    Ok(())
}

pub(crate) async fn run_import_file_or_url(
    path: Option<PathBuf>,
    url: Option<String>,
    symlink_saves: bool,
    name: Option<String>,
    ctx: &Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    let svc = agora_game_minecraft::import_service::ImportService::new(ctx.clone());
    if let Some(url) = url {
        if symlink_saves {
            anyhow::bail!("--symlink-saves is not supported for URL imports");
        }
        let result = svc.run_mrpack_url(&url).await?;
        wait_for_initial_snapshot(ctx, &result.instance_id)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&result)?);
        } else {
            println!("Imported: {} ({} mods)", result.name, result.imported_mods);
        }
        return Ok(());
    }
    let path = path.expect("clap requires either path or --url");
    if !path.exists() {
        anyhow::bail!("Path '{}' does not exist", path.display());
    }
    let import_source = if path.is_dir() {
        agora_game_minecraft::import_service::ImportSource::Directory(path)
    } else {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        match ext {
            "mrpack" => agora_game_minecraft::import_service::ImportSource::mrpack(path),
            "zip" => agora_game_minecraft::import_service::ImportSource::PrismZip(path),
            _ => anyhow::bail!("Unsupported file type '.{ext}'. Use .mrpack, .zip, or a directory"),
        }
    };
    let request = agora_game_minecraft::import_service::ImportRequest {
        source: import_source,
        symlink_saves,
    };
    let result = svc
        .run_import_named(
            request,
            name,
            ctx.progress_sink.clone(),
            agora_core::event_sink::CancellationToken::new(),
        )
        .await
        .map_err(|error| {
            if error.code() == "ERR_INSTANCE_EXISTS" {
                anyhow::anyhow!("{error} Re-run with --name \"<new name>\" to import it as a copy.")
            } else {
                anyhow::Error::from(error)
            }
        })?;
    wait_for_initial_snapshot(ctx, &result.instance_id)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("Imported: {} ({} mods)", result.name, result.imported_mods);
    }
    Ok(())
}

pub(crate) async fn run_export(
    instance: String,
    dest: PathBuf,
    world: Option<String>,
    allow_unverified_loader: bool,
    data_dir: &Path,
    ctx: &Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
    if !instance_dir.exists() {
        anyhow::bail!("Instance '{}' not found", instance);
    }
    std::fs::create_dir_all(&dest)
        .map_err(|e| anyhow::anyhow!("Cannot create destination '{}': {}", dest.display(), e))?;
    let result = agora_game_minecraft::server_export::export_ready_server(
        ctx,
        &instance,
        &dest,
        world.as_deref(),
        allow_unverified_loader,
    )
    .await
    .map_err(|e| anyhow::anyhow!("Export failed: {e}"))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!(
            "Exported {} mods ({} server, {} client-only removed) to {}",
            result.total_mods,
            result.server_mods,
            result.removed_client_only.len(),
            dest.display()
        );
        if let Some(world) = &result.world {
            println!("World: {world}");
        }
        if let Some(artifact) = &result.loader_artifact {
            println!("Loader: {artifact}");
        }
        if result.start_scripts_created {
            println!("Start: start.bat (Windows) or ./start.sh (Linux/macOS)");
        }
        println!("Accept the EULA in eula.txt before the first start.");
        for note in &result.notes {
            println!("Note: {note}");
        }
    }
    Ok(())
}

pub(crate) async fn run_lockfile_command(
    action: LockfileCmd,
    data_dir: &Path,
    ctx: &Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    match action {
        LockfileCmd::Export {
            instance,
            out: output,
        } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let lockfile = agora_game_minecraft::lockfile::build_from_instance(&instance_dir)
                .map_err(|e| anyhow::anyhow!("Failed to build lockfile: {e}"))?;
            let lockfile_json = lockfile
                .to_pretty_json()
                .map_err(|e| anyhow::anyhow!("Failed to serialize lockfile: {e}"))?;
            match output {
                Some(path) => {
                    std::fs::write(&path, &lockfile_json)
                        .map_err(|e| anyhow::anyhow!("Failed to write lockfile: {e}"))?;
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({"status": "exported", "path": path.display().to_string()})
                        );
                    } else {
                        println!("Exported lockfile to {}", path.display());
                    }
                }
                None => {
                    println!("{lockfile_json}");
                }
            }
        }
        LockfileCmd::Verify { path } => {
            let json_text = std::fs::read_to_string(&path)
                .map_err(|e| anyhow::anyhow!("Cannot read '{}': {}", path.display(), e))?;
            match agora_game_minecraft::lockfile::InstanceLockfile::parse_and_validate(&json_text) {
                Ok(lockfile) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "status": "valid",
                                "instance": lockfile.instance.name,
                                "artifacts": lockfile.artifacts.len(),
                                "schemaVersion": lockfile.schema_version,
                            })
                        );
                    } else {
                        println!("Lockfile is valid");
                        println!(
                            "  Instance: {} {} ({}/{})",
                            lockfile.instance.name,
                            lockfile.instance.minecraft_version,
                            lockfile.instance.loader,
                            lockfile.instance.loader_version
                        );
                        println!("  Artifacts: {}", lockfile.artifacts.len());
                        println!("  Schema:   v{}", lockfile.schema_version);
                        if lockfile.signature.is_some() {
                            println!("  Signed:   yes");
                        }
                    }
                }
                Err(e) => {
                    if json {
                        eprintln!(
                            "{}",
                            serde_json::json!({
                                "status": "invalid",
                                "error": e,
                            })
                        );
                    } else {
                        eprintln!("Lockfile is invalid: {e}");
                    }
                    anyhow::bail!("Lockfile verification failed: {e}");
                }
            }
        }
        LockfileCmd::Repair {
            instance,
            out: output,
        } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            // Repair re-exports the lockfile from the current state.
            let lockfile = agora_game_minecraft::lockfile::build_from_instance(&instance_dir)
                .map_err(|e| anyhow::anyhow!("Failed to rebuild lockfile: {e}"))?;
            let lockfile_json = lockfile
                .to_pretty_json()
                .map_err(|e| anyhow::anyhow!("Failed to serialize lockfile: {e}"))?;
            match output {
                Some(path) => {
                    std::fs::write(&path, &lockfile_json)
                        .map_err(|e| anyhow::anyhow!("Failed to write lockfile: {e}"))?;
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({"status": "repaired", "path": path.display().to_string()})
                        );
                    } else {
                        println!("Repaired lockfile written to {}", path.display());
                    }
                }
                None => {
                    println!("{lockfile_json}");
                }
            }
        }
        LockfileCmd::Import {
            path,
            instance,
            skip_health_scan,
        } => {
            let instance_dir = agora_core::paths::instance_dir(data_dir, &instance)?;
            if !instance_dir.exists() {
                anyhow::bail!("Instance '{}' not found", instance);
            }
            let json_text = std::fs::read_to_string(&path)
                .map_err(|e| anyhow::anyhow!("Cannot read '{}': {}", path.display(), e))?;
            let lockfile =
                agora_game_minecraft::lockfile::InstanceLockfile::parse_and_validate(&json_text)
                    .map_err(|e| anyhow::anyhow!("Invalid lockfile: {e}"))?;

            // The same transaction the desktop runs: one recovery snapshot, one
            // verified install, then the lockfile's metadata and health gate.
            let report = agora_game_minecraft::lockfile_service::restore_instance(
                ctx,
                &instance,
                &lockfile,
                &crate::cli_mods::SilentReporter,
                Some(ctx.paths.registry_db().as_path()),
                agora_game_minecraft::install_pipeline::RequestSource::CLI,
                skip_health_scan,
            )
            .await?;

            let failure = match &report.outcome {
                agora_game_minecraft::install_pipeline::InstallOutcome::Success { .. } => None,
                agora_game_minecraft::install_pipeline::InstallOutcome::HealthRollback {
                    health_report,
                    snapshot_id,
                    ..
                } => Some(format!(
                    "The restored instance has {} health problem(s) and was put back as it was. Recovery snapshot {} is still there.",
                    health_report.blockers.len(),
                    snapshot_id
                )),
                agora_game_minecraft::install_pipeline::InstallOutcome::Cancelled { phase, .. } => {
                    Some(format!("The restore was cancelled during {phase}."))
                }
                agora_game_minecraft::install_pipeline::InstallOutcome::Failed {
                    error,
                    rollback_performed,
                    ..
                } => Some(if *rollback_performed {
                    format!("The restore failed and was undone: {error}")
                } else {
                    format!("The restore failed: {error}")
                }),
            };
            let snapshot_id = match &report.outcome {
                agora_game_minecraft::install_pipeline::InstallOutcome::Success {
                    snapshot_id,
                    ..
                } => Some(snapshot_id.as_str()),
                _ => None,
            };

            if json {
                let value = serde_json::json!({
                    "status": if failure.is_some() {
                        "failed"
                    } else if report.already_in_sync {
                        "in_sync"
                    } else {
                        "restored"
                    },
                    "instance": instance,
                    "alreadyInSync": report.already_in_sync,
                    "installed": report.installed,
                    "removed": report.removed,
                    "disabled": report.disabled,
                    "snapshotId": snapshot_id,
                    "outcome": report.outcome,
                    "error": failure,
                });
                if let Some(reason) = &failure {
                    eprintln!("{}", serde_json::to_string_pretty(&value)?);
                    anyhow::bail!("{}", reason);
                }
                println!("{}", serde_json::to_string_pretty(&value)?);
                return Ok(());
            }

            if let Some(reason) = failure {
                anyhow::bail!("{}", reason);
            }
            if report.already_in_sync {
                println!(
                    "Instance '{}' already matches the lockfile; no files were changed.",
                    instance
                );
                return Ok(());
            }
            println!("Restored instance '{}' to match the lockfile.", instance);
            print_lockfile_changes(&report);
            if let Some(snapshot_id) = snapshot_id {
                println!(
                    "  Recovery snapshot: {snapshot_id} (undo with `agora snapshots restore {instance} {snapshot_id}`)"
                );
            }
        }
    }
    Ok(())
}

/// Say what a restore changed, one file per line, grouped by what happened to
/// it. Only the groups that have something in them are printed.
fn print_lockfile_changes(report: &agora_game_minecraft::lockfile_service::LockfileRestoreReport) {
    for (heading, files) in [
        ("Installed", &report.installed),
        ("Removed", &report.removed),
        ("Kept switched off", &report.disabled),
    ] {
        if files.is_empty() {
            continue;
        }
        println!(
            "  {heading}: {} file{}",
            files.len(),
            if files.len() == 1 { "" } else { "s" }
        );
        for file in files {
            println!("    {file}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn pack_install_parses() {
        let cli = Cli::try_parse_from([
            "agora",
            "pack",
            "install",
            "/path/to/pack.json",
            "my-instance",
        ])
        .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Pack {
                action: PackCmd::Install { .. }
            }
        ));
    }

    #[test]
    fn pack_curated_parses_release_and_flexible() {
        let cli = Cli::try_parse_from([
            "agora",
            "pack",
            "curated",
            "optimized-survival",
            "my-instance",
            "--release",
            "1.0.0",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Pack {
                action: PackCmd::Curated {
                    release, change, ..
                },
            } => {
                assert_eq!(release.as_deref(), Some("1.0.0"));
                assert!(!change.dry_run);
            }
            _ => panic!("expected pack curated"),
        }

        let cli = Cli::try_parse_from([
            "agora",
            "pack",
            "curated",
            "optimized-survival",
            "my-instance",
            "--dry-run",
        ])
        .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Pack {
                action: PackCmd::Curated {
                    release: None,
                    change: crate::cli_pack_merge::ChangeFlags { dry_run: true, .. },
                    ..
                }
            }
        ));
    }

    #[test]
    fn export_parses() {
        let cli = Cli::try_parse_from(["agora", "export", "my-instance", "/path/to/dest"])
            .expect("should parse");
        assert!(matches!(cli.command, Commands::Export { .. }));
    }

    #[test]
    fn lockfile_export_parses() {
        let cli = Cli::try_parse_from(["agora", "lockfile", "export", "my-instance"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Lockfile {
                action: LockfileCmd::Export { .. }
            }
        ));
    }

    #[test]
    fn lockfile_export_with_output_parses() {
        let cli = Cli::try_parse_from([
            "agora",
            "lockfile",
            "export",
            "my-instance",
            "--out",
            "lockfile.json",
        ])
        .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Lockfile {
                action: LockfileCmd::Export { .. }
            }
        ));
    }

    #[test]
    fn lockfile_verify_parses() {
        let cli = Cli::try_parse_from(["agora", "lockfile", "verify", "lockfile.json"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Lockfile {
                action: LockfileCmd::Verify { .. }
            }
        ));
    }

    #[test]
    fn lockfile_repair_parses() {
        let cli = Cli::try_parse_from(["agora", "lockfile", "repair", "my-instance"])
            .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Lockfile {
                action: LockfileCmd::Repair { .. }
            }
        ));
    }

    #[test]
    fn lockfile_import_parses() {
        let cli = Cli::try_parse_from([
            "agora",
            "lockfile",
            "import",
            "lockfile.json",
            "my-instance",
        ])
        .expect("should parse");
        assert!(matches!(
            cli.command,
            Commands::Lockfile {
                action: LockfileCmd::Import { .. }
            }
        ));
    }
}
