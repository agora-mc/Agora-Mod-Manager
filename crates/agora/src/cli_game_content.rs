use clap::Subcommand;
use std::path::PathBuf;

use crate::cli_instances::format_size;
use crate::exit_code_from_launcher_error;

#[derive(Subcommand)]
pub(crate) enum ContentCmd {
    /// Add an archive or folder to the content store.
    Add {
        /// Path to the zip, 7z or RAR archive, or a folder.
        path: PathBuf,
        /// Optional name for the content item.
        #[arg(long)]
        name: Option<String>,
        /// Import the entries that can be written and list the ones left out, instead of refusing
        /// the whole archive. An entry whose name a disk cannot hold (a Windows reserved name, a
        /// trailing dot or space, two names one case-insensitive disk stores as one) stops the
        /// import by default, and the refusal names every offending entry and why.
        #[arg(long)]
        without_unwritable_names: bool,
    },
    /// List all items in the content store.
    List,
    /// List items no instance uses, with their size.
    Unused,
    /// Fill missing descriptions, titles, versions, pages and icons from Modrinth.
    FillDetails,
    /// Show files in a content item.
    Show {
        /// Item ID or unique prefix.
        item: String,
    },
    /// Verify integrity of content items.
    Verify {
        /// Item ID or unique prefix to verify (verifies all items if omitted).
        item: Option<String>,
        /// Run full verification (re-hash all objects).
        #[arg(long)]
        full: bool,
    },
    /// Remove an item from the content store.
    Remove {
        /// Item ID or unique prefix to remove.
        item: String,
        /// Remove it even when a snapshot manifest cannot be read. Each ignored snapshot is
        /// named on stderr. Its objects may be reclaimed, so the snapshot may not restore.
        #[arg(long)]
        ignore_unreadable_snapshots: bool,
    },
    /// Move the old `snapshot-objects` store into the content store, re-hashing every object.
    Migrate {
        /// Set a migration journal that cannot be read aside and walk the old store again.
        #[arg(long)]
        restart: bool,
    },
    /// Reclaim unreferenced objects from `content/objects` only. The migration moves the old
    /// `snapshot-objects` store.
    Gc {
        /// Free objects even when a snapshot manifest cannot be read. Each ignored snapshot is
        /// named on stderr. Its objects may be reclaimed, so the snapshot may not restore.
        #[arg(long)]
        ignore_unreadable_snapshots: bool,
    },
    /// Show or change whether instances share mod files, and optionally convert existing ones.
    Share {
        /// Share file bytes between instances as hard links (saves space, files cannot be edited).
        #[arg(long, conflicts_with = "off")]
        on: bool,
        /// Give each instance its own editable copy (uses more space).
        #[arg(long, conflicts_with = "on")]
        off: bool,
        /// Also convert existing instances to the chosen mode. Never automatic.
        #[arg(long)]
        convert: bool,
        /// Convert only this instance (repeatable). Omit to cover every instance.
        #[arg(long = "instance", value_name = "ID")]
        instances: Vec<String>,
        /// Show what would change and stop.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show or run the FOMOD installer inside an archive item.
    Fomod {
        #[command(subcommand)]
        action: FomodCmd,
    },
}

#[derive(Subcommand)]
pub(crate) enum FomodCmd {
    /// Show an installer's steps, groups and options.
    Show {
        /// Archive item ID or unique prefix.
        item: String,
    },
    /// Install an archive item through its FOMOD installer into a new content item.
    Install {
        /// Archive item ID or unique prefix.
        item: String,
        /// Instance whose files answer the installer's file checks; the installed item is added to it.
        #[arg(long)]
        instance: Option<String>,
        /// An option to select, as "Step/Group/Plugin" (repeatable). Replaces the defaults of its group.
        #[arg(long = "choose", value_name = "STEP/GROUP/PLUGIN")]
        choose: Vec<String>,
        /// Select every option the installer requires or recommends (and a first usable option where a group needs one).
        #[arg(long)]
        defaults: bool,
    },
}

pub(crate) fn run_content_command(
    ctx: &agora_core::ctx::Ctx,
    paths: &agora_core::app_paths::AppPaths,
    action: ContentCmd,
    json: bool,
) -> anyhow::Result<()> {
    match action {
        ContentCmd::Add {
            path,
            name,
            without_unwritable_names,
        } => {
            let names = if without_unwritable_names {
                agora_core::content_store::NamePolicy::WithoutThem
            } else {
                agora_core::content_store::NamePolicy::Refuse
            };
            let outcome = if path.is_dir() {
                agora_core::content_store::add_folder(ctx, &path, name.as_deref())
            } else {
                agora_core::content_store::add_archive_with_names(
                    ctx,
                    &path,
                    name.as_deref(),
                    names,
                )
            };
            match outcome {
                Ok(outcome) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&outcome)?);
                    } else {
                        let item = outcome.item();
                        let short_id = &item.item_id[..12.min(item.item_id.len())];
                        match &outcome {
                            agora_core::content_store::AddOutcome::Added { .. } => println!(
                                "Added item {short_id} ({} files, {} bytes, {} new objects).",
                                item.files.len(),
                                item.total_size,
                                outcome.objects_new()
                            ),
                            agora_core::content_store::AddOutcome::Existing { .. } => println!(
                            "Already stored as item {short_id} ({} files); {} objects restored.",
                            item.files.len(),
                            outcome.objects_restored()
                        ),
                        }
                        if !outcome.skipped().is_empty() {
                            println!("Left out:");
                            for entry in outcome.skipped() {
                                println!("  {} - {}", entry.name, entry.reason);
                            }
                        }
                    }
                }
                Err(e) => {
                    if json {
                        let mut out = serde_json::json!({
                            "error": e.to_string(),
                            "exitCode": 1,
                        });
                        // The names, and why, as data too: a front end lists them rather
                        // than parsing the sentence above.
                        if let agora_core::content_store::ContentError::UnwritableNames {
                            entries,
                            ..
                        } = &e
                        {
                            out["unwritableNames"] = serde_json::json!(entries);
                        }
                        eprintln!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!("Error: {e}");
                        if matches!(
                            e,
                            agora_core::content_store::ContentError::UnwritableNames { .. }
                        ) {
                            eprintln!(
                                "Import the rest with --without-unwritable-names, which \
                             stores the files that can be written and names the ones it \
                             left out."
                            );
                        }
                    }
                    std::process::exit(1);
                }
            }
        }
        ContentCmd::List => {
            let items = agora_core::content_store::list_items(ctx)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if items.is_empty() {
                println!("No content items found.");
            } else {
                for entry in items {
                    let item = match entry {
                        agora_core::content_store::ItemEntry::Readable(item) => item,
                        agora_core::content_store::ItemEntry::Damaged(damaged) => {
                            // Listed, not skipped: `games content remove` clears it.
                            println!("{} (DAMAGED: {})", damaged.item_id, damaged.error);
                            continue;
                        }
                    };
                    let short_id = &item.item_id[..12.min(item.item_id.len())];
                    let sources_str = item
                        .sources
                        .iter()
                        .map(|s| match s {
                            agora_core::content_store::ContentSource::Archive { path, .. } => {
                                format!("archive:{path}")
                            }
                            agora_core::content_store::ContentSource::Folder { path, .. } => {
                                format!("folder:{path}")
                            }
                            agora_core::content_store::ContentSource::FomodInstall {
                                from_item,
                                ..
                            } => format!("fomod:{}", &from_item[..12.min(from_item.len())]),
                            agora_core::content_store::ContentSource::Thunderstore {
                                package,
                                version,
                                ..
                            } => format!("thunderstore:{package}@{version}"),
                            _ => "other".to_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!(
                        "{} ({}, {} files, {} bytes, sources: [{}])",
                        item.name,
                        short_id,
                        item.files.len(),
                        item.total_size,
                        sources_str
                    );
                }
            }
        }
        ContentCmd::Unused => match agora_core::library::list_unused(ctx) {
            Ok(listing) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&listing)?);
                } else if listing.items.is_empty() {
                    println!("No unused content items.");
                } else {
                    for item in &listing.items {
                        let short_id = &item.item_id[..12.min(item.item_id.len())];
                        println!(
                            "{} ({}, {})",
                            item.name,
                            short_id,
                            format_size(item.total_size)
                        );
                    }
                    println!(
                        "{} unused item(s), {}.",
                        listing.items.len(),
                        format_size(listing.total_size)
                    );
                    for warning in &listing.warnings {
                        eprintln!("Warning: {warning}");
                    }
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
        },
        ContentCmd::FillDetails => {
            let source =
                agora_game_minecraft::metadata_source::ModrinthMetadataSource::new(ctx.clone());
            match agora_core::library::fill_missing_details(ctx, &source) {
                Ok(report) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        if report.considered == 0 {
                            println!("Every item already has its details.");
                        } else {
                            println!(
                                "Filled in {} of {} item(s).",
                                report.updated, report.considered
                            );
                        }
                        for skip in &report.skipped {
                            eprintln!("Skipped {}: {}", skip.name, skip.reason);
                        }
                        for warning in &report.warnings {
                            eprintln!("Warning: {warning}");
                        }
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
        ContentCmd::Show { item } => match agora_core::content_store::get_item(ctx, &item) {
            Ok(it) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&it)?);
                } else {
                    let short_id = &it.item_id[..12.min(it.item_id.len())];
                    println!(
                        "Item {} ({}, {} files, {} bytes):",
                        it.name,
                        short_id,
                        it.files.len(),
                        it.total_size
                    );
                    for f in &it.files {
                        println!("  {} ({} bytes, sha256: {})", f.path, f.size, f.sha256);
                    }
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
        },
        ContentCmd::Verify { item, full } => {
            let depth = if full {
                agora_core::content_store::VerifyDepth::Full
            } else {
                agora_core::content_store::VerifyDepth::Quick
            };
            if let Some(prefix) = item {
                match agora_core::content_store::verify_item(ctx, &prefix, depth) {
                    Ok(ver) => {
                        if json {
                            println!("{}", serde_json::to_string_pretty(&ver)?);
                        } else if ver.problems.is_empty() {
                            let short_id = &ver.item_id[..12.min(ver.item_id.len())];
                            println!(
                                "Item '{short_id}' verified clean (checked {}, hashed {}).",
                                ver.checked, ver.hashed
                            );
                        } else {
                            let short_id = &ver.item_id[..12.min(ver.item_id.len())];
                            eprintln!("Item '{short_id}' has {} problem(s):", ver.problems.len());
                            print_content_problems(&ver.problems);
                        }
                        if !ver.problems.is_empty() {
                            std::process::exit(1);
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
            } else {
                match agora_core::content_store::verify_all(ctx, depth) {
                    Ok(report) => {
                        if json {
                            println!("{}", serde_json::to_string_pretty(&report)?);
                        } else if report.problems.is_empty() {
                            println!(
                            "All content items verified clean (checked {} items, {} files, hashed {}).",
                            report.checked_items, report.checked_files, report.hashed_files
                        );
                        } else {
                            eprintln!(
                                "Content store has {} problem(s) across {} item(s):",
                                report.problems.len(),
                                report.checked_items
                            );
                            print_content_problems(&report.problems);
                        }
                        if !report.problems.is_empty() {
                            std::process::exit(1);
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
        }
        ContentCmd::Remove {
            item,
            ignore_unreadable_snapshots,
        } => {
            match agora_core::content_store::remove_item_with_report(
                ctx,
                &item,
                agora_core::content_store::RemoveOptions {
                    ignore_unreadable_snapshots,
                },
            ) {
                Ok(report) => {
                    // The item is gone either way; the report says what its collection
                    // freed, or why it freed nothing (MASTER_SPEC §32.8).
                    let collection = report.outcome();
                    if json {
                        let out = serde_json::json!({
                            "status": "removed",
                            "item": item,
                            "collection": collection,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Content item '{item}' removed: {}.", collection.summary);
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
        ContentCmd::Gc {
            ignore_unreadable_snapshots,
        } => {
            let report = agora_core::content_store::collect::request_collection(
                ctx,
                ignore_unreadable_snapshots,
            );
            // The collection's report goes back to the caller (MASTER_SPEC §32.8): one
            // line saying what it reclaimed, or that it reclaimed nothing and why.
            let collection = report.outcome();
            if json {
                let out = serde_json::json!({
                    "status": "collected",
                    "collection": collection,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("Content store: {}.", collection.summary);
            }
            // An ignored snapshot may lose the objects it needs to restore.
            for failure in &report.failures {
                eprintln!("{failure}");
            }
        }
        ContentCmd::Migrate { restart } => {
            run_content_migrate(ctx, paths, json, restart)?;
        }
        ContentCmd::Share {
            on,
            off,
            convert,
            instances,
            dry_run,
        } => run_content_share(ctx, json, on, off, convert, &instances, dry_run)?,
        ContentCmd::Fomod { action } => run_fomod_command(ctx, action, json)?,
    }
    Ok(())
}

/// `agora games content migrate`: the old `snapshot-objects` store into the content store.
///
/// Per outcome (MASTER_SPEC §32.8 "Migration", §32.11 "every needs-a-hand result has a way out"):
/// A finished move reports what it moved and every file it kept. A refusal explains the cause
/// and names the recovery command when there is one.
fn run_content_migrate(
    ctx: &agora_core::ctx::Ctx,
    paths: &agora_core::app_paths::AppPaths,
    json: bool,
    restart: bool,
) -> anyhow::Result<()> {
    use agora_core::content_store::migrate::{
        migrate_snapshot_objects, migration_status, restart_snapshot_object_migration,
        MigrationOutcome, MigrationReport,
    };
    /// The code docs/CLI.md gives "dependency, decision, or migration failure".
    fn needs_a_hand_code() -> i32 {
        agora_core::error_code::ErrorCode::MigrationFailed.exit_code()
    }
    /// The code a busy resource already uses: ask again when the other Agora has finished.
    fn busy_code() -> i32 {
        agora_core::error_code::ErrorCode::InstanceLocked.exit_code()
    }
    fn print_report(report: &MigrationReport, json: bool, fresh: bool) -> anyhow::Result<()> {
        if json {
            let out = serde_json::json!({
                "status": "done",
                "moved": report.moved,
                "already_present": report.already_present,
                "replaced_damaged": report.replaced_damaged,
                "mismatched": report
                    .mismatched
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>(),
                "left_alone": report
                    .left_alone
                    .iter()
                    .map(|(path, reason)| serde_json::json!({
                        "path": path.display().to_string(),
                        "reason": reason,
                    }))
                    .collect::<Vec<_>>(),
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
            return Ok(());
        }
        if fresh {
            println!(
                "Snapshot object migration: {} moved into the content store, {} already present \
                 (legacy copy removed), {} damaged copy(ies) replaced.",
                report.moved, report.already_present, report.replaced_damaged
            );
        } else {
            println!(
                "The snapshot object migration already finished: {} moved, {} already there and \
                 {} damaged copy(ies) replaced.",
                report.moved, report.already_present, report.replaced_damaged
            );
        }
        // Kept files are the report's other half: a mismatch is a file this build will not guess
        // about, and a person may want it back under its right name.
        for path in &report.mismatched {
            println!(
                "Kept {} because its SHA-256 does not match its name.",
                path.display()
            );
        }
        for (path, reason) in &report.left_alone {
            println!("Kept {} ({reason}).", path.display());
        }
        Ok(())
    }

    let outcome = if restart {
        restart_snapshot_object_migration(ctx)
    } else {
        migrate_snapshot_objects(ctx)
    };
    match outcome {
        Ok(MigrationOutcome::Done(report)) => print_report(&report, json, true),
        // Nothing to move now: either the migration already ran and left its record, or there was
        // never an old store here. The record is the honest answer to "what did it move?".
        Ok(MigrationOutcome::NothingToDo) => {
            match migration_status(paths).map_err(anyhow::Error::msg)? {
                Some(report) => print_report(&report, json, false),
                None => {
                    if json {
                        let out = serde_json::json!({ "status": "nothing_to_do" });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Nothing to move: no old snapshot store is left.");
                    }
                    Ok(())
                }
            }
        }
        Ok(MigrationOutcome::Busy) => {
            let message = "Another Agora process holds the content store, so nothing was moved. \
                           Run this again when it has finished.";
            if json {
                let out = serde_json::json!({ "status": "busy" });
                println!("{}", serde_json::to_string_pretty(&out)?);
                eprintln!("{message}");
            } else {
                println!("{message}");
            }
            std::process::exit(busy_code())
        }
        Ok(MigrationOutcome::NeedsHand(cause)) => {
            let reason = cause.to_string();
            if json {
                let out = serde_json::json!({
                    "status": "needs_hand",
                    "reason": reason,
                    "command": cause.command(),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("The snapshot object migration needs a hand. {reason}");
            }
            std::process::exit(needs_a_hand_code())
        }
        Err(error) => {
            let code = exit_code_from_launcher_error(&error);
            if json {
                let out = serde_json::json!({
                    "error": error.to_string(),
                    "exitCode": code,
                });
                eprintln!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                eprintln!("Error: {error}");
            }
            std::process::exit(code)
        }
    }
}

fn print_content_problems(problems: &[agora_core::content_store::ContentProblem]) {
    for p in problems {
        match &p.kind {
            agora_core::content_store::ProblemKind::Missing => {
                eprintln!("  [{}] {}: missing from object store", p.item_id, p.path);
            }
            agora_core::content_store::ProblemKind::SizeMismatch { expected, actual } => {
                eprintln!(
                    "  [{}] {}: size mismatch (expected {expected} bytes, found {actual})",
                    p.item_id, p.path
                );
            }
            agora_core::content_store::ProblemKind::HashMismatch { expected, actual } => {
                eprintln!(
                    "  [{}] {}: hash mismatch (expected {expected}, found {actual})",
                    p.item_id, p.path
                );
            }
            agora_core::content_store::ProblemKind::Unprotected => {
                eprintln!("  [{}] {}: object is unprotected", p.item_id, p.path);
            }
            agora_core::content_store::ProblemKind::CorruptManifest { error } => {
                eprintln!("  [{}] manifest corrupt or unreadable: {error}", p.item_id);
            }
        }
    }
}

/// Print an error the way the other `games content` commands do, and exit 1.
/// A refusal from the installer's default choices, with the CLI flag that answers it. The core's
/// text is adapter-neutral; the flag belongs to this adapter.
fn defaults_refusal_text(error: &agora_core::content_fomod::FomodError) -> String {
    match error {
        agora_core::content_fomod::FomodError::UnknownCondition { .. } => {
            format!("{error} (pick its options with --choose \"Step/Group/Plugin\")")
        }
        other => other.to_string(),
    }
}

pub(crate) fn exit_with_error(json: bool, message: &str) -> ! {
    if json {
        let out = serde_json::json!({
            "status": "error",
            "error": message,
            "exitCode": 1,
        });
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| message.to_string())
        );
    } else {
        eprintln!("Error: {message}");
    }
    std::process::exit(1);
}

fn describe_plugin_type(td: &agora_core::content_fomod::TypeDescriptor) -> String {
    use agora_core::content_fomod::TypeDescriptor;
    match td {
        TypeDescriptor::Simple { plugin_type } => format!("{plugin_type:?}"),
        TypeDescriptor::Dependent { default, patterns } => {
            let mut s = format!("{default:?} by default");
            for (cond, t) in patterns {
                s.push_str(&format!("; {t:?} when {}", cond.describe()));
            }
            s
        }
    }
}

/// `agora games content fomod ...`: a thin adapter over `agora_core::content_fomod`.
fn run_fomod_command(
    ctx: &agora_core::ctx::Ctx,
    action: FomodCmd,
    json: bool,
) -> anyhow::Result<()> {
    use agora_core::content_fomod as fomod;
    match action {
        FomodCmd::Show { item } => {
            let item_id = match agora_core::content_store::resolve_item_id(ctx, &item) {
                Ok(id) => id,
                Err(e) => exit_with_error(json, &e.to_string()),
            };
            let installer = match fomod::parse(ctx, &item_id) {
                Ok(i) => i,
                Err(e) => exit_with_error(json, &e.to_string()),
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&installer)?);
                return Ok(());
            }
            let title = if installer.module_name.is_empty() {
                "(unnamed installer)"
            } else {
                installer.module_name.as_str()
            };
            println!(
                "{title} (item {}, installer in '{}')",
                &item_id[..12.min(item_id.len())],
                installer.root
            );
            if let Some(info) = &installer.info {
                let parts: Vec<String> = [
                    info.version.as_ref().map(|v| format!("version {v}")),
                    info.author.as_ref().map(|a| format!("by {a}")),
                    info.website.clone(),
                ]
                .into_iter()
                .flatten()
                .collect();
                if !parts.is_empty() {
                    println!("  {}", parts.join(", "));
                }
            }
            if let Some(deps) = &installer.module_dependencies {
                println!("Requires: {}", deps.describe());
            }
            if !installer.required_files.is_empty() {
                println!(
                    "Always installed: {} file/folder entries",
                    installer.required_files.len()
                );
            }
            for (i, step) in installer.steps.iter().enumerate() {
                match &step.visible {
                    Some(c) => println!(
                        "Step {}: {} (shown when {})",
                        i + 1,
                        step.name,
                        c.describe()
                    ),
                    None => println!("Step {}: {}", i + 1, step.name),
                }
                for group in &step.groups {
                    println!("  Group: {} ({})", group.name, group.group_type.rule());
                    for plugin in &group.plugins {
                        println!(
                            "    - {} [{}]",
                            plugin.name,
                            describe_plugin_type(&plugin.type_descriptor)
                        );
                        if !plugin.description.is_empty() {
                            let first = plugin.description.lines().next().unwrap_or("");
                            println!("        {first}");
                        }
                        if !plugin.flags.is_empty() {
                            let flags: Vec<String> = plugin
                                .flags
                                .iter()
                                .map(|f| format!("{}={}", f.name, f.value))
                                .collect();
                            println!("        sets: {}", flags.join(", "));
                        }
                        println!(
                            "        choose with: --choose \"{}/{}/{}\"",
                            step.name, group.name, plugin.name
                        );
                    }
                }
            }
            for ci in &installer.conditional_installs {
                println!(
                    "Also installed when {}: {} file/folder entries",
                    ci.condition.describe(),
                    ci.files.len()
                );
            }
            Ok(())
        }
        FomodCmd::Install {
            item,
            instance,
            choose,
            defaults,
        } => {
            let item_id = match agora_core::content_store::resolve_item_id(ctx, &item) {
                Ok(id) => id,
                Err(e) => exit_with_error(json, &e.to_string()),
            };
            let installer = match fomod::parse(ctx, &item_id) {
                Ok(i) => i,
                Err(e) => exit_with_error(json, &e.to_string()),
            };

            // The instance answers the installer's file checks, and says where the result goes.
            let mut context = None;
            let mut mount: Option<String> = None;
            if let Some(instance_id) = &instance {
                context = match fomod::instance_context(ctx, instance_id) {
                    Ok(c) => Some(c),
                    Err(e) => exit_with_error(json, &e.to_string()),
                };
                let manifest = match agora_core::game_instance::get_manifest(ctx, instance_id) {
                    Ok(m) => m,
                    Err(e) => exit_with_error(json, &e.to_string()),
                };
                let layout = ctx
                    .games
                    .game(&manifest.game)
                    .and_then(|g| g.content_layout.as_ref());
                mount = match layout {
                    Some(l) if !l.data_path.as_str().is_empty() => {
                        Some(l.data_path.as_str().to_string())
                    }
                    Some(_) => None,
                    None => exit_with_error(
                        json,
                        &format!(
                            "game '{}' has no content layout, so Agora does not know where an installer's files go",
                            manifest.game
                        ),
                    ),
                };
            }

            let mut explicit = Vec::new();
            for spec in &choose {
                match installer.resolve_choice(spec) {
                    Ok(c) => explicit.push(c),
                    Err(e) => exit_with_error(json, &e.to_string()),
                }
            }
            let choices = if defaults {
                match fomod::defaults_over(&installer, &explicit, context.as_ref()) {
                    Ok(c) => c,
                    Err(e) => exit_with_error(json, &defaults_refusal_text(&e)),
                }
            } else {
                fomod::merge_choices(Vec::new(), explicit)
            };

            let (_, plan, outcome) = match fomod::install(ctx, &item_id, &choices, context.as_ref())
            {
                Ok(r) => r,
                Err(e) => {
                    let hint = if defaults || !choose.is_empty() {
                        ""
                    } else {
                        " (pick options with --choose \"Step/Group/Plugin\", or use --defaults)"
                    };
                    exit_with_error(json, &format!("{e}{hint}"))
                }
            };
            let derived = outcome.item();

            let mut layer = None;
            if let Some(instance_id) = &instance {
                match agora_core::game_deploy::add_content(
                    ctx,
                    instance_id,
                    &derived.item_id,
                    mount.as_deref(),
                    None,
                ) {
                    Ok(l) => layer = Some(l),
                    Err(e) => exit_with_error(
                        json,
                        &format!(
                            "installed item {} but could not add it to instance '{instance_id}': {e}",
                            derived.item_id
                        ),
                    ),
                }
            }

            if json {
                let files: Vec<serde_json::Value> = plan
                    .files
                    .iter()
                    .map(|f| {
                        serde_json::json!({
                            "destination": f.destination.as_str(),
                            "source": f.source.as_str(),
                            "size": f.size,
                        })
                    })
                    .collect();
                let out = serde_json::json!({
                    "status": "installed",
                    "item_id": derived.item_id,
                    "name": derived.name,
                    "from_item": item_id,
                    "files": files,
                    "choices": plan.choices,
                    "notes": plan.notes,
                    "instance_id": instance,
                    "layer_id": layer.as_ref().map(|l| l.id.as_str().to_string()),
                    "mount_path": layer.as_ref().map(|l| l.mount_path.as_str().to_string()),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "Installed item {} ({}, {} files, {} bytes; no new objects stored).",
                    derived.item_id,
                    derived.name,
                    derived.files.len(),
                    derived.total_size
                );
                for f in &plan.files {
                    println!("  {}", f.destination);
                }
                if !plan.choices.is_empty() {
                    println!("Choices:");
                    for c in &plan.choices {
                        println!("  {}/{}: {}", c.step, c.group, c.plugins.join(", "));
                    }
                }
                for note in &plan.notes {
                    println!("Note: {note}");
                }
                if let (Some(instance_id), Some(layer)) = (&instance, &layer) {
                    println!(
                        "Added to instance '{instance_id}' (mount: '{}').",
                        layer.mount_path.as_str()
                    );
                }
            }
            Ok(())
        }
    }
}

fn run_content_share(
    ctx: &agora_core::ctx::Ctx,
    json: bool,
    on: bool,
    off: bool,
    convert: bool,
    instances: &[String],
    dry_run: bool,
) -> anyhow::Result<()> {
    use agora_core::content_store::convert::{
        self, BulkConversion, BulkPreview, ConversionSummary,
    };
    use agora_core::content_store::{placement_mode, set_placement_mode, PlacementMode};

    fn merge(target: &mut ConversionSummary, source: ConversionSummary) {
        target.files_converted += source.files_converted;
        target.files_already += source.files_already;
        target.bytes = target.bytes.saturating_add(source.bytes);
        target.skipped.extend(source.skipped);
    }

    fn label(mode: PlacementMode) -> &'static str {
        match mode {
            PlacementMode::Link => "on (hard links)",
            PlacementMode::Copy => "off (owned copies)",
        }
    }

    fn human_bytes(bytes: u64) -> String {
        const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
        if bytes < 1024 {
            return format!("{bytes} B");
        }
        let mut amount = bytes as f64;
        let mut unit = 0;
        while amount >= 1024.0 && unit + 1 < UNITS.len() {
            amount /= 1024.0;
            unit += 1;
        }
        format!("{amount:.1} {}", UNITS[unit - 1])
    }

    let requested = if on {
        Some(PlacementMode::Link)
    } else if off {
        Some(PlacementMode::Copy)
    } else {
        None
    };

    let Some(mode) = requested else {
        let current = match placement_mode(ctx) {
            Ok(mode) => mode,
            Err(error) => exit_with_error(json, &error.to_string()),
        };
        if convert || dry_run || !instances.is_empty() {
            exit_with_error(
                json,
                "Choose --on or --off when previewing or converting instances.",
            );
        }
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "mode": current,
                    "sharing": current == PlacementMode::Link,
                }))?
            );
        } else {
            println!("Sharing mod files is {}.", label(current));
        }
        return Ok(());
    };

    if !dry_run {
        if let Err(error) = set_placement_mode(ctx, mode) {
            exit_with_error(json, &error.to_string());
        }
    }

    let mut preview = BulkPreview::default();
    if instances.is_empty() {
        preview = match convert::preview_all(ctx, mode) {
            Ok(preview) => preview,
            Err(error) => exit_with_error(json, &error.to_string()),
        };
    } else {
        for id in instances {
            match convert::preview_instance(ctx, id, mode) {
                Ok(summary) => {
                    preview.instances += 1;
                    merge(&mut preview.summary, summary);
                }
                Err(error) => preview
                    .warnings
                    .push(format!("Instance '{id}' could not be previewed: {error}")),
            }
        }
    }

    if !convert || dry_run {
        if json {
            println!("{}", serde_json::to_string_pretty(&preview)?);
        } else {
            println!("Sharing mod files is {}.", label(mode));
            if preview.summary.files_converted == 0 {
                println!("Nothing to convert.");
            } else {
                println!(
                    "{} file{} in {} instance{} can be converted; this {} about {}.",
                    preview.summary.files_converted,
                    if preview.summary.files_converted == 1 {
                        ""
                    } else {
                        "s"
                    },
                    preview.instances,
                    if preview.instances == 1 { "" } else { "s" },
                    if mode == PlacementMode::Link {
                        "frees"
                    } else {
                        "uses"
                    },
                    human_bytes(preview.summary.bytes),
                );
            }
            if !preview.summary.skipped.is_empty() {
                println!(
                    "{} file{} will be left as they are.",
                    preview.summary.skipped.len(),
                    if preview.summary.skipped.len() == 1 {
                        ""
                    } else {
                        "s"
                    },
                );
            }
            for warning in &preview.warnings {
                eprintln!("Warning: {warning}");
            }
            if dry_run {
                println!("Nothing was changed (--dry-run).");
            }
        }
        return Ok(());
    }

    let report: BulkConversion =
        if instances.is_empty() {
            match convert::convert_all(ctx, mode) {
                Ok(report) => report,
                Err(error) => exit_with_error(json, &error.to_string()),
            }
        } else {
            let mut report = BulkConversion::default();
            for id in instances {
                match convert::convert_instance(ctx, id, mode) {
                    Ok(summary) => {
                        report.instances += 1;
                        merge(&mut report.summary, summary);
                    }
                    Err(error) => report.failures.push(
                        agora_core::content_store::convert::ConversionFailure {
                            instance_id: id.clone(),
                            message: error.to_string(),
                        },
                    ),
                }
            }
            report
        };

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        if !report.failures.is_empty() {
            std::process::exit(1);
        }
    } else {
        println!("Sharing mod files is {}.", label(mode));
        println!(
            "Converted {} file{}.",
            report.summary.files_converted,
            if report.summary.files_converted == 1 {
                ""
            } else {
                "s"
            },
        );
        if !report.summary.skipped.is_empty() {
            println!(
                "{} file{} left as they are because they no longer match what Agora installed.",
                report.summary.skipped.len(),
                if report.summary.skipped.len() == 1 {
                    ""
                } else {
                    "s"
                },
            );
        }
        for failure in &report.failures {
            eprintln!(
                "Instance '{}' could not be converted: {}",
                failure.instance_id, failure.message
            );
        }
        for warning in &report.warnings {
            eprintln!("Warning: {warning}");
        }
        if !report.failures.is_empty() {
            std::process::exit(1);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_default_choice_refusal_names_the_choose_flag_for_the_cli() {
        let refusal = agora_core::content_fomod::FomodError::UnknownCondition {
            what: "a step".into(),
            condition: "game version 1.6".into(),
            reason: "the game version is unknown".into(),
        };
        let text = super::defaults_refusal_text(&refusal);
        assert!(text.contains("--choose \"Step/Group/Plugin\""), "{text}");
        assert!(text.contains("game version 1.6"), "{text}");
        let other =
            super::defaults_refusal_text(&agora_core::content_fomod::FomodError::NothingToInstall);
        assert_eq!(other, "the chosen options install no files");
    }
}
