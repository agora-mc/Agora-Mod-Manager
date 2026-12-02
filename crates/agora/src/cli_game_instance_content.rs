use clap::Subcommand;

use crate::cli_game_catalog::installer_guidance_lines;
use crate::cli_game_content::exit_with_error;
use crate::exit_code_from_launcher_error;

#[derive(Subcommand)]
pub(crate) enum InstanceContentCmd {
    /// Add a content item to an instance.
    Add {
        /// Instance ID to add content to.
        instance_id: String,
        /// Content item ID or prefix.
        item_id: String,
        /// Subdirectory in game folder to mount content under.
        #[arg(long)]
        into: Option<String>,
        /// Subfolder of the item to deploy.
        #[arg(long)]
        from: Option<String>,
    },
    /// List content items in an instance in priority order.
    List {
        /// Instance ID to list content for.
        instance_id: String,
    },
    /// Remove a content item from an instance.
    Remove {
        /// Instance ID to remove content from.
        instance_id: String,
        /// Content item ID or prefix.
        item_id: String,
    },
    /// Enable a content item in an instance.
    Enable {
        /// Instance ID.
        instance_id: String,
        /// Content item ID or prefix.
        item_id: String,
    },
    /// Disable a content item in an instance.
    Disable {
        /// Instance ID.
        instance_id: String,
        /// Content item ID or prefix.
        item_id: String,
    },
    /// Move a content item to a new position (1-based, lowest priority first).
    Move {
        /// Instance ID.
        instance_id: String,
        /// Content item ID or prefix.
        item_id: String,
        /// Target 1-based position.
        position: usize,
    },
    /// Configure whether an instance deploys its own copies of a content item's files.
    OwnCopy {
        /// Instance ID.
        instance_id: String,
        /// Content item ID or prefix.
        item_id: String,
        /// "on" or "off".
        state: String,
    },
}

pub(crate) fn run_instance_content_command(
    ctx: &agora_core::ctx::Ctx,
    action: InstanceContentCmd,
    json: bool,
    while_running: bool,
) -> anyhow::Result<()> {
    match action {
        InstanceContentCmd::Add {
            instance_id,
            item_id,
            into,
            from,
        } => {
            use agora_core::game_deploy::{AddToInstance, AddToInstanceError};

            // Where the item went: the caller's own `--into`/`--from`, or what the
            // game's content rules say (the same call the desktop makes).
            let (added_item, layer) = if into.is_some() || from.is_some() {
                match agora_core::game_deploy::add_content_while_running(
                    ctx,
                    &instance_id,
                    &item_id,
                    into.as_deref(),
                    from.as_deref(),
                    while_running,
                ) {
                    Ok(layer) => (item_id.clone(), Box::new(layer)),
                    Err(e) => exit_with_error(json, &e.to_string()),
                }
            } else {
                match agora_core::game_deploy::add_to_instance_while_running(
                    ctx,
                    &instance_id,
                    &item_id,
                    while_running,
                ) {
                    Ok(AddToInstance::Added {
                        item_id: added_item,
                        layer,
                        placement_reason,
                        thunderstore,
                    }) => {
                        if let Some(package) = thunderstore {
                            if !json {
                                println!(
                                    "Thunderstore package {} {}: {}",
                                    package.package_id, package.version, package.summary
                                );
                                println!(
                                "Added content '{added_item}' to instance '{instance_id}' (mount: '')."
                            );
                            }
                            for dep in &package.missing_dependencies {
                                eprintln!(
                                    "Warning: {} needs {}; it is not in this instance",
                                    package.package_name, dep
                                );
                            }
                            if json {
                                let out = serde_json::json!({
                                    "status": "added",
                                    "instance_id": instance_id,
                                    "item_id": added_item,
                                    "layer_id": layer.id.as_str(),
                                    "mount_path": layer.mount_path.as_str(),
                                    "source_path": layer.source_path.as_str(),
                                    "thunderstore": {
                                        "package": package.package_id,
                                        "version": package.version,
                                        "summary": package.summary,
                                        "missing_dependencies": package.missing_dependencies,
                                    }
                                });
                                println!("{}", serde_json::to_string_pretty(&out)?);
                            }
                            return Ok(());
                        }
                        if let (false, Some(reason)) = (json, placement_reason) {
                            println!("{reason}");
                        }
                        (added_item, layer)
                    }
                    Ok(AddToInstance::NeedsInstaller {
                        reason, top_level, ..
                    }) => {
                        let command = format!(
                            "agora games content fomod install {item_id} --instance {instance_id}"
                        );
                        // Not added, and not a failure: a decision is needed (exit 71,
                        // docs/CLI.md). The same outcome as `games catalog install`.
                        let code = exit_code_from_launcher_error(
                            &agora_core::error::LauncherError::UserDecisionRequired,
                        );
                        if json {
                            let out = serde_json::json!({
                                "status": "needs_installer",
                                "error": format!(
                                    "This archive has a FOMOD installer: {reason}. Run `{command} --defaults`, or pick options with `--choose \"Step/Group/Plugin\"` (see `agora games content fomod show {item_id}`)."
                                ),
                                "reason": reason,
                                "top_level": top_level,
                                "installer_command": command,
                                "exitCode": code,
                            });
                            eprintln!("{}", serde_json::to_string_pretty(&out)?);
                        } else {
                            for line in installer_guidance_lines(&reason, &item_id, &command) {
                                println!("{line}");
                            }
                        }
                        std::process::exit(code);
                    }
                    Err(AddToInstanceError::UnknownGame(game)) => {
                        exit_with_error(json, &format!("Game definition not found for {game}"))
                    }
                    Err(AddToInstanceError::NoContentLayout { game_id, .. }) => {
                        if json {
                            exit_with_error(
                            json,
                            "Game definition has no content layout. Specify --into (and --from).",
                        )
                        } else {
                            eprintln!("Error: Game definition '{game_id}' has no content layout. Specify --into (and --from).");
                            std::process::exit(1);
                        }
                    }
                    Err(AddToInstanceError::PlacementUnknown { top_level, note }) => {
                        if json {
                            let mut out = serde_json::json!({
                                "status": "error",
                                "error": "Cannot determine placement for content",
                                "top_level": top_level,
                                "exitCode": 1,
                            });
                            if let Some(note) = &note {
                                out["note"] = serde_json::json!(note);
                            }
                            eprintln!("{}", serde_json::to_string_pretty(&out)?);
                        } else {
                            eprintln!("Error: Cannot determine placement for content.");
                            if let Some(note) = &note {
                                eprintln!("{note}");
                            }
                            eprintln!("Top-level entries: {}", top_level.join(", "));
                            eprintln!("Specify --into (and --from) to place manually.");
                        }
                        std::process::exit(1);
                    }
                    Err(AddToInstanceError::Classify(message)) => {
                        exit_with_error(json, &format!("Cannot place the content: {message}"));
                    }
                    Err(e) => exit_with_error(json, &e.to_string()),
                }
            };

            if json {
                let out = serde_json::json!({
                    "status": "added",
                    "instance_id": instance_id,
                    "item_id": added_item,
                    "layer_id": layer.id.as_str(),
                    "mount_path": layer.mount_path.as_str(),
                    "source_path": layer.source_path.as_str(),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                let from_note = if layer.source_path.as_str().is_empty() {
                    String::new()
                } else {
                    format!(" (from '{}')", layer.source_path.as_str())
                };
                println!(
                "Added content '{added_item}' to instance '{instance_id}' (mount: '{}'{from_note}).",
                layer.mount_path.as_str()
            );
            }
        }
        InstanceContentCmd::List { instance_id } => {
            let manifest = match agora_core::game_instance::get_manifest(ctx, &instance_id) {
                Ok(m) => m,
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
            };

            let mut items = Vec::new();
            for (idx, layer) in manifest
                .layers
                .layers()
                .iter()
                .filter(|l| matches!(l.source, agora_game_api::LayerSource::Content { .. }))
                .enumerate()
            {
                if let agora_game_api::LayerSource::Content { content } = &layer.source {
                    items.push(serde_json::json!({
                        "position": idx + 1,
                        "item_id": content,
                        "layer_id": layer.id.as_str(),
                        "enabled": layer.enabled,
                        "own_copy": layer.own_copy,
                        "mount_path": layer.mount_path.as_str(),
                        "source_path": layer.source_path.as_str(),
                    }));
                }
            }

            if json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if items.is_empty() {
                println!("No content items found for instance '{instance_id}'.");
            } else {
                println!(
                    "{:<4} {:<18} {:<10} {:<10} Mount Path",
                    "#", "Item ID", "Enabled", "Own Copy"
                );
                for it in &items {
                    let pos = it["position"].as_u64().unwrap_or(0);
                    let item_id = it["item_id"].as_str().unwrap_or("");
                    let short_id = if item_id.len() > 16 {
                        &item_id[..16]
                    } else {
                        item_id
                    };
                    let enabled = if it["enabled"].as_bool().unwrap_or(false) {
                        "yes"
                    } else {
                        "no"
                    };
                    let own_copy = if it["own_copy"].as_bool().unwrap_or(false) {
                        "yes"
                    } else {
                        "no"
                    };
                    let mount = it["mount_path"].as_str().unwrap_or("");
                    let source = it["source_path"].as_str().unwrap_or("");
                    let mount_display = if source.is_empty() {
                        mount.to_string()
                    } else if mount.is_empty() {
                        format!("(from {source})")
                    } else {
                        format!("{mount} (from {source})")
                    };
                    println!(
                        "{:<4} {:<18} {:<10} {:<10} {}",
                        pos, short_id, enabled, own_copy, mount_display
                    );
                }
            }
        }
        InstanceContentCmd::Remove {
            instance_id,
            item_id,
        } => {
            match agora_core::game_deploy::remove_content_while_running(
                ctx,
                &instance_id,
                &item_id,
                while_running,
            ) {
                Ok(()) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "removed",
                            "instance_id": instance_id,
                            "item_id": item_id,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Removed content '{item_id}' from instance '{instance_id}'.");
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
        InstanceContentCmd::Enable {
            instance_id,
            item_id,
        } => {
            match agora_core::game_deploy::set_content_enabled_while_running(
                ctx,
                &instance_id,
                &item_id,
                true,
                while_running,
            ) {
                Ok(()) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "enabled",
                            "instance_id": instance_id,
                            "item_id": item_id,
                            "enabled": true,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Enabled content '{item_id}' in instance '{instance_id}'.");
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
        InstanceContentCmd::Disable {
            instance_id,
            item_id,
        } => {
            match agora_core::game_deploy::set_content_enabled_while_running(
                ctx,
                &instance_id,
                &item_id,
                false,
                while_running,
            ) {
                Ok(()) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "disabled",
                            "instance_id": instance_id,
                            "item_id": item_id,
                            "enabled": false,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!("Disabled content '{item_id}' in instance '{instance_id}'.");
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
        InstanceContentCmd::Move {
            instance_id,
            item_id,
            position,
        } => {
            if position == 0 {
                if json {
                    let out = serde_json::json!({
                        "status": "error",
                        "error": "position must be 1 or greater",
                        "exitCode": 1,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    eprintln!("Error: position must be 1 or greater");
                }
                std::process::exit(1);
            }
            let new_index = position - 1;
            match agora_core::game_deploy::move_content_while_running(
                ctx,
                &instance_id,
                &item_id,
                new_index,
                while_running,
            ) {
                Ok(()) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "moved",
                            "instance_id": instance_id,
                            "item_id": item_id,
                            "position": position,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        println!(
                        "Moved content '{item_id}' to position {position} in instance '{instance_id}'."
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
        InstanceContentCmd::OwnCopy {
            instance_id,
            item_id,
            state,
        } => {
            let own_copy = match state.to_ascii_lowercase().as_str() {
                "on" | "true" | "1" => true,
                "off" | "false" | "0" => false,
                _ => {
                    if json {
                        let out = serde_json::json!({
                            "status": "error",
                            "error": format!("invalid state '{state}': expected 'on' or 'off'"),
                            "exitCode": 1,
                        });
                        eprintln!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        eprintln!("Error: invalid state '{state}': expected 'on' or 'off'");
                    }
                    std::process::exit(1);
                }
            };
            match agora_core::game_deploy::set_content_own_copy_while_running(
                ctx,
                &instance_id,
                &item_id,
                own_copy,
                while_running,
            ) {
                Ok(()) => {
                    if json {
                        let out = serde_json::json!({
                            "status": "own_copy_set",
                            "instance_id": instance_id,
                            "item_id": item_id,
                            "own_copy": own_copy,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        let s = if own_copy { "on" } else { "off" };
                        println!(
                        "Set own-copy to {s} for content '{item_id}' in instance '{instance_id}'."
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
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn games_instance_content_add_parses_into_and_from() {
        use super::InstanceContentCmd;
        use crate::cli_game_instances::GameInstanceCmd;
        use crate::cli_games::GamesCmd;
        let cli = Cli::try_parse_from([
            "agora", "games", "instance", "content", "add", "my-inst", "item123", "--into", "Data",
            "--from", "MyMod",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Games {
                while_running: _,
                action:
                    GamesCmd::Instance {
                        action:
                            GameInstanceCmd::Content {
                                action:
                                    InstanceContentCmd::Add {
                                        instance_id,
                                        item_id,
                                        into,
                                        from,
                                    },
                            },
                    },
            } => {
                assert_eq!(instance_id, "my-inst");
                assert_eq!(item_id, "item123");
                assert_eq!(into.as_deref(), Some("Data"));
                assert_eq!(from.as_deref(), Some("MyMod"));
            }
            _ => panic!("wrong command variant"),
        }
    }

    #[test]
    fn games_instance_content_own_copy_parses() {
        use super::InstanceContentCmd;
        use crate::cli_game_instances::GameInstanceCmd;
        use crate::cli_games::GamesCmd;
        let cli = Cli::try_parse_from([
            "agora", "games", "instance", "content", "own-copy", "my-inst", "item123", "on",
        ])
        .expect("should parse");
        match cli.command {
            Commands::Games {
                while_running: _,
                action:
                    GamesCmd::Instance {
                        action:
                            GameInstanceCmd::Content {
                                action:
                                    InstanceContentCmd::OwnCopy {
                                        instance_id,
                                        item_id,
                                        state,
                                    },
                            },
                    },
            } => {
                assert_eq!(instance_id, "my-inst");
                assert_eq!(item_id, "item123");
                assert_eq!(state, "on");
            }
            _ => panic!("wrong command variant"),
        }
    }
}
