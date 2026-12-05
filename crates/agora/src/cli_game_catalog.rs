//! `agora games base ...` and `agora games catalog ...`: thin CLI adapters over
//! `agora_core::game_base` and `agora_core::catalog_install`.

use std::path::PathBuf;

use agora_core::registry::RegistryService;
use clap::Subcommand;

use crate::{exit_code_from_launcher_error, print_table};

#[derive(Subcommand)]
pub(crate) enum BaseCmd {
    /// Build a pinned base from a game install.
    Build {
        /// Install ID of the game to build a base for.
        install_id: String,
        /// Mode for the base: linked (default, using hardlinks for archives) or copied (full copy).
        #[arg(long, default_value = "linked")]
        mode: String,
        /// Include files excluded by the game definition.
        #[arg(long)]
        include_excluded: bool,
    },
    /// List all pinned bases.
    List,
    /// Verify the integrity of a pinned base.
    Verify {
        /// Base ID to verify.
        base_id: String,
        /// Run full verification (hash all files).
        #[arg(long)]
        full: bool,
    },
    /// Remove a pinned base and its manifest.
    Remove {
        /// Base ID to remove.
        base_id: String,
        /// Forget the record of an offline base, leaving its files on the drive.
        #[arg(long)]
        forget_offline: bool,
    },
    /// Copy a framework's declared required files from the source install into an existing base.
    #[command(name = "repair-framework")]
    RepairFramework {
        /// Base ID to repair.
        base_id: String,
        /// Framework id, as the game package declares it, e.g. skse.
        framework: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum CatalogCmd {
    /// List the catalog entries for one game, such as skyrim-se.
    List {
        /// The game id, as `agora games list` shows it.
        game: String,
    },
    /// Install a catalog entry into a game instance (MASTER_SPEC §26.8).
    Install {
        /// Instance ID to install into.
        instance_id: String,
        /// Catalog entry ID, as `agora games catalog list` shows it.
        item_id: String,
        /// Install although the file differs from a curator pin or an earlier install. Never
        /// overrides a published hash that differs, nor a framework refusal.
        #[arg(long)]
        install_anyway: bool,
        /// Install despite a game version or store mismatch. The mod may not work.
        #[arg(long)]
        ignore_compatibility: bool,
        /// Install although a framework the entry requires is absent, too old, undetectable or
        /// not declared by the game. The mod probably won't work until the framework is added.
        #[arg(long)]
        allow_missing_frameworks: bool,
        /// Show the plan, naming any unmet framework, and stop before anything is downloaded or
        /// stored.
        #[arg(long)]
        dry_run: bool,
        /// The file you downloaded for a manual_link entry. Agora copies it into the content
        /// store; it never moves, changes or deletes the file.
        #[arg(long)]
        file: Option<PathBuf>,
    },
}

pub(crate) fn run_base_command(
    ctx: &agora_core::ctx::Ctx,
    action: BaseCmd,
    json: bool,
) -> anyhow::Result<()> {
    match action {
        BaseCmd::Build {
            install_id,
            mode,
            include_excluded,
        } => {
            let inventory = agora_core::game_registry::installed_games(ctx);
            let install = inventory
                .installs
                .iter()
                .find(|i| i.install_id.as_str() == install_id);
            let Some(install) = install else {
                anyhow::bail!("Install '{install_id}' not found.");
            };
            let game_def = ctx
                .games
                .game(&install.game)
                .ok_or_else(|| anyhow::anyhow!("Game definition not found for {}", install.game))?;
            let base_mode: agora_core::game_base::BaseMode =
                mode.parse().map_err(|e| anyhow::anyhow!("{e}"))?;

            let start = std::time::Instant::now();
            let options = agora_core::game_base::BuildOptions { include_excluded };
            let frameworks = ctx.games.frameworks_for(&game_def.id);
            let result = agora_core::game_base::build_base_with_frameworks(
                &ctx.paths,
                install,
                game_def,
                &frameworks,
                base_mode,
                None,
                options,
                &ctx.test_seams,
                &|p: agora_core::game_base::BuildProgress| {
                    // Hashing a large game takes a while; say so about once a second.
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
            );

            match result {
                Ok(agora_core::game_base::BuildOutcome::Built {
                    manifest,
                    linked_bytes,
                    copied_bytes,
                }) => {
                    let linked_gb = (linked_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
                    let copied_mb = (copied_bytes as f64) / (1024.0 * 1024.0);
                    let secs = start.elapsed().as_secs_f64();
                    if json {
                        let out = serde_json::json!({
                            "status": "built",
                            "mode": manifest.mode,
                            "base_id": manifest.base_id,
                            "location": manifest.location,
                            "file_count": manifest.files.len(),
                            "linked_bytes": linked_bytes,
                            "linked_gb": linked_gb,
                            "copied_bytes": copied_bytes,
                            "copied_mb": copied_mb,
                            "seconds_taken": secs,
                            "manifest": manifest,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Mode:          {}", manifest.mode);
                        println!("Base ID:       {}", manifest.base_id);
                        println!("Location:      {}", manifest.location.display());
                        println!("Files:         {}", manifest.files.len());
                        println!("Linked:        {linked_gb:.2} GB");
                        println!("Copied:        {copied_mb:.2} MB");
                        println!("Seconds taken: {secs:.2}s");
                    }
                }
                Ok(agora_core::game_base::BuildOutcome::Existing(manifest)) => {
                    let secs = start.elapsed().as_secs_f64();
                    if json {
                        let out = serde_json::json!({
                            "status": "existing",
                            "mode": manifest.mode,
                            "base_id": manifest.base_id,
                            "location": manifest.location,
                            "file_count": manifest.files.len(),
                            "seconds_taken": secs,
                            "manifest": manifest,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Mode:          {}", manifest.mode);
                        println!("Base ID:       {}", manifest.base_id);
                        println!("Location:      {}", manifest.location.display());
                        println!("Files:         {} (existing)", manifest.files.len());
                        println!("Seconds taken: {secs:.2}s");
                    }
                }
                Err(agora_core::game_base::BaseError::LinkUnavailable {
                    reason,
                    copied_bytes,
                }) => {
                    let copied_gb = (copied_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
                    if json {
                        let out = serde_json::json!({
                            "status": "error",
                            "error": "link_unavailable",
                            "reason": reason,
                            "copied_bytes": copied_bytes,
                            "hint": "re-run with --mode copied",
                        });
                        eprintln!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!("Hardlinks unavailable: {reason}");
                        eprintln!(
                            "A copied base would require {copied_gb:.2} GB ({copied_bytes} bytes)."
                        );
                        eprintln!("Hint: re-run with --mode copied to build a full copy.");
                    }
                    std::process::exit(1);
                }
                Err(e) => {
                    anyhow::bail!("{e}");
                }
            }
        }
        BaseCmd::List => {
            let entries = agora_core::game_base::list_bases(&ctx.paths)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                println!("No pinned bases found.");
            } else {
                for entry in entries {
                    match entry {
                        agora_core::game_base::BaseEntry::Readable(b) => {
                            let status = if b.present { "present" } else { "missing" };
                            println!(
                                "{} ({}, {}, {} files, {})",
                                b.manifest.base_id,
                                b.manifest.mode,
                                b.manifest.location.display(),
                                b.manifest.files.len(),
                                status
                            );
                        }
                        agora_core::game_base::BaseEntry::Damaged(d) => {
                            println!(
                                "{} (damaged: {}; remove it with `agora games base remove {}`)",
                                d.base_id, d.error, d.base_id
                            );
                        }
                        agora_core::game_base::BaseEntry::Offline(base) => {
                            println!("{} ({})", base.manifest.base_id, base.root);
                        }
                    }
                }
            }
        }
        BaseCmd::Verify { base_id, full } => {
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
            agora_core::game_base::require_online_base(&ctx.paths, &manifest)?;
            let depth = if full {
                agora_core::game_base::VerifyDepth::Full
            } else {
                agora_core::game_base::VerifyDepth::Quick
            };
            let game_def = ctx.games.game(&manifest.runtime.game);
            let ver = agora_core::game_base::verify_base(
                &manifest,
                depth,
                &|p| game_def.map(|d| d.is_declared_write(p)).unwrap_or(false),
                &|p| game_def.map(|d| d.is_excluded(p)).unwrap_or(false),
            );
            if json {
                println!("{}", serde_json::to_string_pretty(&ver)?);
            } else if ver.problems.is_empty() {
                println!(
                    "Base '{base_id}' verified clean (checked {}, hashed {}).",
                    ver.checked, ver.hashed
                );
                if !ver.game_writes.is_empty() {
                    println!("Game writes ({}):", ver.game_writes.len());
                    for w in &ver.game_writes {
                        println!("  - {w}");
                    }
                }
            } else {
                eprintln!("Base '{base_id}' has {} problem(s):", ver.problems.len());
                print_base_problems(&ver.problems);
                if !ver.game_writes.is_empty() {
                    println!("Game writes ({}):", ver.game_writes.len());
                    for w in &ver.game_writes {
                        println!("  - {w}");
                    }
                }
            }
            if !ver.problems.is_empty() {
                std::process::exit(1);
            }
        }
        BaseCmd::Remove {
            base_id,
            forget_offline,
        } => {
            match agora_core::game_base::remove_base_with_options(
                &ctx.paths,
                &base_id,
                forget_offline,
            ) {
                Ok(removal) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "removed",
                            "base_id": base_id,
                            "warnings": removal.warnings,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Base '{base_id}' removed.");
                        // What the removal could not check. The base is gone from the list
                        // either way; a damaged record names no folder, so the folder may
                        // be on a drive Agora has no root for.
                        for warning in &removal.warnings {
                            eprintln!("Warning: {warning}");
                        }
                    }
                }
                Err(agora_core::game_base::BaseError::InUse { instances }) => {
                    if json {
                        let out = serde_json::json!({
                            "error": format!("Base '{base_id}' is in use by instance(s): {}", instances.join(", ")),
                            "instances": instances,
                            "exitCode": 1,
                        });
                        eprintln!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!(
                        "Error: Base '{base_id}' cannot be removed because it is in use by instance(s): {}",
                        instances.join(", ")
                    );
                    }
                    std::process::exit(1);
                }
                Err(agora_core::game_base::BaseError::NotFound(_)) => {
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
                Err(e) => {
                    anyhow::bail!("{e}");
                }
            }
        }
        BaseCmd::RepairFramework { base_id, framework } => {
            let manifest_path = ctx.paths.base_manifest_path(&base_id);
            if !manifest_path.exists() {
                if json {
                    eprintln!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "error": format!("Base '{base_id}' not found."),
                            "exitCode": 1,
                        }))?
                    );
                } else {
                    eprintln!("Error: Base '{base_id}' not found.");
                }
                std::process::exit(1);
            }
            let manifest: agora_core::game_base::BaseManifest =
                serde_json::from_str(&std::fs::read_to_string(&manifest_path)?)?;
            let game_def = ctx.games.game(&manifest.runtime.game).ok_or_else(|| {
                anyhow::anyhow!("Game definition not found for {}", manifest.runtime.game)
            })?;
            let framework_id = agora_game_api::FrameworkId::new(framework.as_str())
                .map_err(|_| anyhow::anyhow!("'{framework}' is not a framework id."))?;
            let declared = ctx
                .games
                .framework(&manifest.runtime.game, &framework_id)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "{} does not declare a framework called '{framework}'.",
                        game_def.name
                    )
                })?;
            let repaired = agora_core::game_base::repair_framework(&ctx.paths, &base_id, declared)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "baseId": base_id,
                        "framework": repaired.framework,
                        "name": repaired.name,
                        "requiredTotal": repaired.required_total,
                        "restored": repaired.copied.len(),
                        "copied": repaired.copied,
                        "alreadyPresent": repaired.already_present,
                        "missingFromSource": repaired.missing_from_source,
                        "exitCode": if repaired.is_complete() { 0 } else { 1 },
                    }))?
                );
            } else if repaired.is_complete() {
                println!(
                "Base '{base_id}' now has every file {} needs. Restored {} of {} required script files from the source install.",
                repaired.name,
                repaired.copied.len(),
                repaired.required_total
            );
            } else {
                println!(
                "Base '{base_id}' restored {} of {} required script files; these are still missing:",
                repaired.copied.len(),
                repaired.required_total
            );
                for file in &repaired.missing_from_source {
                    println!("  - {file}");
                }
                println!(
                "The source install does not have them either. Install {} as content in the instance, or reinstall it into the game install, then run this again.",
                repaired.name
            );
            }
            if !repaired.is_complete() {
                std::process::exit(1);
            }
        }
    }
    Ok(())
}

pub(crate) async fn run_catalog_command(
    ctx: &agora_core::ctx::Ctx,
    action: CatalogCmd,
    json: bool,
) -> anyhow::Result<()> {
    match action {
        CatalogCmd::Install {
            instance_id,
            item_id,
            install_anyway,
            ignore_compatibility,
            allow_missing_frameworks,
            dry_run,
            file,
        } => {
            let svc = RegistryService::new(ctx.clone());
            let item = svc.get_game_item_for_install(&item_id)?.ok_or_else(|| {
            anyhow::anyhow!(
                "No catalog entry '{item_id}'. 'agora games catalog list <game>' shows the entries for one game."
            )
        })?;
            let transport = agora_core::catalog_install::HttpTransport {
                clients: &ctx.http_clients,
                auth: agora_core::github_release::GitHubAuth::default(),
            };
            let request = agora_core::catalog_install::InstallRequest {
                instance_id: &instance_id,
                item: &item,
                install_anyway,
                ignore_compatibility,
                allow_missing_frameworks,
                dry_run,
                file: file.as_deref(),
                // The command line has no dialog: the file was named on purpose, so the
                // report says the page published no checksum and records the hash.
                confirm_no_checksum: true,
            };
            let report = agora_core::catalog_install::install(
            ctx,
            &transport,
            request,
            &mut |plan: &agora_core::catalog_install::CatalogPlan| {
                if !json {
                    let size = plan_size_text(&plan.source);
                    println!(
                        "Downloading {} from {} ({size}).",
                        plan.source.file_name(),
                        plan.source.describe()
                    );
                }
            },
        )
        .await
        .inspect_err(|error| {
            if !json && error.code() == "ERR_CATALOG_NO_COMPATIBLE_ENTRY" && !ignore_compatibility {
                eprintln!(
                    "Pass --ignore-compatibility to install despite the mismatch. The mod may not work."
                );
            }
            if !json
                && agora_core::catalog_install::is_framework_refusal(&error.code())
            {
                eprintln!(
                    "Add the framework, or pass --allow-missing-frameworks to install without it. The mod probably won't work until you add it."
                );
            }
        })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_catalog_report(&report);
            }
            if matches!(
                report.state,
                agora_core::catalog_install::InstallState::NeedsInstaller { .. }
                    | agora_core::catalog_install::InstallState::ManualDownload { .. }
                    | agora_core::catalog_install::InstallState::WrongFileName { .. }
                    | agora_core::catalog_install::InstallState::NeedsChecksum { .. }
            ) {
                // Not installed, and not a failure of the install: a decision is needed
                // (exit 71, docs/CLI.md), so a script can tell it did not install.
                std::process::exit(exit_code_from_launcher_error(
                    &agora_core::error::LauncherError::UserDecisionRequired,
                ));
            }
        }
        CatalogCmd::List { game } => {
            if game == "minecraft" {
                anyhow::bail!("Minecraft's catalog is browsed with 'agora mods search', not here.");
            }
            let known = agora_game_api::GameId::new(&game)
                .ok()
                .and_then(|id| ctx.games.game(&id))
                .is_some();
            if !known {
                anyhow::bail!(
                    "Unknown game '{game}'. 'agora games list' shows the supported games."
                );
            }
            let svc = RegistryService::new(ctx.clone());
            let entries = svc.list_game_items(&game)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else {
                let rows: Vec<Vec<String>> = entries
                    .iter()
                    .map(|entry| {
                        vec![
                            entry.id.clone(),
                            entry.name.clone(),
                            entry
                                .game_compatibility
                                .iter()
                                .map(|compat| compat.stores.join("/"))
                                .collect::<Vec<_>>()
                                .join("; "),
                            entry
                                .game_compatibility
                                .iter()
                                .map(|compat| compat.game_versions.join(","))
                                .collect::<Vec<_>>()
                                .join("; "),
                        ]
                    })
                    .collect();
                print_table(&["ID", "Name", "Stores", "Game versions"], &rows);
            }
        }
    }
    Ok(())
}

/// How many bytes a catalog file is, or that it is not known until it is downloaded.
fn size_text(size: Option<u64>) -> String {
    match size {
        Some(bytes) => format!("{bytes} bytes"),
        None => "size not known until downloaded".to_string(),
    }
}

fn plan_size_text(source: &agora_core::catalog_install::PlannedSource) -> String {
    use agora_core::catalog_install::PlannedSource;
    match source {
        PlannedSource::GithubRelease { size, .. } | PlannedSource::DirectHash { size, .. } => {
            size_text(*size)
        }
        PlannedSource::ManualLink { .. } => "the file you download".to_string(),
    }
}

/// The human view of a catalog install: what was matched and checked, and what changed.
fn print_catalog_report(report: &agora_core::catalog_install::InstallReport) {
    use agora_core::catalog_install::{InstallState, PlannedSource};
    let plan = &report.plan;
    println!("Entry: {} ({}).", plan.item_name, plan.item_id);
    println!(
        "Compatibility entry {} of the item: {} on {}.",
        plan.compatibility_index + 1,
        plan.compatibility.game_versions.join(", "),
        plan.compatibility.stores.join(", ")
    );
    for framework in &plan.frameworks {
        let needs = framework
            .min_version
            .as_deref()
            .map(|minimum| format!(", needs {minimum} or newer"))
            .unwrap_or_default();
        match &framework.found_version {
            Some(found) => println!("Framework: {} {found} is installed{needs}.", framework.name),
            None => println!(
                "Framework: {} is installed, its version unreadable{needs}.",
                framework.name
            ),
        }
    }
    for warning in &plan.warnings {
        eprintln!("Warning: {warning}");
    }
    for unmet in &plan.unmet_frameworks {
        eprintln!("Warning: {}", unmet.message);
        if let Some(entry) = &unmet.catalog_entry {
            eprintln!(
                "The catalog has it: agora games catalog install {} {}",
                plan.instance_id, entry.id
            );
        }
    }
    if matches!(report.state, InstallState::DryRun) && !plan.unmet_frameworks.is_empty() {
        eprintln!("Installing this needs --allow-missing-frameworks.");
    }
    match &plan.source {
        PlannedSource::GithubRelease {
            repo,
            tag,
            asset,
            size,
            ..
        } => println!(
            "File: {asset}, release {tag} of {repo}, {}.",
            size_text(*size)
        ),
        PlannedSource::DirectHash {
            file, url, size, ..
        } => println!("File: {file}, from {url}, {}.", size_text(*size)),
        PlannedSource::ManualLink {
            url, asset, hint, ..
        } => {
            println!("Page: {url}");
            println!("File: one matching {asset}, which you download yourself.");
            if let Some(hint) = hint {
                println!("Hint: {hint}");
            }
        }
    }
    match &report.state {
        InstallState::DryRun => println!("Dry run: nothing was downloaded or stored."),
        InstallState::AlreadyInstalled {
            installed_release,
            same_release,
        } => match (installed_release, same_release) {
            (Some(release), true) => println!(
                "Already in instance '{}' from release {release}. Nothing changed.",
                plan.instance_id
            ),
            (Some(release), false) => println!(
                "Instance '{}' has release {release}; a different release is available. Nothing changed: updating is a later slice.",
                plan.instance_id
            ),
            (None, _) => println!(
                "Already in instance '{}'. Nothing changed.",
                plan.instance_id
            ),
        },
        InstallState::Placed {
            content_item_id,
            mount_path,
            source_path,
            size,
            hash,
        } => {
            println!("Hash: {}.", hash.basis);
            println!("Content item: {content_item_id} ({size} bytes).");
            let from_note = if source_path.is_empty() {
                String::new()
            } else {
                format!(" (from '{source_path}')")
            };
            println!(
                "Added content '{content_item_id}' to instance '{}' (mount: '{mount_path}'{from_note}).",
                plan.instance_id
            );
        }
        InstallState::NeedsInstaller {
            content_item_id,
            size,
            hash,
            reason,
            installer_command,
            ..
        } => {
            println!("Hash: {}.", hash.basis);
            println!("Content item: {content_item_id} ({size} bytes), not added to the instance.");
            for line in installer_guidance_lines(reason, content_item_id, installer_command) {
                println!("{line}");
            }
        }
        InstallState::ManualDownload {
            page_url,
            asset,
            hint,
        } => {
            println!("This mod is downloaded from {page_url}, by you.");
            println!("Download a file matching {asset}, then run the same command with --file <path>.");
            if let Some(hint) = hint {
                println!("Hint: {hint}");
            }
            println!("Agora never downloads it, and never moves or changes the file you choose.");
        }
        InstallState::WrongFileName {
            page_url,
            asset,
            file_name,
            hint,
        } => {
            println!(
                "The file '{file_name}' does not look like this entry's file: Agora expected a name like {asset}."
            );
            println!("Page: {page_url}");
            if let Some(hint) = hint {
                println!("Hint: {hint}");
            }
            println!("If it is the right file, run the same command again with --install-anyway.");
        }
        InstallState::NeedsChecksum {
            page_url,
            file_name,
            hint,
            ..
        } => {
            println!(
                "No checksum: {page_url} publishes none Agora can read, so Agora could not check {file_name}."
            );
            if let Some(hint) = hint {
                println!("Hint: {hint}");
            }
            println!("Only install a file you downloaded from the page above.");
            println!("To install it anyway, run the same command again with --file and --install-anyway.");
        }
    }
}

/// What a catalog install says when the archive needs its FOMOD installer run: what to run next.
/// An expected outcome, so it is not an error and carries no `Error:` prefix.
pub(crate) fn installer_guidance_lines(
    reason: &str,
    content_item_id: &str,
    installer_command: &str,
) -> Vec<String> {
    vec![
        format!("This archive has a FOMOD installer: {reason}. It needs your choices before it is added to the instance."),
        format!("Install it with: {installer_command} --defaults"),
        format!(
            "or pick options with --choose \"Step/Group/Plugin\" (see `agora games content fomod show {content_item_id}`)."
        ),
    ]
}

pub(crate) fn print_runtime_findings(findings: &[agora_game_api::RuntimeFileFinding]) {
    for line in runtime_finding_lines(findings) {
        eprintln!("{line}");
    }
}

pub(crate) fn print_base_problems(problems: &[agora_core::game_base::BaseProblem]) {
    use agora_core::game_base::ProblemKind;
    for p in problems {
        let what = match &p.kind {
            ProblemKind::Missing => "missing".to_string(),
            ProblemKind::SizeChanged { expected, actual } => {
                format!("size changed (expected {expected}, actual {actual})")
            }
            ProblemKind::ContentChanged => "content changed".to_string(),
            ProblemKind::Unexpected => "unexpected file".to_string(),
        };
        let linked = if p.linked_to_store {
            " [linked: the store install changed too]"
        } else {
            ""
        };
        eprintln!("  - {}: {what}{linked}", p.path);
    }
    if problems.iter().any(|p| p.linked_to_store) {
        eprintln!(
            "Warning: a file hardlinked to the store install changed, so the store install changed with it. Until Agora's write layer exists, declare files the game writes in its definition, or use a Copied base. A store's verify/repair restores the original."
        );
    }
}

/// One line per framework finding, indented under the caller's heading. The repair goes on the
/// line after what is wrong, so a person can act on it.
pub(crate) fn runtime_finding_lines(
    findings: &[agora_game_api::RuntimeFileFinding],
) -> Vec<String> {
    use agora_game_api::RuntimeFileProblem;
    let mut lines = Vec::new();
    for finding in findings {
        match &finding.problem {
            RuntimeFileProblem::WrongVersion => {
                let found = if finding.found.is_empty() {
                    "no file of its family".to_string()
                } else {
                    finding.found.join(", ")
                };
                lines.push(format!(
                    "  - {} ({}): needs {}, the game has {}",
                    finding.rule_name, finding.rule_id, finding.expected, found
                ));
                lines.push(format!("    Repair: {}", finding.repair));
            }
            RuntimeFileProblem::MissingFiles => {
                lines.push(format!("  - {}", finding.missing_files_sentence()));
                lines.push(format!("    Repair: {}", finding.repair));
            }
            RuntimeFileProblem::Missing => {
                lines.push(format!(
                    "  - {} ({}): needs {}, which is missing",
                    finding.rule_name, finding.rule_id, finding.expected
                ));
                lines.push(format!("    Repair: {}", finding.repair));
            }
            RuntimeFileProblem::CannotCheck { reason } => {
                lines.push(format!(
                    "  - {} ({}): cannot be checked: {reason}",
                    finding.rule_name, finding.rule_id
                ));
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::{installer_guidance_lines, CatalogCmd};
    use crate::cli_games::GamesCmd;
    use crate::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn the_framework_override_is_its_own_flag_and_off_by_default() {
        let parsed = |args: &[&str]| {
            let cli = Cli::try_parse_from(
                ["agora", "games", "catalog", "install", "inst", "item"]
                    .iter()
                    .chain(args),
            )
            .expect("should parse");
            let Commands::Games {
                while_running: _,
                action:
                    GamesCmd::Catalog {
                        action:
                            CatalogCmd::Install {
                                install_anyway,
                                allow_missing_frameworks,
                                ..
                            },
                    },
            } = cli.command
            else {
                panic!("expected catalog install");
            };
            (install_anyway, allow_missing_frameworks)
        };
        assert_eq!(parsed(&[]), (false, false));
        assert_eq!(parsed(&["--install-anyway"]), (true, false));
        assert_eq!(parsed(&["--allow-missing-frameworks"]), (false, true));
    }

    #[test]
    fn catalog_installer_guidance_is_not_an_error_and_names_the_next_command() {
        let lines = installer_guidance_lines(
            "the installer asks for choices",
            "abc123",
            "agora games content fomod install abc123 --instance my-inst",
        );
        assert!(
            lines.iter().all(|line| !line.starts_with("Error:")),
            "an archive that needs installer choices is an expected outcome, not an error: {lines:?}"
        );
        let text = lines.join("\n");
        assert!(
            text.contains("agora games content fomod install abc123 --instance my-inst --defaults")
        );
        assert!(text.contains("--choose \"Step/Group/Plugin\""));
        assert!(text.contains("agora games content fomod show abc123"));
    }
}
