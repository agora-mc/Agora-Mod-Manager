//! `agora plugin official list|install|update|rollback`.
//!
//! An adapter over `PluginService`. Which plugins are official, what a download
//! must hash to, and whether an installed copy still counts are decided by core
//! against the signed registry; nothing here re-derives any of it.

use agora_core::plugins::{
    InstallPreview, OfficialInstallState, OfficialPluginInfo, OfficialStatus, PluginService,
    UpdateOutcome,
};
use clap::Subcommand;
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum OfficialCmd {
    /// List the official plugins the signed catalog offers and where each stands.
    List,
    /// Install an official plugin that is not installed yet.
    Install {
        /// Plugin id, for example `acme.fixture`.
        id: String,
        #[arg(
            long,
            help = "Accept the capabilities the package asks for, and let it run its code if it has any"
        )]
        yes: bool,
        #[arg(long, help = "Install without allowing the plugin's code to run")]
        no_code: bool,
        #[arg(
            long,
            value_name = "ZIP",
            help = "Install a local package file instead of downloading it; it must match the signed catalog's pin"
        )]
        file: Option<PathBuf>,
    },
    /// Move an installed plugin to the catalog's current official version.
    Update {
        id: String,
        #[arg(
            long,
            help = "Accept capabilities the installed version was not granted"
        )]
        yes: bool,
        #[arg(
            long,
            value_name = "ZIP",
            help = "Update from a local package file instead of downloading it; it must match the signed catalog's pin"
        )]
        file: Option<PathBuf>,
    },
    /// Return an official plugin to the previous version the catalog keeps.
    Rollback {
        id: String,
        #[arg(
            long,
            help = "Accept capabilities the installed version was not granted"
        )]
        yes: bool,
    },
}

fn state_text(info: &OfficialPluginInfo) -> String {
    match info.state {
        OfficialInstallState::NotInstalled => "not installed".into(),
        OfficialInstallState::UpToDate => "installed".into(),
        OfficialInstallState::UpdateAvailable => "update available".into(),
        OfficialInstallState::NotOfficial => match &info.installed_status {
            Some(OfficialStatus::Unverified { reason }) => {
                format!("installed, blocked ({reason})")
            }
            Some(
                OfficialStatus::CatalogUnavailable { reason }
                | OfficialStatus::NotListed { reason },
            ) => format!("installed, loaded with a warning ({reason})"),
            _ => "installed, but not the official package".into(),
        },
    }
}

pub async fn run(service: &PluginService, action: OfficialCmd, json: bool) -> anyhow::Result<()> {
    match action {
        OfficialCmd::List => {
            let list = service.official_plugins()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
                return Ok(());
            }
            if let Some(reason) = &list.unavailable_reason {
                println!("{reason}");
                return Ok(());
            }
            let rows: Vec<Vec<String>> = list
                .plugins
                .iter()
                .map(|info| {
                    vec![
                        info.id.clone(),
                        info.name.clone(),
                        info.version.clone(),
                        info.installed_version.clone().unwrap_or_else(|| "-".into()),
                        info.game_ids.join(", "),
                        match &info.problem {
                            Some(problem) => format!("unavailable: {problem}"),
                            None => state_text(info),
                        },
                    ]
                })
                .collect();
            crate::print_table(
                &["ID", "Name", "Latest", "Installed", "Games", "Status"],
                &rows,
            );
        }
        OfficialCmd::Install {
            id,
            yes,
            no_code,
            file,
        } => {
            let plugin_id = crate::cli_plugins::parse_plugin_id(&id)?;
            // `--yes` is the answer to both questions; `--no-code` withholds the
            // second. Core only applies the code answer to a first install.
            let consent = agora_core::plugins::Consent {
                capabilities: yes,
                scripts: yes && !no_code,
                previewed_digest: None,
            };
            // A local package may replace an installed copy (the pin still has
            // to match); say so rather than calling it a first install.
            let was_installed = match &file {
                Some(_) => service.installed_version(plugin_id.as_str())?.is_some(),
                None => false,
            };
            let outcome = match file {
                Some(path) => {
                    service
                        .install_official_from_file(plugin_id.as_str(), &path, consent)
                        .await?
                }
                None => {
                    service
                        .install_official(plugin_id.as_str(), consent, &service.http_fetcher())
                        .await?
                }
            };
            report(&id, outcome, install_verb(was_installed), json, no_code)?;
        }
        OfficialCmd::Update { id, yes, file } => {
            let plugin_id = crate::cli_plugins::parse_plugin_id(&id)?;
            let outcome = match file {
                Some(path) => {
                    service
                        .update_official_from_file(plugin_id.as_str(), &path, yes)
                        .await?
                }
                None => {
                    service
                        .update_official(plugin_id.as_str(), yes, &service.http_fetcher())
                        .await?
                }
            };
            report(&id, outcome, "Updated", json, false)?;
        }
        OfficialCmd::Rollback { id, yes } => {
            let plugin_id = crate::cli_plugins::parse_plugin_id(&id)?;
            let outcome = service
                .rollback_official(plugin_id.as_str(), yes, &service.http_fetcher())
                .await?;
            report(&id, outcome, "Rolled back", json, false)?;
        }
    }
    Ok(())
}

fn install_verb(was_installed: bool) -> &'static str {
    if was_installed {
        "Updated"
    } else {
        "Installed"
    }
}

fn report(
    id: &str,
    outcome: UpdateOutcome,
    verb: &str,
    json: bool,
    no_code_available: bool,
) -> anyhow::Result<()> {
    if json {
        // Nothing was installed: a decision is needed, so `--json` gets what
        // was asked for and the process ends with the decision code (71)
        // instead of reporting a job that did not happen.
        if let UpdateOutcome::NeedsConsent { preview } = &outcome {
            crate::cli_plugins::stop_for_consent(
                true,
                crate::cli_plugins::consent_envelope(id, preview),
            );
        }
        let mut value = serde_json::to_value(&outcome)?;
        if matches!(outcome, UpdateOutcome::Installed { .. }) {
            if let serde_json::Value::Object(map) = &mut value {
                // The human report distinguishes a first install from a local
                // package replacing an existing copy; --json must say too.
                map.insert("action".into(), serde_json::Value::String(verb.to_string()));
            }
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    match outcome {
        UpdateOutcome::Installed { plugin } => {
            println!("{verb} official plugin {} v{}.", plugin.id, plugin.version);
        }
        // Not applied and not an error: the package is fine, it just wants
        // something the person has not agreed to yet.
        UpdateOutcome::NeedsConsent { preview } => {
            println!(
                "Not installed. Version {} of {id} asks for:",
                preview.manifest.version
            );
            print_code_question(&preview);
            for capability in &preview.added_capabilities {
                println!("  - {capability}");
            }
            for host in &preview.added_hosts {
                println!("  - may contact {host}");
            }
            for extra in &preview.also_installs {
                println!();
                println!(
                    "It also installs {} v{} (needed by {}):",
                    extra.manifest.name, extra.manifest.version, preview.manifest.name
                );
                print_code_question(extra);
                for capability in &extra.added_capabilities {
                    println!("  - {capability}");
                }
                for host in &extra.added_hosts {
                    println!("  - may contact {host}");
                }
                if extra.added_capabilities.is_empty() && extra.added_hosts.is_empty() {
                    println!("  - nothing beyond what it does already");
                }
            }
            println!();
            let has_code =
                preview.runs_code || preview.also_installs.iter().any(|extra| extra.runs_code);
            if no_code_available && has_code {
                println!(
                    "Re-run with --yes to accept and allow code, or --yes --no-code to accept \
                     without running it, once the person using this computer has agreed."
                );
            } else {
                println!(
                    "Re-run with --yes to accept, once the person using this computer has agreed."
                );
            }
            // Not applied and not a fault of the package: it is fine, it just
            // wants something the person using this computer has not agreed to
            // yet. Stopping is the correct outcome, so the process ends with
            // the decision code rather than success.
            crate::cli_plugins::stop_for_consent(
                false,
                crate::cli_plugins::consent_envelope(id, &preview),
            );
        }
    }
    Ok(())
}

/// The same three lines the app shows for each package that runs code.
fn print_code_question(preview: &InstallPreview) {
    if !preview.runs_code {
        return;
    }
    let manifest = &preview.manifest;
    let name = &manifest.name;
    println!("{name} runs code.");
    if preview.official {
        println!("  This is an official Agora plugin. Allowing its code is strongly recommended.");
    }
    match (preview.official, manifest.without_code.as_deref()) {
        (true, Some(text)) => {
            println!("  Without its code, {name} will be missing features. {text}");
        }
        (false, Some(text)) => {
            println!(
                "  Without its code, {name} will be missing features. The plugin says: \u{201c}{text}\u{201d}"
            );
        }
        (_, None) => {
            println!("  Without its code, {name} will be missing the features its code provides.");
        }
    }
    println!(
        "  You can allow it later with `agora plugin scripts {} allow`.",
        manifest.id
    );
}

#[cfg(test)]
mod tests {
    use super::{install_verb, InstallPreview};

    #[test]
    fn a_local_package_replacing_an_installed_plugin_says_updated() {
        assert_eq!(install_verb(false), "Installed");
        assert_eq!(install_verb(true), "Updated");
    }

    /// The Creation Engine package in this repository asks for capabilities, a
    /// host and code, so it is a real consent request with no network and no
    /// catalog: exactly what `plugin official install` without `--yes` stops
    /// on.
    fn creation_engine_preview() -> InstallPreview {
        let root =
            std::env::temp_dir().join(format!("agora-official-consent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create data root");
        let ctx = agora_core::ctx::CoreContext::for_testing(root.clone());
        ctx.paths.create_required_dirs().expect("create dirs");
        agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).expect("open db");
        let service = crate::cli_plugins::plugin_service(&ctx);
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packages/official/creation-engine");
        let preview = service
            .preview_folder(&folder)
            .expect("the Creation Engine package previews");
        let _ = std::fs::remove_dir_all(&root);
        preview
    }

    #[test]
    fn a_consent_stop_says_so_with_the_decision_code_and_what_is_asked() {
        let mut preview = creation_engine_preview();
        assert!(
            !preview.added_capabilities.is_empty(),
            "the fixture must ask for something the person can agree to"
        );

        let envelope = crate::cli_plugins::consent_envelope("agora.creation-engine", &preview);
        assert_eq!(
            crate::cli_plugins::consent_exit_code(),
            71,
            "the decision code, docs/CLI.md"
        );
        assert_eq!(envelope["status"], "needs_consent");
        assert_eq!(envelope["exitCode"], 71);
        assert_eq!(envelope["pluginId"], "agora.creation-engine");
        assert_eq!(envelope["action"], "install");
        assert_eq!(
            envelope["asked"]["capabilities"],
            serde_json::json!(preview.added_capabilities)
        );
        assert_eq!(
            envelope["asked"]["hosts"],
            serde_json::json!(preview.added_hosts)
        );
        assert_eq!(envelope["asked"]["runsCode"], preview.runs_code);

        // An update that widens what the installed copy may do says so.
        preview.replaces_version = Some("0.0.9".into());
        let envelope = crate::cli_plugins::consent_envelope("agora.creation-engine", &preview);
        assert_eq!(envelope["action"], "update");
    }
}
