//! `agora games folder …`: game folders the user adds by hand (MASTER_SPEC §26.3). A thin adapter
//! over `agora_core::game_discovery::custom_folders`, which the desktop Setup section uses too.

use agora_core::ctx::Ctx;
use agora_core::game_discovery::custom_folders;
use agora_core::game_discovery::steam::roots;
use agora_game_api::InstallId;
use clap::Subcommand;

#[derive(Subcommand)]
pub enum FolderCmd {
    /// Add a folder that holds a game the store scan did not find.
    Add {
        /// The folder the game is installed in (the one with its executable).
        path: String,
    },
    /// Stop searching a folder added with `games folder add`.
    Remove {
        /// The folder, as `games folder list` shows it.
        path: String,
    },
    /// List the folders you added, and whether each is still there.
    List,
}

#[derive(Subcommand)]
pub enum SteamCmd {
    /// Show found and connected Steam roots.
    Status,
    /// Remember an additional Steam client folder.
    Connect { folder: std::path::PathBuf },
    /// Forget a connected Steam client folder.
    Disconnect { folder: std::path::PathBuf },
}

pub fn run_games_steam(action: SteamCmd, ctx: &Ctx, json: bool) -> anyhow::Result<()> {
    match action {
        SteamCmd::Status => {}
        SteamCmd::Connect { folder } => roots::connect(&ctx.paths, &folder)?,
        SteamCmd::Disconnect { folder } => roots::disconnect(&ctx.paths, &folder)?,
    }
    let status = roots::status(&ctx.paths)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else if status.is_empty() {
        println!("Steam: not found");
    } else {
        for root in status {
            let source = match root.source {
                roots::RootSource::Found => "found",
                roots::RootSource::Connected => "connected",
            };
            let layout = if root.valid {
                "valid layout"
            } else {
                "missing Steam layout"
            };
            println!("{} ({source}, {layout})", root.path.display());
            if let Some(warning) = root.sandbox_warning {
                println!("  {warning}");
            }
        }
    }
    Ok(())
}

pub fn run_games_folder(action: FolderCmd, ctx: &Ctx, json: bool) -> anyhow::Result<()> {
    match action {
        FolderCmd::Add { path } => {
            let added = custom_folders::add_folder(&ctx.paths, &ctx.games, &path)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&added)?);
            } else {
                println!("Added {} as {}.", added.path, added.game_name);
                println!(
                    "Run `agora games list` to see its runtime and whether Agora can manage it."
                );
            }
        }
        FolderCmd::Remove { path } => {
            let removed = custom_folders::remove_folder(&ctx.paths, &path)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            if json {
                println!("{}", serde_json::json!({ "removed": removed }));
            } else {
                println!(
                    "Removed {removed} from your game folders. Agora did not touch its files."
                );
            }
        }
        FolderCmd::List => {
            let folders = custom_folders::list_folder_status(&ctx.paths)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "folders": folders }))?
                );
            } else if folders.is_empty() {
                println!("No game folders added. Use `agora games folder add <path>` for a copy the store scan did not find.");
            } else {
                println!("Game folders ({}):", folders.len());
                for folder in &folders {
                    let note = if folder.present {
                        ""
                    } else {
                        " (not there now, so it is not searched)"
                    };
                    println!("  - {}{note}", folder.path);
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn run_discover(ctx: &Ctx, json: bool) -> anyhow::Result<()> {
    let report = agora_core::game_discovery::discover_with_folders(&ctx.paths);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&discovery_json(&report)?)?
        );
    } else {
        print_discovery_report(&report);
    }
    Ok(())
}

/// The discovery report with each install's id, which is what `games instance create` takes. The
/// rest is the report itself, so nothing a reader had before is lost.
fn discovery_json(
    report: &agora_core::game_discovery::DiscoveryReport,
) -> anyhow::Result<serde_json::Value> {
    let mut installs = Vec::new();
    for install in &report.installs {
        let mut value = serde_json::to_value(install)?;
        let id = install_id(install);
        value["install_id"] = serde_json::json!(id.as_str());
        installs.push(value);
    }
    Ok(serde_json::json!({
        "installs": installs,
        "warnings": report.warnings,
    }))
}

/// The id `games instance create` and an instance's install refer to.
fn install_id(install: &agora_core::game_discovery::DiscoveredInstall) -> InstallId {
    agora_core::game_registry::make_install_id(&install.store, &install.product)
}

pub(crate) fn run_list(ctx: &Ctx, json: bool) -> anyhow::Result<()> {
    let inventory = agora_core::game_registry::installed_games(ctx);
    if json {
        let out = serde_json::json!({
            "games": ctx.games.games().collect::<Vec<_>>(),
            "inventory": inventory,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print_games_list(&ctx.games, &inventory);
    }
    Ok(())
}

fn print_discovery_report(report: &agora_core::game_discovery::DiscoveryReport) {
    use agora_core::game_discovery::InstallKind;

    let mut store_ids: Vec<_> = report.installs.iter().map(|i| i.store.clone()).collect();
    store_ids.sort();
    store_ids.dedup();

    let mut found_any = false;

    for store in &store_ids {
        let base_games: Vec<_> = report
            .installs
            .iter()
            .filter(|i| &i.store == store && i.kind == InstallKind::BaseGame)
            .collect();

        if base_games.is_empty() {
            continue;
        }

        found_any = true;
        let count_str = if base_games.len() == 1 {
            "1 game".to_string()
        } else {
            format!("{} games", base_games.len())
        };
        println!("{} ({}):", store, count_str);

        for bg in base_games {
            let add_on_count = report
                .installs
                .iter()
                .filter(|i| {
                    &i.store == store
                        && i.kind == InstallKind::AddOn
                        && i.parent_product.as_deref() == Some(&bg.product)
                })
                .count();

            // The id is what `games instance create` takes, so it is shown beside the name rather
            // than left for the reader to find in `games list`.
            if add_on_count == 0 {
                println!("  - {} [{}]", bg.name, install_id(bg));
            } else if add_on_count == 1 {
                println!("  - {} [{}] (1 add-on)", bg.name, install_id(bg));
            } else {
                println!(
                    "  - {} [{}] ({} add-ons)",
                    bg.name,
                    install_id(bg),
                    add_on_count
                );
            }
        }
    }

    let tools: Vec<_> = report
        .installs
        .iter()
        .filter(|i| i.kind == InstallKind::Tool)
        .collect();

    if !tools.is_empty() {
        found_any = true;
        println!("Tools ({}):", tools.len());
        for tool in tools {
            println!("  - {} ({}) [{}]", tool.name, tool.store, install_id(tool));
        }
    }

    if !found_any {
        println!("No game installs discovered.");
    }

    if !report.warnings.is_empty() {
        println!("Warnings:");
        for w in &report.warnings {
            println!("  - [{}]: {}", w.store, w.message);
        }
    }
}

fn print_games_list(
    registry: &agora_core::game_registry::GameRegistry,
    inventory: &agora_core::game_registry::GameInventory,
) {
    for game in registry.games() {
        let source_str = match registry.source_for(&game.id) {
            Some(agora_core::game_registry::PackageSource::Compiled { crate_name }) => {
                format!(" (compiled: {crate_name})")
            }
            Some(agora_core::game_registry::PackageSource::Plugin { plugin_id }) => {
                format!(" (plugin: {plugin_id})")
            }
            None => String::new(),
        };
        println!("{} ({}){}", game.name, game.id, source_str);
        if game.stores.is_empty() {
            println!("  Agora manages its installs itself");
            continue;
        }

        let matching_installs: Vec<_> = inventory
            .installs
            .iter()
            .filter(|i| i.game == game.id)
            .collect();

        if matching_installs.is_empty() {
            println!("  No installs found.");
            continue;
        }

        for inst in matching_installs {
            let (version_str, build_str) = match &inst.runtime {
                agora_core::game_registry::RuntimeResolution::Identified { runtime, .. } => {
                    let v = runtime.version.clone();
                    let b = runtime
                        .build
                        .as_deref()
                        .map(|b| format!("build {b}"))
                        .unwrap_or_else(|| "no build".to_string());
                    (v, b)
                }
                agora_core::game_registry::RuntimeResolution::Unidentified { reasons } => {
                    let v = if reasons.is_empty() {
                        "version unknown".to_string()
                    } else {
                        format!("version unknown ({})", reasons.join(", "))
                    };
                    let b = inst
                        .discovered
                        .store_build
                        .as_deref()
                        .map(|b| format!("build {b}"))
                        .unwrap_or_else(|| "no build".to_string());
                    (v, b)
                }
            };

            let vol_str = match &inst.discovered.volume {
                Some(v) => format!(
                    "{} ({})",
                    v.filesystem,
                    if v.supports_hardlinks {
                        "hardlinks supported"
                    } else {
                        "hardlinks unsupported"
                    }
                ),
                None => "unknown volume".to_string(),
            };

            let add_ons_str = match inst.add_ons.len() {
                0 => "0 add-ons".to_string(),
                1 => "1 add-on".to_string(),
                n => format!("{n} add-ons"),
            };

            println!(
                "  - {} [{}]: {}, {}, {}, {}, {}",
                inst.discovered.store,
                inst.install_id,
                version_str,
                build_str,
                inst.discovered.location.display(),
                vol_str,
                add_ons_str,
            );
        }
    }

    println!(
        "Other games found (not supported yet): {}",
        inventory.unsupported.len()
    );
    for u in &inventory.unsupported {
        println!("  - {}", u.name);
    }
}
