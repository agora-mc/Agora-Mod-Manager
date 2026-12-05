//! `agora plugin` and `agora provider`: manage plugins, signing keys, and content providers.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agora_core::plugins::{CapabilityDescription, InstallPreview, PluginService, PluginSummary};
use clap::Subcommand;

use crate::{cli_misc_parity, cli_official, OutputFormat};

#[derive(Subcommand)]
pub(crate) enum ProviderCmd {
    /// List every content provider and whether it can be used right now.
    List,
    /// Switch a provider on. For a plugin's provider, this enables the plugin.
    Enable { provider_id: String },
    /// Switch a provider off. For a plugin's provider, this disables the plugin.
    Disable { provider_id: String },
    /// Search one provider directly.
    Search {
        provider_id: String,
        #[arg(default_value = "")]
        query: String,
        #[arg(long)]
        content_type: Option<String>,
    },
    /// Print the plan digest a curator pins as `sha256` for a `provider_pack`
    /// catalog entry. IDENTIFIER is `<provider-id>:<project-id>@<version-id>`.
    PlanDigest { identifier: String },
    #[command(flatten)]
    Parity(crate::cli_content_parity::ProviderParityCmd),
}

#[derive(Subcommand)]
pub(crate) enum PluginCmd {
    /// List installed plugins, including the core-resolved status and reason.
    #[command(visible_alias = "status")]
    List,
    /// Preview a package or development folder without installing it.
    Preview {
        #[command(subcommand)]
        source: PluginSourceCmd,
    },
    /// Check a development folder's manifest, crash rules and game packages without installing.
    ///
    /// Prints every lint problem with the file it came from and, for a rule or a
    /// field, its name. Exits non-zero if anything is wrong.
    Validate {
        /// Path to the plugin's development folder (the one holding agora-plugin.json).
        path: PathBuf,
    },
    /// Install a package or register a development folder.
    Install {
        #[command(subcommand)]
        source: PluginSourceCmd,
        /// Accept the manifest's requested capabilities without prompting.
        ///
        /// `global` so it is accepted on either side of the `package` /
        /// `development` subcommand. Both readings are natural, and a consent
        /// flag that silently fails to parse is the wrong thing to be strict
        /// about.
        #[arg(
            long,
            global = true,
            help = "Accept requested plugin capabilities, and let a plugin that has code run it, without prompting"
        )]
        yes: bool,
        /// Install a plugin that has code without allowing that code to run.
        ///
        /// Its permissions are still granted (with --yes or at the prompt). Allow
        /// it later with `plugin scripts <ID> allow`.
        #[arg(long, global = true)]
        no_code: bool,
    },
    /// Enable a previously disabled plugin.
    Enable { id: String },
    /// Disable a plugin without removing it.
    Disable { id: String },
    /// Remove a plugin; keep its stored data unless --purge-data is given.
    Remove {
        id: String,
        #[arg(long, help = "Also discard the plugin's stored data")]
        purge_data: bool,
    },
    /// Read the most recent lines from a plugin's log.
    Log {
        id: String,
        #[arg(long, default_value_t = 200, help = "Number of log lines to read")]
        lines: usize,
    },
    /// Disable every installed plugin as a recovery action.
    /// Run a command a plugin adds. Its permissions and code settings apply as in the app.
    Run {
        id: String,
        /// The command's export name, from the plugin's manifest.
        command: String,
        #[arg(long, help = "Arguments as JSON")]
        args: Option<String>,
    },
    /// Run one of a plugin's checks against an instance and show what it found.
    Diagnose {
        id: String,
        /// The diagnostic's export name, from the plugin's manifest.
        diagnostic: String,
        instance: String,
    },
    /// Apply a fix a plugin's check offers. Shows what it will do and asks first unless --yes.
    Repair {
        id: String,
        /// The diagnostic that offers the fix.
        diagnostic: String,
        instance: String,
        /// The fix's ID, as `plugin diagnose` shows it.
        fix: String,
        #[arg(long, help = "Apply without asking")]
        yes: bool,
    },
    /// Run every plugin's pre-launch checks for an instance, without launching.
    #[command(name = "launch-checks")]
    LaunchChecks { instance: String },
    #[command(name = "disable-all")]
    DisableAll,
    /// Allow or stop one plugin's code (scripts). Data-only plugins have none.
    ///
    /// Each plugin that has code runs it only if you allowed it, and one plugin's
    /// answer never affects another's. `deny` also stops it now.
    Scripts {
        id: String,
        #[arg(value_parser = ["allow", "deny"])]
        choice: String,
    },
    /// Engage the emergency stop: no plugin code runs, official plugins included.
    ///
    /// Stops what is running now and until `resume`. Data-only plugins (game
    /// packages) run no code and are not affected.
    Stop,
    /// Release the emergency stop. Plugins you allowed to run code run again.
    Resume,
    /// Official plugins: packages Agora's signed catalog vouches for.
    ///
    /// Downloaded from the URL the catalog names and checked against the size
    /// and SHA-256 it pins before anything is unpacked. An official plugin
    /// loads without the community-plugins switch while it still matches.
    Official {
        #[command(subcommand)]
        action: crate::cli_official::OfficialCmd,
    },
    /// Show a plugin's declared settings and their current values.
    Settings {
        /// Plugin id.
        id: String,
    },
    /// Set one of a plugin's settings. VALUE is read as JSON (`true`, `42`,
    /// `"text"`); text that is not valid JSON is taken as a plain string.
    Set {
        /// Plugin id.
        id: String,
        /// Setting key, as declared by the plugin.
        key: String,
        /// New value.
        value: String,
    },
    /// Ask a plugin's publisher whether there is a newer release.
    ///
    /// Fetches only the signed metadata, never a package. With no id, checks
    /// every plugin that came with an update source.
    #[command(name = "check-update")]
    CheckUpdate {
        /// Plugin id. Omit to check all of them.
        id: Option<String>,
    },
    /// Download and install the release the publisher is offering.
    Update {
        id: String,
        #[arg(
            long,
            help = "Accept capabilities the installed version was not granted"
        )]
        yes: bool,
        #[arg(
            long,
            help = "Allow the scripts in the new version to run (a separate choice from --yes)"
        )]
        allow_scripts: bool,
    },
    /// Finish or undo a plugin install or uninstall interrupted by a crash (MASTER_SPEC §32.11).
    ///
    /// With no id, recovers every plugin whose install was interrupted, doing only what the
    /// journal proves is safe, and lists what needs a hand.
    ///
    /// `--restore` puts a verified previous version back and saves the replacement in a separate
    /// folder. `--discard` drops the verified stash after a committed install. `--keep-aside`
    /// preserves both copies and can also archive a legacy stash. These directions require --yes.
    Recover {
        /// Plugin id. Omit to recover every interrupted install the safe way.
        id: Option<String>,
        #[arg(
            long,
            requires = "id",
            conflicts_with = "discard",
            conflicts_with = "keep_aside",
            help = "Restore the verified previous version and keep its replacement aside"
        )]
        restore: bool,
        #[arg(
            long,
            requires = "id",
            conflicts_with = "keep_aside",
            help = "Drop the verified stash for a committed install"
        )]
        discard: bool,
        #[arg(
            long,
            requires = "id",
            help = "Preserve both copies, including any legacy stash"
        )]
        keep_aside: bool,
        #[arg(
            long,
            help = "Confirm the direction given by --restore, --discard or --keep-aside"
        )]
        yes: bool,
    },
    /// Put a plugin's stored data back to the copy kept before its last
    /// data-shape change.
    ///
    /// Never runs on its own. A copy is kept when an update changes how a
    /// plugin stores data; going back to it also discards anything written
    /// since, so it is always a decision.
    #[command(name = "restore-data")]
    RestoreData {
        id: String,
        #[arg(long, help = "Skip the confirmation prompt")]
        yes: bool,
    },
    /// Generate an Ed25519 signing key for publishing updates.
    ///
    /// Author tooling. The private key is written to a file you keep; Agora
    /// never stores it, never reads it again, and cannot recover it.
    #[command(name = "keygen")]
    Keygen {
        /// Where to write the private key. The public half is printed.
        #[arg(long)]
        out: PathBuf,
        /// Label recorded alongside the key, echoed by signatures.
        #[arg(long, default_value = "default")]
        key_id: String,
    },
    /// Sign an update document in place.
    ///
    /// Reads the document, signs the normalized form, and writes it back with
    /// the signature attached.
    Sign {
        /// The update document to sign.
        document: PathBuf,
        /// Private key file produced by `keygen`.
        #[arg(long)]
        key: PathBuf,
        /// Key id to record in the signature. Defaults to the one the
        /// document already names, if it names one.
        #[arg(long)]
        key_id: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum PluginSourceCmd {
    /// Inspect or install a packaged plugin archive.
    Package { path: PathBuf },
    /// Inspect or register a plugin development folder in place.
    Development { path: PathBuf },
}

/// One line for a verdict, from its serialised form.
///
/// Reads the JSON rather than the enum so the CLI prints exactly the shape it
/// would emit under `--json`; a divergence between the two is the kind of bug
/// nobody notices until someone scripts against it.
fn describe_verdict(verdict: &serde_json::Value) -> String {
    let state = verdict["state"].as_str().unwrap_or("");
    let text = |key: &str| verdict[key].as_str().unwrap_or("?").to_string();
    match state {
        "upToDate" => "up to date".into(),
        "available" => {
            let notes = verdict["notes"].as_str().unwrap_or("");
            let line = format!("{} -> {} available", text("from"), text("to"));
            if notes.is_empty() {
                line
            } else {
                format!("{line} — {notes}")
            }
        }
        // Deliberately not folded into "up to date": a plugin held back by the
        // host version is a thing the user can act on, and saying it is
        // current would stop them looking.
        "needsNewerHost" => format!(
            "{} is available but needs an Agora matching {}",
            text("latest"),
            text("requires")
        ),
        "installedIsNewer" => format!(
            "installed {} is newer than the published {}",
            text("installed"),
            text("latest")
        ),
        "noReleases" => "the publisher lists no releases".into(),
        other => format!("unrecognised result `{other}`"),
    }
}

/// Write a new Ed25519 private key and return its public half as a
/// `PublicKey` ready to paste into a package.
///
/// Refuses to overwrite an existing file. Overwriting a signing key is never
/// what someone meant, and doing it silently would destroy the only copy of
/// something that cannot be regenerated.
fn generate_signing_key(out: &Path, key_id: &str) -> anyhow::Result<serde_json::Value> {
    use base64::Engine as _;
    use rand::RngCore as _;

    if out.exists() {
        anyhow::bail!(
            "{} already exists. Refusing to overwrite a signing key.",
            out.display()
        );
    }
    let mut seed = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut seed);
    let signing = ed25519_dalek::SigningKey::from_bytes(&seed);
    let engine = base64::engine::general_purpose::STANDARD;

    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    // The file is the secret, so it is written once, with a trailing newline
    // and nothing else — no id, no comment, nothing that invites someone to
    // paste the whole file somewhere thinking it is the public half.
    std::fs::write(out, format!("{}\n", engine.encode(signing.to_bytes())))?;
    restrict_to_owner(out);

    Ok(serde_json::json!({
        "id": key_id,
        "algorithm": "ed25519",
        "publicKey": engine.encode(signing.verifying_key().to_bytes()),
    }))
}

/// Best-effort: make a private key file readable only by its owner.
///
/// On Windows the meaningful control is the directory ACL, which is not ours
/// to change, so this is a no-op there rather than a false assurance.
#[cfg(unix)]
fn restrict_to_owner(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_to_owner(_path: &Path) {}

/// Sign an update document in place, returning the key id used.
fn sign_update_document(
    document: &Path,
    key: &Path,
    key_id: Option<&str>,
) -> anyhow::Result<String> {
    use agora_plugin_api::distribution::{Signature, UpdateDocument};
    use base64::Engine as _;
    use ed25519_dalek::Signer as _;

    let engine = base64::engine::general_purpose::STANDARD;
    let key_text = std::fs::read_to_string(key)
        .map_err(|e| anyhow::anyhow!("could not read {}: {e}", key.display()))?;
    let raw = engine
        .decode(key_text.trim())
        .map_err(|_| anyhow::anyhow!("{} is not a base64 private key", key.display()))?;
    let raw: [u8; 32] = raw
        .try_into()
        .map_err(|_| anyhow::anyhow!("{} is not a 32-byte Ed25519 key", key.display()))?;
    let signing = ed25519_dalek::SigningKey::from_bytes(&raw);

    let text = std::fs::read_to_string(document)
        .map_err(|e| anyhow::anyhow!("could not read {}: {e}", document.display()))?;
    // Parsed as a draft: requiring a valid signature in order to produce one
    // is a requirement nobody can meet. Everything else about the document is
    // still checked, so signing one with a bad release in it fails here rather
    // than at every user who later fetches it.
    let mut parsed =
        UpdateDocument::parse_draft(&text).map_err(|e| anyhow::anyhow!("{}", e.message))?;

    let key_id = match key_id {
        Some(explicit) => explicit.to_string(),
        None => parsed
            .signatures
            .first()
            .map(|signature| signature.key_id.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "this document does not say which key signs it. Pass --key-id, or add a \
                     `signatures` entry naming one."
                )
            })?,
    };

    // Signed over the document with `signatures` removed, so whatever
    // placeholder was in there cannot affect the result.
    let signature = signing.sign(&parsed.signing_bytes());
    parsed.signatures = vec![Signature {
        key_id: key_id.clone(),
        algorithm: "ed25519".into(),
        value: engine.encode(signature.to_bytes()),
    }];
    std::fs::write(document, serde_json::to_string_pretty(&parsed)?)?;
    Ok(key_id)
}

/// Ask before discarding data. The caller has already checked that somebody is
/// there to answer (`stdin` is a terminal); this only asks, and "no" leaves
/// everything as it is.
fn confirm_restore(id: &str) -> anyhow::Result<bool> {
    print!("Restore the saved copy of {id} data? [y/N]: ");
    std::io::stdout().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(
        input.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub(crate) fn plugin_service(ctx: &agora_core::ctx::Ctx) -> PluginService {
    let host: Arc<dyn agora_plugin_api::host::ScriptHost> =
        Arc::new(agora_plugin_host::QuickJsHost::new());
    PluginService::headless(ctx.clone(), host)
}

/// Build the plugin service when a game's rules or hooks live in a plugin script. Its bridge is
/// what lets those hooks run outside the plugin commands; without it a game check would report
/// that the rules failed instead of reading the order.
pub(crate) fn script_runtime_if_needed(ctx: &agora_core::ctx::Ctx) -> Option<PluginService> {
    let needed = ctx.games.games().any(|game| {
        game.load_orders
            .iter()
            .any(|order| order.rules.kind == "script" || order.format.is_script())
            || ctx
                .games
                .package_for(&game.id)
                .and_then(|package| package.definition().behaviours.as_ref())
                .is_some_and(|behaviours| behaviours.names_any())
    });
    if !needed {
        return None;
    }
    let service = plugin_service(ctx);
    // The bridge exists as soon as the service does, but its record of what is installed comes
    // from a reload. Without one, every activation would look like an unknown plugin.
    if let Err(error) = service.reload() {
        eprintln!("Warning: plugin records could not be read: {error}");
    }
    Some(service)
}

pub(crate) fn parse_plugin_id(raw: &str) -> anyhow::Result<agora_plugin_api::manifest::PluginId> {
    agora_plugin_api::manifest::PluginId::parse(raw).map_err(|error| {
        anyhow::Error::from(agora_core::error::LauncherError::Generic {
            code: "ERR_PLUGIN_ID_INVALID".into(),
            message: error.message,
        })
    })
}

fn preview_plugin_source(
    service: &PluginService,
    source: &PluginSourceCmd,
) -> anyhow::Result<InstallPreview> {
    Ok(match source {
        PluginSourceCmd::Package { path } => service.preview_package(path)?,
        PluginSourceCmd::Development { path } => service.preview_folder(path)?,
    })
}

fn install_plugin_source(
    service: &PluginService,
    source: PluginSourceCmd,
    consent: agora_core::plugins::Consent,
) -> anyhow::Result<PluginSummary> {
    Ok(match source {
        PluginSourceCmd::Package { path } => service.install_package(&path, consent)?,
        PluginSourceCmd::Development { path } => service.add_development_folder(&path, consent)?,
    })
}

/// Whether to let a plugin that has code run it: "<name> runs code. Allow it?"
///
/// Asked once, with the install, and only for a plugin that has code. Never
/// assumed: without `--yes` or a person at a terminal the answer is no, and the
/// plugin installs without running code.
fn accept_plugin_code(
    preview: &InstallPreview,
    json: bool,
    yes: bool,
    no_code: bool,
) -> anyhow::Result<bool> {
    if !preview.runs_code || no_code {
        return Ok(false);
    }
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        eprintln!(
            "{} runs code. It was installed without allowing that; rerun with --yes to allow it, or run `agora plugin scripts {} allow` once the person using this computer has agreed.",
            preview.manifest.name, preview.manifest.id
        );
        return Ok(false);
    }
    let prompt = format!("{} runs code. Allow it? [y/N]: ", preview.manifest.name);
    if json {
        eprint!("{prompt}");
        std::io::stderr().flush()?;
    } else {
        print!("{prompt}");
        std::io::stdout().flush()?;
    }
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(
        input.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// The consent an update is given. `--yes` confirms the release's capabilities;
/// running its scripts is a separate, explicit decision, so a non-interactive
/// yes can never allow code the person using this computer was not shown.
fn plugin_update_consent(yes: bool, allow_scripts: bool) -> agora_core::plugins::Consent {
    agora_core::plugins::Consent {
        capabilities: yes,
        scripts: allow_scripts,
        previewed_digest: None,
    }
}

/// The exit status of a command that stopped because the person using this
/// computer has not agreed yet: the decision code, `71`, which is
/// `ERR_USER_DECISION_REQUIRED` (docs/CLI.md, "Exit codes").
pub(crate) fn consent_exit_code() -> i32 {
    crate::exit_code_from_launcher_error(&agora_core::error::LauncherError::UserDecisionRequired)
}

/// What a command that stopped for consent was asking for, in the form a script
/// reads. The same facts the human text lists, plus the status and the code, so
/// `--json` says "waiting for the person" without anyone grepping prose.
pub(crate) fn consent_envelope(plugin_id: &str, preview: &InstallPreview) -> serde_json::Value {
    fn asked(preview: &InstallPreview) -> serde_json::Value {
        serde_json::json!({
            "capabilities": preview.added_capabilities,
            "hosts": preview.added_hosts,
            "runsCode": preview.runs_code,
        })
    }
    serde_json::json!({
        "status": "needs_consent",
        "exitCode": consent_exit_code(),
        "pluginId": plugin_id,
        "version": preview.manifest.version,
        "action": if preview.replaces_version.is_some() { "update" } else { "install" },
        "asked": asked(preview),
        "alsoInstalls": preview
            .also_installs
            .iter()
            .map(|extra| {
                serde_json::json!({
                    "pluginId": extra.manifest.id,
                    "name": extra.manifest.name,
                    "version": extra.manifest.version,
                    "capabilities": extra.added_capabilities,
                    "hosts": extra.added_hosts,
                    "runsCode": extra.runs_code,
                })
            })
            .collect::<Vec<_>>(),
    })
}

/// Stop because nothing may be applied until the person using this computer
/// agrees.
///
/// The caller has already printed what the package asks for. In `--json` mode
/// one envelope goes to stderr — stdout carries a successful result only — and
/// the process ends with the decision code, so a script can tell "waiting for
/// the person" from "installed" without reading the text.
pub(crate) fn stop_for_consent(json: bool, envelope: serde_json::Value) -> ! {
    if json {
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&envelope).unwrap_or_default()
        );
    }
    let _ = std::io::stdout().flush();
    std::process::exit(consent_exit_code())
}

fn print_plugin_preview(
    preview: &InstallPreview,
    json: bool,
    to_stderr: bool,
) -> anyhow::Result<()> {
    if json {
        let rendered = serde_json::to_string_pretty(preview)?;
        if to_stderr {
            eprintln!("{rendered}");
        } else {
            println!("{rendered}");
        }
        return Ok(());
    }

    println!(
        "Plugin: {} ({})",
        preview.manifest.name, preview.manifest.id
    );
    println!("Version: {}", preview.manifest.version);
    println!("License: {}", preview.manifest.license);
    println!("API: {}", preview.manifest.api_range);
    if let Some(description) = &preview.manifest.description {
        println!("Description: {description}");
    }
    if let Some(source) = &preview.manifest.source {
        println!("Source: {source}");
    }
    if preview.file_count > 0 {
        println!(
            "Package: {} file(s), {} uncompressed bytes",
            preview.file_count, preview.uncompressed_bytes
        );
    } else {
        println!("Source: development folder (loaded in place)");
    }
    if let Some(version) = &preview.replaces_version {
        println!("Replaces installed version: {version}");
    }
    if preview.publisher_changed {
        println!(
            "Publisher: CHANGED — this update is signed by a different publisher than the one \
             installed. Only continue if you trust where it came from."
        );
    }
    if preview.runs_code {
        println!("Code: this plugin runs code (scripts)");
    } else {
        println!("Code: none (data only)");
    }
    if preview.migrates_data {
        println!("Data: the installed data shape would be migrated");
    }

    fn print_capabilities(label: &str, capabilities: &[CapabilityDescription]) {
        if capabilities.is_empty() {
            return;
        }
        println!("{label}:");
        for capability in capabilities {
            let mut suffix = String::new();
            if capability.is_mutating {
                suffix.push_str(" [can change data]");
            }
            println!("  - {}: {}{}", capability.name, capability.summary, suffix);
        }
    }

    print_capabilities("Required capabilities", &preview.required_capabilities);
    print_capabilities("Optional capabilities", &preview.optional_capabilities);
    // The hosts are the other half of the `network` grant — and, for a content
    // provider, the scope its downloads count as verified in — so they belong
    // on the same screen as the capability, not only in the GUI.
    if !preview.manifest.network.hosts.is_empty() {
        println!("Reaches: {}", preview.manifest.network.hosts.join(", "));
    }
    for provider in &preview.manifest.contributions.content_providers {
        println!(
            "Content source: {} ({})",
            provider.title,
            provider.content_types.join(", ")
        );
    }
    if !preview.unsupported_capabilities.is_empty() {
        println!(
            "Unsupported capabilities: {}",
            preview.unsupported_capabilities.join(", ")
        );
    }
    if preview.required_capabilities.is_empty() && preview.optional_capabilities.is_empty() {
        println!("Capabilities: none");
    } else if preview.replaces_version.is_some() {
        // On a replacement the whole list is not the decision; the difference
        // is. Saying so is what lets someone approve a bugfix quickly and
        // still notice the release that started asking for more.
        if preview.added_capabilities.is_empty() {
            println!("New capabilities: none beyond what is already granted");
        } else {
            println!(
                "New capabilities not previously granted: {}",
                preview.added_capabilities.join(", ")
            );
        }
    }
    Ok(())
}

fn accept_plugin_capabilities(
    preview: &InstallPreview,
    json: bool,
    skip_prompt: bool,
) -> anyhow::Result<bool> {
    if skip_prompt || !preview.requires_capability_consent() {
        return Ok(skip_prompt);
    }

    // A preview is a diagnostic while an install is pending. Keep it off
    // stdout in JSON mode so a successful command still emits one value.
    print_plugin_preview(preview, json, json)?;
    if !std::io::stdin().is_terminal() {
        if json {
            eprintln!(
                "Capability consent was not granted in a non-interactive session. Show the person using this computer what the plugin asks for, and rerun with --yes only once they have agreed."
            );
        } else {
            eprintln!(
                "Capability consent requires an interactive terminal. Show the person using this computer what the plugin asks for, and rerun with --yes only once they have agreed."
            );
        }
        // Passing false through to core preserves PluginService's consent
        // check and its error instead of recreating that policy here.
        return Ok(false);
    }

    let prompt = format!(
        "Accept the requested capabilities for {}? [y/N]: ",
        preview.manifest.id
    );
    if json {
        eprint!("{prompt}");
        std::io::stderr().flush()?;
    } else {
        print!("{prompt}");
        std::io::stdout().flush()?;
    }
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    Ok(matches!(
        input.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Plugin subcommands that need no launcher state at all.
///
/// `None` for anything that does, so the caller falls through to the ordinary
/// core-backed path. The split is explicit rather than incidental: these two
/// write a key file and rewrite a JSON document, and making them open
/// `local_state.db` first is what would stop an author signing a release while
/// Agora is running.
pub(crate) fn run_offline_plugin_command(
    action: &PluginCmd,
    output_fmt: OutputFormat,
) -> Option<anyhow::Result<()>> {
    let json = output_fmt.is_json_output();
    match action {
        PluginCmd::Keygen { out, key_id } => Some(offline_keygen(out, key_id, json)),
        PluginCmd::Sign {
            document,
            key,
            key_id,
        } => Some(offline_sign(document, key, key_id.as_deref(), json)),
        _ => None,
    }
}

fn offline_keygen(out: &Path, key_id: &str, json: bool) -> anyhow::Result<()> {
    let public = generate_signing_key(out, key_id)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&public)?);
    } else {
        println!("Private key written to {}.", out.display());
        println!(
            "Keep it safe and out of your repository. If you lose it you cannot ship \
             updates to existing installs, and nothing can restore that."
        );
        println!();
        println!("Put this in your package as agora-plugin-update.json:");
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": 1,
                "url": "https://example.com/your-plugin.json",
                "keys": [public],
            }))?
        );
    }
    Ok(())
}

fn offline_sign(
    document: &Path,
    key: &Path,
    key_id: Option<&str>,
    json: bool,
) -> anyhow::Result<()> {
    let signed = sign_update_document(document, key, key_id)?;
    if json {
        println!(
            "{}",
            serde_json::json!({ "signed": document, "keyId": signed })
        );
    } else {
        println!("Signed {} with key `{signed}`.", document.display());
    }
    Ok(())
}

pub(crate) fn run_plugin_recovery(
    action: &PluginCmd,
    paths: &agora_core::app_paths::AppPaths,
    options: &agora_core::db::LocalStateOpenOptions,
    json: bool,
) -> anyhow::Result<()> {
    let PluginCmd::Recover {
        id,
        restore,
        discard,
        keep_aside,
        yes,
    } = action
    else {
        unreachable!("called for plugin recover")
    };
    use agora_core::plugins::install::{InstallRecovery, InstallResolution};
    let plugin_id = match id.as_deref() {
        Some(raw) => Some(parse_plugin_id(raw)?),
        None => None,
    };
    let resolution = if *restore {
        InstallResolution::Restore
    } else if *discard {
        InstallResolution::Discard
    } else if *keep_aside {
        InstallResolution::KeepAside
    } else {
        InstallResolution::Automatic
    };
    if resolution != InstallResolution::Automatic && !*yes {
        let direction = if *restore {
            "puts the verified previous version back and moves the replacement aside"
        } else if *discard {
            "keeps what is installed and drops the stashed previous version, so going back \
                     to it is no longer possible"
        } else {
            "resolves the install while preserving both copies, including any legacy stash"
        };
        if !json {
            println!("This {direction}.");
            println!(
                "Nothing was changed. Add --yes once the person using this computer has agreed."
            );
        }
        stop_for_consent(
            json,
            serde_json::json!({
                "status": "needs_consent",
                "exitCode": consent_exit_code(),
                "action": "recover",
                "pluginId": id,
                "resolution": if *restore {
                    "restore"
                } else if *discard {
                    "discard"
                } else {
                    "keep-aside"
                },
                "asked": { "changesNothingUntilAgreed": true },
                "message": format!("This {direction}. Nothing was changed."),
            }),
        );
    }
    let outcomes = agora_core::plugins::install::resolve_installs_at_startup(
        paths,
        plugin_id.as_ref(),
        resolution,
        options,
    )?;
    let mut needs_hand = false;
    if !json
        && outcomes
            .iter()
            .all(|(_, outcome)| outcome == &InstallRecovery::None)
    {
        println!("No plugin install was interrupted.");
    }
    for (_, outcome) in &outcomes {
        match outcome {
            InstallRecovery::None => {}
            InstallRecovery::Done(line) => {
                if !json {
                    println!("{line}");
                }
            }
            InstallRecovery::NeedsHand(line) => {
                needs_hand = true;
                eprintln!("{line}");
            }
            InstallRecovery::Busy(line) => {
                needs_hand = true;
                eprintln!("{line}");
            }
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "outcomes": outcomes
                    .iter()
                    .map(|(plugin, outcome)| {
                        let (state, line) = match outcome {
                            InstallRecovery::None => ("nothing", None),
                            InstallRecovery::Done(line) => ("done", Some(line.clone())),
                            InstallRecovery::NeedsHand(line) => {
                                ("needs-hand", Some(line.clone()))
                            }
                            InstallRecovery::Busy(line) => ("busy", Some(line.clone())),
                        };
                        serde_json::json!({
                            "plugin": plugin.as_str(),
                            "state": state,
                            "message": line,
                        })
                    })
                    .collect::<Vec<_>>()
            }))?
        );
    }
    if needs_hand {
        std::process::exit(1);
    }
    Ok(())
}

pub(crate) async fn run_plugin_action(
    action: PluginCmd,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let service = plugin_service(ctx);
    run_plugin_command(&service, action, output_fmt).await?;
    Ok(())
}

pub(crate) async fn run_plugin_command(
    service: &PluginService,
    action: PluginCmd,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();

    // Belt and braces. `main` dispatches these before core starts, so they do
    // not arrive here — but a future caller that reaches this function by some
    // other route should get a working command rather than a panic.
    if let Some(result) = run_offline_plugin_command(&action, output_fmt) {
        return result;
    }

    match action {
        PluginCmd::List => {
            service.reload()?;
            let plugins = service.list();
            if json {
                println!("{}", serde_json::to_string_pretty(&plugins)?);
            } else {
                let rows: Vec<Vec<String>> = plugins
                    .iter()
                    .map(|plugin| {
                        vec![
                            plugin.id.clone(),
                            plugin.name.clone(),
                            plugin.version.clone(),
                            if plugin.development {
                                "development".into()
                            } else {
                                "package".into()
                            },
                            if plugin.enabled { "yes" } else { "no" }.into(),
                            if plugin.running { "yes" } else { "no" }.into(),
                            plugin.scripts_consent_text.clone(),
                            plugin.status_text.clone(),
                        ]
                    })
                    .collect();
                crate::print_table(
                    &[
                        "ID",
                        "Name",
                        "Version",
                        "Source",
                        "Enabled",
                        "Running",
                        "Code",
                        "Status / reason",
                    ],
                    &rows,
                );
            }
        }
        PluginCmd::Preview { source } => {
            let preview = preview_plugin_source(service, &source)?;
            print_plugin_preview(&preview, json, false)?;
        }
        PluginCmd::Validate { path } => {
            let report = agora_core::plugins::validate::validate_folder(&path)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for problem in &report.crash.problems {
                    println!("{problem}");
                }
                for pack in &report.crash.packs {
                    println!("{}: ok", pack.file);
                }
                for note in &report.game_packages.notes {
                    println!("Note: {note}");
                }
                for problem in &report.game_packages.problems {
                    println!("{problem}");
                }
                for package in &report.game_packages.packages {
                    println!("{}: ok (game package {})", package.file, package.id);
                }
                if report.is_clean() {
                    println!(
                        "Validated {} crash rule set(s) and {} game package(s) in {}.",
                        report.crash.packs.len(),
                        report.game_packages.packages.len(),
                        path.display()
                    );
                }
            }
            if !report.is_clean() {
                anyhow::bail!("{} problem(s) in the plugin", report.problem_count());
            }
        }
        PluginCmd::Install {
            source,
            yes,
            no_code,
        } => {
            let preview = preview_plugin_source(service, &source)?;
            let accepted = accept_plugin_capabilities(&preview, json, yes)?;
            let allow_code = accept_plugin_code(&preview, json, yes, no_code)?;
            let summary = install_plugin_source(
                service,
                source,
                agora_core::plugins::Consent {
                    capabilities: accepted,
                    scripts: allow_code,
                    previewed_digest: Some(preview.package_digest.clone()),
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!(
                    "Installed plugin {} v{} ({}).",
                    summary.id,
                    summary.version,
                    if summary.development {
                        "development folder"
                    } else {
                        "package"
                    }
                );
            }
        }
        PluginCmd::Enable { id } => {
            let plugin_id = parse_plugin_id(&id)?;
            service.set_enabled(&plugin_id, true)?;
            if json {
                println!("{}", serde_json::json!({"id": id, "enabled": true}));
            } else {
                println!("Enabled plugin {id}.");
            }
        }
        PluginCmd::Disable { id } => {
            let plugin_id = parse_plugin_id(&id)?;
            service.set_enabled(&plugin_id, false)?;
            if json {
                println!("{}", serde_json::json!({"id": id, "enabled": false}));
            } else {
                println!("Disabled plugin {id}.");
            }
        }
        PluginCmd::Remove { id, purge_data } => {
            let plugin_id = parse_plugin_id(&id)?;
            service.uninstall(&plugin_id, purge_data)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "id": id,
                        "removed": true,
                        "purgedData": purge_data,
                    })
                );
            } else if purge_data {
                println!("Removed plugin {id} and discarded its stored data.");
            } else {
                println!("Removed plugin {id}; stored data was kept.");
            }
        }
        PluginCmd::Run { id, command, args } => {
            crate::cli_misc_parity::run_plugin_run(service, &id, &command, args, output_fmt)?
        }
        PluginCmd::Diagnose {
            id,
            diagnostic,
            instance,
        } => {
            cli_misc_parity::run_plugin_diagnose(service, &id, &diagnostic, &instance, output_fmt)?
        }
        PluginCmd::Repair {
            id,
            diagnostic,
            instance,
            fix,
            yes,
        } => crate::cli_misc_parity::run_plugin_repair(
            service,
            &id,
            &diagnostic,
            &instance,
            &fix,
            yes,
            output_fmt,
        )?,
        PluginCmd::LaunchChecks { instance } => {
            crate::cli_misc_parity::run_plugin_launch_checks(service, &instance, output_fmt)?
        }
        PluginCmd::Log { id, lines } => {
            let plugin_id = parse_plugin_id(&id)?;
            let log_lines = service.logs(&plugin_id, lines);
            if json {
                println!("{}", serde_json::to_string_pretty(&log_lines)?);
            } else {
                for line in log_lines {
                    println!("{line}");
                }
            }
        }
        PluginCmd::CheckUpdate { id } => {
            let targets = match &id {
                Some(id) => vec![parse_plugin_id(id)?],
                // Everything installed. Plugins with no update source report
                // that rather than being silently skipped, because "nothing
                // happened" is indistinguishable from "nothing to do".
                None => service
                    .list()
                    .into_iter()
                    .filter_map(|plugin| parse_plugin_id(&plugin.id).ok())
                    .collect(),
            };
            let mut results = Vec::new();
            for plugin_id in targets {
                let outcome = match service.check_update(&plugin_id).await {
                    Ok(verdict) => serde_json::json!({
                        "id": plugin_id.as_str(),
                        "verdict": verdict,
                    }),
                    Err(error) => serde_json::json!({
                        "id": plugin_id.as_str(),
                        "error": error.to_string(),
                    }),
                };
                results.push(outcome);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                for result in &results {
                    let id = result["id"].as_str().unwrap_or("?");
                    if let Some(error) = result["error"].as_str() {
                        println!("{id}: {error}");
                    } else {
                        println!("{id}: {}", describe_verdict(&result["verdict"]));
                    }
                }
            }
        }
        PluginCmd::Update {
            id,
            yes,
            allow_scripts,
        } => {
            let plugin_id = parse_plugin_id(&id)?;
            let outcome = service
                .apply_update(&plugin_id, plugin_update_consent(yes, allow_scripts))
                .await?;
            if let agora_core::plugins::UpdateOutcome::NeedsConsent { preview } = &outcome {
                // Deliberately not applied: the release is fine, it just wants
                // something the person using this computer has not agreed to,
                // and they are the one who decides. Nothing changed, so this
                // must not look like success to a script (exit 71).
                if !json {
                    println!(
                        "Not updated. Version {} asks for more than {id} was granted:",
                        preview.manifest.version
                    );
                    for capability in &preview.added_capabilities {
                        println!("  - {capability}");
                    }
                    for host in &preview.added_hosts {
                        println!("  - may contact {host}");
                    }
                    println!();
                    println!("Re-run with --yes to accept capabilities, and --allow-scripts to allow its code, once the person using this computer has agreed.");
                }
                stop_for_consent(json, consent_envelope(&id, preview));
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else if let agora_core::plugins::UpdateOutcome::Installed { plugin } = outcome {
                println!("Updated plugin {} to v{}.", plugin.id, plugin.version);
                if plugin.runs_code && !plugin.scripts_allowed {
                    println!(
                        "Its code was not allowed to run. Allow it with `agora plugin scripts {} allow`, or re-run this update with --allow-scripts once the person using this computer has agreed.",
                        plugin.id
                    );
                }
            }
        }
        PluginCmd::Recover { .. } => unreachable!("plugin recovery runs before core startup"),
        PluginCmd::RestoreData { id, yes } => {
            let plugin_id = parse_plugin_id(&id)?;
            let Some(checkpoint) = service.restorable_data(&plugin_id) else {
                anyhow::bail!(
                    "There is no saved copy of `{id}` data to go back to. A copy is kept only \
                     when an update changes how the plugin stores its data."
                );
            };
            if !yes {
                println!(
                    "This puts `{id}` back to the {} entries saved before version {} \
                     (captured {}).",
                    checkpoint.entry_count, checkpoint.from_version, checkpoint.captured_at
                );
                println!("Anything the plugin has stored since then is discarded.");
                // There is nobody to ask without a terminal, and a silent yes
                // would be the worst possible default: stop, change nothing,
                // and say what to run once the person has agreed.
                if !std::io::stdin().is_terminal() {
                    eprintln!(
                        "Restoring plugin data needs an interactive terminal. Rerun with --yes only once the person using this computer has agreed."
                    );
                    stop_for_consent(
                        json,
                        serde_json::json!({
                            "status": "needs_consent",
                            "exitCode": consent_exit_code(),
                            "action": "restore-data",
                            "pluginId": id,
                            "asked": {
                                "entryCount": checkpoint.entry_count,
                                "fromVersion": checkpoint.from_version,
                                "capturedAt": checkpoint.captured_at,
                            },
                        }),
                    );
                }
                if !confirm_restore(&id)? {
                    println!("Left as it is.");
                    return Ok(());
                }
            }
            let restored = service.restore_data(&plugin_id)?;
            if json {
                println!("{}", serde_json::json!({ "id": id, "restored": restored }));
            } else {
                println!("Restored {restored} stored entries for {id}.");
            }
        }
        // Handled by the guard directly above, and by `main` before core even
        // starts. Unreachable in both senses, and harmless if it ever is not.
        PluginCmd::Keygen { .. } | PluginCmd::Sign { .. } => {}
        PluginCmd::Settings { id } => crate::cli_govniche::plugin_settings(service, &id, json)?,
        PluginCmd::Set { id, key, value } => {
            crate::cli_govniche::plugin_set(service, &id, &key, &value, json)?
        }
        PluginCmd::Official { action } => cli_official::run(service, action, json).await?,
        PluginCmd::Scripts { id, choice } => {
            let plugin_id = parse_plugin_id(&id)?;
            let allowed = choice == "allow";
            let summary = service.set_scripts_allowed(&plugin_id, allowed)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else if allowed {
                println!("{id} may run its code.");
            } else {
                println!("{id} will not run code, and has been stopped.");
            }
        }
        PluginCmd::Stop => {
            service.set_emergency_stop(true)?;
            if json {
                println!("{}", serde_json::json!({"emergencyStop": true}));
            } else {
                println!("Emergency stop engaged: no plugin code runs. Release it with `agora plugin resume`.");
            }
        }
        PluginCmd::Resume => {
            service.set_emergency_stop(false)?;
            if json {
                println!("{}", serde_json::json!({"emergencyStop": false}));
            } else {
                println!("Emergency stop released. Plugins you allowed to run code run again.");
            }
        }
        PluginCmd::DisableAll => {
            let disabled = service.disable_all()?;
            if json {
                println!("{}", serde_json::json!({"disabled": disabled}));
            } else {
                println!("Disabled {disabled} plugin(s).");
            }
        }
    }

    Ok(())
}

pub(crate) async fn run_provider_command(
    action: ProviderCmd,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();
    let service = plugin_service(ctx);
    let _ = service.reload();
    let plugins = service.plugin_code_allowed().then_some(&service);
    let registry = agora_core::providers::ProviderRegistry::new(ctx, plugins);
    match &action {
        ProviderCmd::List => {
            let descriptors = registry.descriptors();
            if json {
                println!("{}", serde_json::to_string_pretty(&descriptors)?);
            } else {
                for d in descriptors {
                    let origin = match &d.origin {
                        agora_core::providers::ProviderOrigin::Official => "official".to_string(),
                        agora_core::providers::ProviderOrigin::Plugin { plugin_id } => {
                            format!("plugin {plugin_id}")
                        }
                    };
                    let state = match (d.enabled, &d.unavailable_reason) {
                        (false, _) => "off".to_string(),
                        (true, Some(reason)) => format!("on, unavailable: {reason}"),
                        (true, None) => "on".to_string(),
                    };
                    println!("{:<36} {:<20} {:<28} {}", d.id, d.title, origin, state);
                }
            }
        }
        ProviderCmd::Enable { provider_id } | ProviderCmd::Disable { provider_id } => {
            let enabled = matches!(action, ProviderCmd::Enable { .. });
            agora_core::providers::set_enabled(ctx, &registry, plugins, provider_id, enabled)?;
            if !json {
                println!(
                    "{provider_id} is now {}",
                    if enabled { "on" } else { "off" }
                );
            }
        }
        ProviderCmd::Parity(action) => {
            crate::cli_content_parity::run_provider(action.clone(), ctx, &registry, output_fmt)
                .await?
        }
        ProviderCmd::PlanDigest { identifier } => {
            let digest = agora_game_minecraft::providers::install::curated_pack_digest(
                &registry, identifier,
            )
            .await?;
            if json {
                println!("{}", serde_json::json!({ "planDigest": digest }));
            } else {
                println!("{digest}");
            }
        }
        ProviderCmd::Search {
            provider_id,
            query,
            content_type,
        } => {
            let page = registry
                .usable(provider_id)?
                .search(agora_core::providers::SearchRequest {
                    query: query.clone(),
                    content_type: content_type.clone(),
                    limit: 20,
                    ..Default::default()
                })
                .await?;
            let summaries: Vec<_> = page.hits.into_iter().map(|h| h.summary).collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&summaries)?);
            } else {
                for s in summaries {
                    println!(
                        "{:<48} {:<10} {}",
                        agora_core::providers::item_id(provider_id, &s.id),
                        s.content_type,
                        s.title
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn plugin_update_script_consent_has_its_own_flag() {
        use clap::CommandFactory;

        let root = Cli::command();
        let plugin = root.find_subcommand("plugin").expect("plugin command");
        let update = plugin
            .find_subcommand("update")
            .expect("plugin update command");
        let flags: Vec<&str> = update
            .get_arguments()
            .filter_map(|arg| arg.get_long())
            .collect();
        assert!(
            flags.contains(&"allow-scripts"),
            "plugin update must have a separate script-consent flag, found {flags:?}"
        );

        let cli = Cli::try_parse_from(["agora", "plugin", "update", "acme.community", "--yes"])
            .expect("--yes still confirms the update");
        let Commands::Plugin { action } = cli.command else {
            panic!("expected a plugin command");
        };
        let PluginCmd::Update {
            yes, allow_scripts, ..
        } = action
        else {
            panic!("expected a plugin update");
        };
        assert!(yes);
        assert!(!allow_scripts);
        let consent = plugin_update_consent(yes, allow_scripts);
        assert!(consent.capabilities, "--yes grants capabilities");
        assert!(
            !consent.scripts,
            "--yes alone must not grant script consent"
        );

        let cli = Cli::try_parse_from([
            "agora",
            "plugin",
            "update",
            "acme.community",
            "--allow-scripts",
        ])
        .expect("--allow-scripts should be accepted on its own");
        let Commands::Plugin { action } = cli.command else {
            panic!("expected a plugin command");
        };
        let PluginCmd::Update {
            allow_scripts: true,
            ..
        } = action
        else {
            panic!("expected --allow-scripts to be parsed");
        };
    }
}
