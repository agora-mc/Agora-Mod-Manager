#![warn(clippy::large_futures)]
mod cli_bisect;
mod cli_content_parity;
mod cli_crash;
mod cli_pack_merge;
mod cli_packs;

use clap::{Parser, Subcommand};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::cli_game_content::ContentCmd;
use crate::cli_games::GamesCmd;

mod cli_data;
mod cli_discovery;
mod cli_game_catalog;
mod cli_game_content;
mod cli_game_import;
mod cli_game_instance_content;
mod cli_game_instances;
mod cli_game_launch;
mod cli_game_plugins;
mod cli_game_tools;
mod cli_game_user_files;
mod cli_games;
mod cli_games_parity;
mod cli_govniche;
mod cli_installer_path;
mod cli_instances;
mod cli_loadout;
mod cli_misc_parity;
mod cli_mods;
mod cli_network;
mod cli_official;
mod cli_plugins;
mod cli_tools;
mod cli_updates;
mod cli_user_files_watcher;
mod cli_way_out;
mod cli_worlds;

/// The guide `agora skill` prints for an AI agent driving this CLI.
const AGENT_SKILL: &str = include_str!("../skills/agora/SKILL.md");

pub(crate) struct CliProgressSink {
    file: Mutex<std::fs::File>,
    console: bool,
}

impl CliProgressSink {
    pub(crate) fn new(path: &Path, console: bool) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            file: Mutex::new(file),
            console,
        })
    }

    pub(crate) fn log(&self, level: &str, message: &str) {
        let line = format!("{} [{level}] {message}", chrono::Utc::now().to_rfc3339());
        if let Ok(mut file) = self.file.lock() {
            let _ = writeln!(file, "{line}");
        }
    }
}

impl agora_core::event_sink::ProgressSink for CliProgressSink {
    fn report(&self, event: agora_core::event_sink::ProgressEvent) {
        let message = format!("{:?}: {}", event.phase, event.message);
        self.log("progress", &message);
        if self.console {
            eprintln!("[..] {message}");
        }
    }
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputFormat {
    Human,
    Json,
}

impl OutputFormat {
    pub(crate) fn is_json_output(self) -> bool {
        matches!(self, OutputFormat::Json)
    }
}

#[derive(Parser)]
#[command(
    name = "agora",
    version,
    about = "Manage Agora instances, content, plugins, recovery, and direct launches",
    long_about = "Agora's standalone command-line interface uses the same core services as the desktop application. It can synchronize the signed registry, create and inspect instances, resolve content changes, manage community plugins, run health checks, manage snapshots and lockfiles, investigate crashes, and launch Minecraft directly.",
    after_help = "Start with `agora paths`, `agora registry status`, and `agora list-instances`. Use `--data-dir` for an isolated test profile. See docs/CLI.md for safety guidance, examples, structured output, and exit codes.",
    arg_required_else_help = true
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Commands,

    #[arg(long, global = true, help = "Path to Agora data directory")]
    data_dir: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        help = "JSON output (shorthand for --output json)"
    )]
    json: bool,

    #[arg(
        long,
        global = true,
        help = "Output format: human or json. Overrides --json."
    )]
    output: Option<OutputFormat>,

    #[arg(
        long,
        global = true,
        help = "Registry repository (owner/repo). Overrides AGORA_REGISTRY_REPO env."
    )]
    registry_repo: Option<String>,

    #[arg(long, global = true, help = "Append diagnostics to this log file")]
    log_file: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        help = "Keep a local database written by a newer Agora aside and start with a fresh one"
    )]
    fresh_database: bool,

    #[arg(
        long,
        global = true,
        help = "Migrate even if the pre-migration database backup cannot be written"
    )]
    migrate_without_backup: bool,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Internal helper for a direct game's user-files session.
    #[command(hide = true)]
    WatchUserFiles { session: String },
    /// Internal helper for the Windows installer's PATH entry.
    #[command(hide = true)]
    InstallerPath {
        #[command(subcommand)]
        action: cli_installer_path::InstallerPathCmd,
    },
    /// List every local instance.
    ListInstances,
    /// Print resolved Agora data, database, cache, runtime, and instance paths.
    Paths,
    /// Report local database health, backups, and files kept aside after recovery.
    Doctor,
    /// Print one instance by ID.
    GetInstance { id: String },
    /// Create, clone, lock, rename, repair, delete, or restore instances.
    Instance {
        #[command(subcommand)]
        action: cli_instances::InstanceCmd,
    },
    /// Search, install, remove, update, enable, or disable content.
    #[command(name = "mod")]
    Mods {
        #[command(subcommand)]
        action: cli_mods::ModsCmd,
    },
    /// Run the local health scanner for an instance.
    Health { instance: String },
    /// Inspect the installed content inventory for an instance.
    Inventory { instance: String },
    /// Inspect or synchronize the signed Agora registry.
    Registry {
        #[command(subcommand)]
        action: cli_govniche::RegistryCmd,
    },
    /// Create, list, restore, or delete recovery snapshots.
    Snapshots {
        #[command(subcommand)]
        action: cli_loadout::SnapshotsCmd,
    },
    /// Import a local supported pack or a remote .mrpack URL, or import instances from other launchers.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Import {
        #[command(subcommand)]
        action: Option<cli_packs::ImportCmd>,
        #[arg(required_unless_present = "url")]
        path: Option<PathBuf>,
        #[arg(
            long,
            conflicts_with = "path",
            help = "Download and import a .mrpack URL"
        )]
        url: Option<String>,
        #[arg(long, help = "Symlink saves instead of copying")]
        symlink_saves: bool,
        #[arg(
            long,
            conflicts_with = "url",
            help = "Name for the imported instance (use when the source's own name is already taken)"
        )]
        name: Option<String>,
    },
    /// Launch an instance directly through Agora core.
    Launch {
        instance: String,
        #[arg(long, help = "Skip health check confirmation")]
        yes: bool,
        #[arg(long, help = "Print launch phase timings to stderr")]
        timings: bool,
        #[arg(
            long,
            conflicts_with = "server",
            help = "Open this world (its folder name under saves/) once the game starts; Minecraft 1.20+"
        )]
        world: Option<String>,
        #[arg(
            long,
            help = "Join this server (host or host:port) once the game starts"
        )]
        server: Option<String>,
    },
    /// Manage the Microsoft account used for direct launch.
    Auth {
        #[command(subcommand)]
        action: cli_misc_parity::AuthCmd,
    },
    /// Synchronize the signed registry.
    Sync,
    /// Discover, inspect, provision, or clean managed Java runtimes.
    Runtime {
        #[command(subcommand)]
        action: cli_instances::RuntimeCmd,
    },
    /// List or install pinned loader profiles.
    Loader {
        #[command(subcommand)]
        action: cli_instances::LoaderCmd,
    },
    /// Install, inspect, and recover community plugins.
    Plugin {
        #[command(subcommand)]
        action: cli_plugins::PluginCmd,
    },
    /// List, switch, and search content providers (Modrinth, Technic, plugins).
    Provider {
        #[command(subcommand)]
        action: cli_plugins::ProviderCmd,
    },
    /// Read or write Agora settings.
    Settings {
        #[command(subcommand)]
        action: cli_loadout::SettingsCmd,
    },
    /// Print the guide an AI agent should read before using this CLI.
    Skill,
    /// Run Agora's MCP server over standard input/output.
    Mcp {
        #[command(subcommand)]
        action: cli_loadout::McpCmd,
    },
    /// List, inspect, or investigate crash evidence.
    Crash {
        #[command(subcommand)]
        action: cli_crash::CrashCmd,
    },
    /// Migrate data from an old CLI data root to the current app data directory.
    #[command(name = "migrate-data")]
    MigrateData {
        /// Path to the old (legacy) Agora CLI data root.
        #[arg(long, short)]
        from: PathBuf,
        /// Actually execute the migration (required; default is dry-run).
        #[arg(long)]
        yes: bool,
    },
    /// Install a modpack pack manifest into an existing instance.
    Pack {
        #[command(subcommand)]
        action: cli_packs::PackCmd,
    },
    /// Export an instance to a standalone server environment.
    Export {
        instance: String,
        dest: PathBuf,
        /// World folder under the instance's saves/ to host.
        /// Defaults to the most recently played world.
        #[arg(long)]
        world: Option<String>,
        /// Download the loader's server launcher even when no published hash
        /// pins it.
        #[arg(long)]
        allow_unverified_loader: bool,
    },
    /// Manage loadout profiles for an instance (enable/disable sets of content).
    Loadout {
        #[command(subcommand)]
        action: cli_loadout::LoadoutCmd,
    },
    /// Content-addressed integrity lockfiles: export, verify, repair, import.
    Lockfile {
        #[command(subcommand)]
        action: cli_packs::LockfileCmd,
    },
    /// Discover installed games across supported stores.
    Games {
        /// Change an instance even while its game is running. Only commands that edit an
        /// instance use it; the instance lock is still taken.
        #[arg(long, global = true)]
        while_running: bool,
        #[command(subcommand)]
        action: GamesCmd,
    },
    /// Notice mod archives downloaded in the browser, by their contents.
    Downloads {
        #[command(subcommand)]
        action: cli_misc_parity::DownloadsCmd,
    },
    /// Save, list, apply, or delete instance templates (captured configs and JVM settings).
    Template {
        #[command(subcommand)]
        action: cli_tools::TemplateCmd,
    },
    /// List, rename, copy, delete, export, or import an instance's worlds.
    World {
        #[command(subcommand)]
        action: cli_worlds::WorldCmd,
    },
    /// List, add, or remove an instance's multiplayer servers.
    Server {
        #[command(subcommand)]
        action: cli_worlds::ServerCmd,
    },
    /// Share an instance's game log or crash report as a mclo.gs link.
    Log {
        #[command(subcommand)]
        action: cli_network::LogCmd,
    },
    /// Show or set the proxy for Agora's own requests.
    Proxy {
        #[command(subcommand)]
        action: cli_network::ProxyCmd,
    },
    /// Show or change the active Microsoft account's skin and cape.
    Skin {
        #[command(subcommand)]
        action: cli_network::SkinCmd,
    },
    /// Find the mod that breaks a launch by turning halves of your mods off and on.
    Bisect {
        #[command(subcommand)]
        action: cli_bisect::BisectCmd,
    },
    /// Read governance state: summaries, events, config, and diagnostics. Read-only.
    Governance {
        #[command(subcommand)]
        action: cli_govniche::GovernanceCmd,
    },
    /// Search Technic packs and install them as new instances.
    Technic {
        #[command(subcommand)]
        action: cli_govniche::TechnicCmd,
    },
    /// Export, import, and prune instance backups.
    Backup {
        #[command(subcommand)]
        action: cli_packs::BackupCmd,
    },
}

pub(crate) fn print_table(columns: &[&str], rows: &[Vec<String>]) {
    if rows.is_empty() {
        for col in columns {
            print!("{col}  ");
        }
        println!();
        return;
    }
    let mut widths: Vec<usize> = columns.iter().map(|c| c.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.len());
            }
        }
    }
    for (i, col) in columns.iter().enumerate() {
        print!("{col}");
        if i < widths.len() {
            for _ in 0..widths[i].saturating_sub(col.len()) + 2 {
                print!(" ");
            }
        }
    }
    println!();
    let total: usize =
        widths.iter().map(|w| w + 2).sum::<usize>() + columns.len().saturating_sub(1);
    for _ in 0..total {
        print!("-");
    }
    println!();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            print!("{cell}");
            if i < widths.len() {
                for _ in 0..widths[i].saturating_sub(cell.len()) + 2 {
                    print!(" ");
                }
            }
        }
        println!();
    }
}

/// Map a structured LauncherError to a semantic CLI exit code.
///
/// Exit-code ranges:
///   0   success
///   1   generic/unclassified
///   2   CLI usage error
///   7   game crash
///  10   local-state / DB
///  11   instance not found / locked / profile
///  12   instance creation
///  13   registry missing / corrupt / schema
///  20   network offline
///  21   download / registry download
///  30   integrity security (hash, zip bomb, override, Maven descriptor)
///  31   untrusted source
///  34   disk full
///  40   authentication
///  50   feature disabled
///  60   Mojang / launcher integration
///  61   version / loader resolution
///  62   Java runtime
///  70   dependency / placeholder
///  71   a decision is needed (migration conflict, user decision)
///  72   migration failed
///  80   MCP rate-limit
///  81   MCP denied
///  82   MCP unauthorized
///  90–94  network policy / privacy
/// 100+  process errors
///
/// The exit code follows the error's machine code, not its Rust variant. Code
/// that adds context to a typed error wraps it in `LauncherError::Generic`
/// with the same code (`LoaderService`'s reinstall reason does), and a
/// classified failure must not become an unclassified exit code just because
/// it was explained. One declaration per code, in `agora_core::error_code`, is
/// what keeps the two forms from drifting apart.
pub(crate) fn exit_code_from_launcher_error(err: &agora_core::error::LauncherError) -> i32 {
    exit_code_for_code(&err.code())
}

/// The exit code that belongs to a machine-readable error code, or 1 for a
/// code the registry does not declare.
///
/// The number lives beside the code in `agora_core::error_code`, which is also
/// what [`agora_core::error::LauncherError::code`] reports: one declaration, so
/// a code cannot be classified in one place and unclassified in another.
fn exit_code_for_code(code: &str) -> i32 {
    agora_core::error_code::ErrorCode::from_code(code).map_or(1, |code| code.exit_code())
}

/// Map any error to a stable exit code.  If the error wraps a `LauncherError`
/// (via anyhow's downcast) use its semantic code; otherwise return 1.
fn exit_code_from_error(err: &anyhow::Error) -> i32 {
    if let Some(le) = err.downcast_ref::<agora_core::error::LauncherError>() {
        exit_code_from_launcher_error(le)
    } else {
        1
    }
}

/// The Windows main thread has a 1 MB stack. Building this many subcommands
/// and dispatching them takes more than that in a debug build, so the CLI runs
/// on a thread with room to spare.
const CLI_STACK_BYTES: usize = 16 * 1024 * 1024;

fn main() {
    let worker = std::thread::Builder::new()
        .name("agora-cli".into())
        .stack_size(CLI_STACK_BYTES)
        .spawn(|| {
            agora_core::lock_manager::set_program_name("Agora CLI");
            let cli = Cli::parse();
            // This worker only needs the matching journal until the game exits.
            if let Commands::WatchUserFiles { session } = &cli.command {
                if !cli_user_files_watcher::run(cli.data_dir, session) {
                    std::process::exit(1);
                }
                return;
            }
            // The installer runs this before Agora has a data folder; it must not make one.
            if let Commands::InstallerPath { action } = &cli.command {
                if !cli_installer_path::run(action) {
                    std::process::exit(1);
                }
                return;
            }
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(CLI_STACK_BYTES)
                .build()
                .expect("start the async runtime")
                .block_on(async_main(cli))
        })
        .expect("start the CLI thread");
    if worker.join().is_err() {
        std::process::exit(1);
    }
}

fn build_game_registry() -> agora_core::game_registry::GameRegistryBuilder {
    // A refused compiled package is a build bug. Skyrim is loaded from its official plugin.
    let mut builder = agora_core::game_registry::GameRegistry::builder();
    agora_game_minecraft::register_into(&mut builder)
        .expect("build bug: the Minecraft package was refused");
    builder
}

async fn async_main(cli: Cli) {
    let output_fmt = match cli.output {
        Some(f) => f,
        None if cli.json => OutputFormat::Json,
        None => OutputFormat::Human,
    };
    let json = output_fmt.is_json_output();

    // Author tooling, handled before anything touches the launcher's state.
    //
    // `keygen` writes a key file and `sign` rewrites a JSON document; neither
    // reads an instance, a setting or the database. Initialising core for them
    // is not merely wasteful — it opens `local_state.db`, so signing a release
    // while Agora is running fails on a lock, and two concurrent invocations
    // contend over a database neither wants. Short-circuited for the same
    // reason `MigrateData` is below.
    if let Commands::Plugin { action } = &cli.command {
        if let Some(result) = cli_plugins::run_offline_plugin_command(action, output_fmt) {
            if let Err(error) = result {
                let code = exit_code_from_error(&error);
                if json {
                    let value = serde_json::json!({
                        "error": error.to_string(),
                        "exitCode": code,
                    });
                    eprintln!("{}", serde_json::to_string_pretty(&value).unwrap());
                } else {
                    eprintln!("Error: {error}");
                }
                std::process::exit(code);
            }
            return;
        }
    }

    // The guide is text compiled into this binary, so it is printed before
    // core opens anything: an agent reads it first, often before it knows
    // which data root, if any, it should be pointed at.
    if let Commands::Skill = &cli.command {
        print!("{AGENT_SKILL}");
        return;
    }

    // `--data-dir` still wins outright. Without it, defer to the same resolver
    // the desktop uses so a portable install's bundled CLI lands on the pack of
    // instances sitting next to it, rather than in the platform app-data dir.
    let paths = match cli.data_dir.clone() {
        Some(root) => agora_core::app_paths::AppPaths::from_root(root),
        None => agora_core::app_paths::AppPaths::platform_default(),
    };
    // `agora doctor` reports on a database that may be corrupt or written by a
    // newer Agora, so it must run before core initializes (and possibly repairs
    // or refuses) anything. It also runs before the CLI log is opened: a
    // command whose whole promise is "this changes nothing" writes no log.
    if let Commands::Doctor = &cli.command {
        match cli_data::run_doctor(&paths, json) {
            // Damage is reported on standard output (human or JSON); the exit
            // code is the machine-readable part. Ten is the same local-state
            // failure code a failing database command uses.
            Ok(false) => std::process::exit(10),
            Ok(true) => {}
            Err(error) => {
                let code = exit_code_from_error(&error);
                if json {
                    eprintln!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "error": error.to_string(),
                            "exitCode": code,
                        }))
                        .unwrap()
                    );
                } else {
                    eprintln!("Error: {error}");
                }
                std::process::exit(code);
            }
        }
        return;
    }

    let log_path = cli
        .log_file
        .clone()
        .unwrap_or_else(|| paths.root().join("logs").join("agora-cli.log"));
    let progress = match CliProgressSink::new(&log_path, !json) {
        Ok(progress) => Arc::new(progress),
        Err(error) => {
            eprintln!("Error opening CLI log '{}': {error}", log_path.display());
            std::process::exit(1);
        }
    };
    // Known write: every run, reads included, appends its diagnostics to this log (by default
    // `logs/agora-cli.log`). It is the support record of what a run printed, so it stays.
    progress.log("info", "Agora CLI started");

    // Migration must run before normal initialization. Initializing the
    // destination would create local_state.db and turn a fresh destination
    // into a false database conflict.
    if let Commands::MigrateData { from, yes } = &cli.command {
        if let Err(error) = cli_data::run_data_migration(&paths, from, *yes, output_fmt) {
            let code = exit_code_from_error(&error);
            if json {
                let value = serde_json::json!({
                    "error": error.to_string(),
                    "exitCode": code,
                });
                eprintln!("{}", serde_json::to_string_pretty(&value).unwrap());
            } else {
                eprintln!("Error: {error}");
            }
            std::process::exit(code);
        }
        return;
    }

    let local_state_options = agora_core::db::LocalStateOpenOptions {
        accept_newer_schema: cli.fresh_database,
        accept_missing_backup: cli.migrate_without_backup,
        ..Default::default()
    };
    // An explicit direction must reach the journal before startup can act on it.
    if let Commands::Plugin {
        action: action @ cli_plugins::PluginCmd::Recover { .. },
    } = &cli.command
    {
        if let Err(error) =
            cli_plugins::run_plugin_recovery(action, &paths, &local_state_options, json)
        {
            let code = exit_code_from_error(&error);
            if json {
                eprintln!(
                    "{}",
                    serde_json::json!({ "error": error.to_string(), "exitCode": code })
                );
            } else {
                eprintln!("Error: {error}");
            }
            std::process::exit(code);
        }
        return;
    }
    let (ctx, warnings, _startup_report) =
        match agora_core::ctx::CoreContext::initialize_with_local_state_options(
            paths.clone(),
            build_game_registry(),
            agora_core::plugins::official::RegistryTrust::production(),
            &local_state_options,
        ) {
            Ok((ctx, warnings, report)) => (ctx, warnings, report),
            Err(error) => {
                progress.log("error", &format!("Core initialization failed: {error}"));
                eprintln!("Error initializing Agora core: {error}");
                std::process::exit(1);
            }
        };
    let ctx = ctx
        .with_progress_sink(progress.clone())
        .with_user_files_watcher(cli_user_files_watcher::start);
    for warning in warnings {
        progress.log("warning", &warning);
        eprintln!("Warning: {warning}");
    }
    let _script_runtime = cli_plugins::script_runtime_if_needed(&ctx);
    // One startup recovery pass over every crash journal (tool swaps, user-files sessions, Recently
    // deleted, the game packages' own journals), run once here so the CLI, the desktop and the MCP
    // listener all recover the same things (MASTER_SPEC §32.11). A journal that belongs to a live
    // operation in another process is left alone and reported, never recovered underneath it; a
    // case that needs a hand is reported, not raised.
    let recovery_report = if matches!(
        &cli.command,
        Commands::Games {
            action: GamesCmd::Content {
                action: ContentCmd::Migrate { .. }
            },
            ..
        }
    ) {
        agora_core::startup_recovery::run_before_snapshot_migration(&ctx)
    } else {
        agora_core::startup_recovery::run_at_startup(&ctx)
    };
    for action in &recovery_report.actions {
        progress.log("info", action);
        eprintln!("{action}");
    }
    for warning in &recovery_report.warnings {
        progress.log("warning", warning);
        eprintln!("Warning: {warning}");
    }
    cli_instances::cleanup_before_command(
        &cli.command,
        &ctx,
        &cli_instances::trash_adapter(),
        &progress,
        json,
    );
    let data_dir = paths.root().to_path_buf();
    let result = Box::pin(run_command(cli, &paths, &data_dir, &ctx, output_fmt)).await;
    if let Err(e) = result {
        progress.log("error", &e.to_string());
        let code = exit_code_from_error(&e);
        if json {
            let err_val = serde_json::json!({
                "error": e.to_string(),
                "exitCode": code,
            });
            eprintln!("{}", serde_json::to_string_pretty(&err_val).unwrap());
        } else {
            eprintln!("Error: {e}");
        }
        std::process::exit(code);
    }
}

/// Each large arm is awaited through `Box::pin`, so its state lives on the heap. Unoptimised, an
/// inline arm's future is reserved in this frame — every large arm at once cost hundreds of KB of
/// stack before any command work began, which overflowed the 1 MB Windows main thread.
/// `clippy::large_futures` (crate root) fails the build if an arm stops being boxed.
async fn run_command(
    cli: Cli,
    paths: &agora_core::app_paths::AppPaths,
    data_dir: &Path,
    ctx: &agora_core::ctx::Ctx,
    output_fmt: OutputFormat,
) -> anyhow::Result<()> {
    let json = output_fmt.is_json_output();

    match cli.command {
        // Handled before core initialization so it can report on a database
        // that core would repair or refuse.
        Commands::Doctor => unreachable!("doctor runs before core initialization"),
        Commands::WatchUserFiles { .. } => unreachable!("the watcher runs before the CLI runtime"),
        Commands::InstallerPath { .. } => unreachable!("installer-path runs before the runtime"),
        Commands::Paths => cli_data::run_paths_command(paths, json)?,
        Commands::ListInstances => cli_instances::run_list_instances(ctx, output_fmt)?,
        Commands::GetInstance { id } => cli_instances::run_get_instance(&id, ctx, output_fmt)?,
        Commands::Instance { action } => {
            Box::pin(cli_instances::run_instance_command(action, ctx, output_fmt)).await?
        }
        Commands::Loader { action } => {
            Box::pin(cli_instances::run_loader_command(action, ctx, output_fmt)).await?
        }
        Commands::Plugin { action } => {
            Box::pin(cli_plugins::run_plugin_action(action, ctx, output_fmt)).await?
        }
        Commands::Provider { action } => {
            Box::pin(cli_plugins::run_provider_command(action, ctx, output_fmt)).await?;
        }
        Commands::Settings { action } => {
            Box::pin(cli_loadout::run_settings_command(action, ctx, output_fmt)).await?
        }
        Commands::Mods { action } => {
            Box::pin(cli_mods::run_mods_command(
                action, data_dir, ctx, output_fmt,
            ))
            .await?
        }
        Commands::Health { instance } => {
            cli_instances::run_health(&instance, data_dir, output_fmt)?
        }
        Commands::Inventory { instance } => {
            cli_instances::run_inventory(&instance, data_dir, output_fmt)?
        }
        Commands::Registry { action } => {
            Box::pin(cli_govniche::run_registry_command(
                action,
                data_dir,
                ctx,
                output_fmt,
                cli.registry_repo.as_deref(),
            ))
            .await?
        }
        Commands::Snapshots { action } => {
            Box::pin(cli_loadout::run_snapshots_command(
                action, data_dir, ctx, output_fmt,
            ))
            .await?
        }
        Commands::Import {
            action: None,
            path,
            url,
            symlink_saves,
            name,
        } => {
            Box::pin(cli_packs::run_import_file_or_url(
                path,
                url,
                symlink_saves,
                name,
                ctx,
                output_fmt,
            ))
            .await?
        }
        Commands::Launch {
            instance,
            yes,
            timings,
            world,
            server,
        } => {
            Box::pin(cli_instances::run_launch_command(
                ctx, instance, yes, timings, world, server, output_fmt,
            ))
            .await?
        }
        Commands::Auth { action } => {
            Box::pin(cli_misc_parity::run_auth_command(action, ctx, output_fmt)).await?
        }
        Commands::Sync => {
            Box::pin(cli_govniche::run_sync_command(
                data_dir,
                ctx,
                output_fmt,
                cli.registry_repo.as_deref(),
            ))
            .await?
        }
        Commands::Skill => print!("{AGENT_SKILL}"),
        Commands::Mcp { action } => Box::pin(cli_loadout::run_mcp_command(action, ctx)).await?,
        Commands::Runtime { action } => {
            Box::pin(cli_instances::run_runtime_command(action, ctx, output_fmt)).await?
        }
        Commands::Crash { action } => {
            Box::pin(cli_crash::run_crash_command(action, ctx, output_fmt)).await?
        }
        Commands::MigrateData { from, yes } => {
            cli_data::run_migrate_data_command(paths, from, yes, json)?
        }
        Commands::Pack { action } => {
            Box::pin(cli_packs::run_pack_command(
                action, data_dir, ctx, output_fmt,
            ))
            .await?
        }
        Commands::Backup { action } => {
            Box::pin(cli_packs::run_backup(action, data_dir, ctx, output_fmt)).await?
        }
        Commands::Import {
            action: Some(action),
            ..
        } => Box::pin(cli_packs::run_import(action, ctx, output_fmt)).await?,
        Commands::Governance { action } => {
            Box::pin(cli_govniche::run_governance_command(
                action, ctx, output_fmt,
            ))
            .await?
        }
        Commands::Technic { action } => {
            Box::pin(cli_govniche::run_technic_command(action, ctx, output_fmt)).await?
        }
        Commands::Export {
            instance,
            dest,
            world,
            allow_unverified_loader,
        } => {
            Box::pin(cli_packs::run_export(
                instance,
                dest,
                world,
                allow_unverified_loader,
                data_dir,
                ctx,
                output_fmt,
            ))
            .await?
        }
        Commands::Loadout { action } => {
            Box::pin(cli_loadout::run_loadout_command(
                action, data_dir, ctx, output_fmt,
            ))
            .await?
        }
        Commands::Bisect { action } => {
            Box::pin(cli_bisect::run_bisect_command(action, ctx, output_fmt)).await?
        }
        Commands::Lockfile { action } => {
            Box::pin(cli_packs::run_lockfile_command(
                action, data_dir, ctx, output_fmt,
            ))
            .await?
        }
        Commands::Downloads { action } => {
            cli_misc_parity::run_downloads_command(action, ctx, output_fmt)?
        }
        Commands::Games {
            action,
            while_running,
        } => {
            Box::pin(cli_games::run_games_command(
                action,
                ctx,
                paths,
                json,
                while_running,
            ))
            .await?
        }
        Commands::Template { action } => cli_tools::run_template_command(action, ctx, output_fmt)?,
        Commands::World { action } => {
            cli_worlds::run_world_command(action, ctx, &cli_instances::trash_adapter(), output_fmt)?
        }
        Commands::Server { action } => {
            Box::pin(cli_worlds::run_server_command(action, ctx, output_fmt)).await?
        }
        Commands::Log { action } => {
            Box::pin(cli_network::run_log_command(action, ctx, output_fmt)).await?
        }
        Commands::Proxy { action } => cli_network::run_proxy_command(action, ctx, output_fmt)?,
        Commands::Skin { action } => {
            Box::pin(cli_network::run_skin_command(action, ctx, output_fmt)).await?
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::exit_code_for_code;
    use super::exit_code_from_error;
    use super::exit_code_from_launcher_error;
    use super::Cli;
    use super::Commands;
    use super::OutputFormat;
    use agora_core::error::LauncherError;
    use agora_game_minecraft::install_pipeline::CancellationToken;
    use clap::Parser;

    #[test]
    fn every_cli_leaf_command_is_documented() {
        use clap::CommandFactory;

        fn collect(cmd: &clap::Command, path: &mut Vec<String>, leaves: &mut Vec<String>) {
            let subcommands: Vec<_> = cmd
                .get_subcommands()
                .filter(|sub| sub.get_name() != "help")
                .collect();
            if subcommands.is_empty() && !path.is_empty() {
                leaves.push(path.join(" "));
            }
            for sub in subcommands {
                path.push(sub.get_name().to_string());
                collect(sub, path, leaves);
                path.pop();
            }
        }

        let mut leaves = Vec::new();
        collect(&Cli::command(), &mut Vec::new(), &mut leaves);
        let docs = include_str!("../../../docs/CLI.md");
        let missing: Vec<_> = leaves
            .iter()
            .filter(|leaf| !docs.contains(&format!("agora {leaf}")))
            .collect();
        assert!(
            missing.is_empty(),
            "docs/CLI.md does not document these CLI leaf commands: {missing:?}"
        );
    }

    #[test]
    fn cancellation_token_default_is_not_cancelled() {
        let token = CancellationToken::new();
        assert!(!token.is_cancelled());
    }

    #[test]
    fn cancellation_token_cancel_works() {
        let token = CancellationToken::new();
        token.cancel();
        assert!(token.is_cancelled());
    }

    // --- exit-code mapping tests ---

    #[test]
    fn exit_code_local_state_failed() {
        assert_eq!(
            exit_code_from_launcher_error(&LauncherError::LocalStateFailed),
            10
        );
    }

    #[test]
    fn exit_code_instance_locked() {
        assert_eq!(
            exit_code_from_launcher_error(&LauncherError::InstanceLocked),
            11
        );
    }

    #[test]
    fn exit_code_instance_create_failed() {
        assert_eq!(
            exit_code_from_launcher_error(&LauncherError::InstanceCreateFailed),
            12
        );
    }

    #[test]
    fn exit_code_network_offline() {
        assert_eq!(
            exit_code_from_launcher_error(&LauncherError::NetworkOffline),
            20
        );
    }

    #[test]
    fn exit_code_auth_expired() {
        assert_eq!(
            exit_code_from_launcher_error(&LauncherError::AuthExpired),
            40
        );
    }

    #[test]
    fn exit_code_generic_falls_to_one() {
        assert_eq!(
            exit_code_from_launcher_error(&LauncherError::Generic {
                code: "ERR_X".into(),
                message: "x".into(),
            }),
            1
        );
    }

    #[test]
    fn exit_code_from_anyhow_wrapping_launcher_error() {
        let le = LauncherError::LocalStateFailed;
        let err = anyhow::Error::from(le);
        assert_eq!(exit_code_from_error(&err), 10);
    }

    #[test]
    fn exit_code_from_anyhow_plain_message_is_one() {
        let err = anyhow::anyhow!("something went wrong");
        assert_eq!(exit_code_from_error(&err), 1);
    }

    #[test]
    fn exit_code_generic_maps_to_one() {
        assert_eq!(
            exit_code_from_launcher_error(&LauncherError::Generic {
                code: "ERR_INSTANCE_NOT_FOUND".into(),
                message: "Instance 'test' not found".into(),
            }),
            1
        );
    }

    #[test]
    fn exit_code_generic_through_anyhow_maps_to_one() {
        let err: anyhow::Error = LauncherError::Generic {
            code: "ERR_INSTANCE_NOT_FOUND".into(),
            message: "Instance 'test' not found".into(),
        }
        .into();
        assert_eq!(exit_code_from_error(&err), 1);
    }

    /// Every typed variant, the exit code it belongs to, and the `Generic` a
    /// caller builds by wrapping it with extra context. A wrapped error must
    /// keep the exit code of the error it wrapped: the reinstall reason
    /// `LoaderService` prepends used to turn exit 92 (loader downloads
    /// disabled) into 1.
    #[test]
    fn every_error_code_maps_to_the_same_exit_code_wrapped_or_not() {
        fn issue() -> agora_core::error::ProfileIssue {
            agora_core::error::ProfileIssue::corrupt(None, "test profile issue")
        }
        fn confirmation() -> Box<agora_core::error::HashConfirmation> {
            Box::new(agora_core::error::HashConfirmation {
                file: "sodium.jar".into(),
                release: None,
                expected: "0".repeat(64),
                actual: "1".repeat(64),
                expected_from: agora_core::artifact_hash::HashOrigin::CuratorPin,
                also_unmet: Box::new([]),
            })
        }

        let typed: Vec<(&str, LauncherError, i32)> = vec![
            ("NetworkOffline", LauncherError::NetworkOffline, 20),
            (
                "NetworkUnavailable",
                LauncherError::NetworkUnavailable {
                    action: "download the catalog".into(),
                },
                20,
            ),
            (
                "NetworkCertificateUntrusted",
                LauncherError::NetworkCertificateUntrusted { action: None },
                20,
            ),
            (
                "RegistryDownloadFailed",
                LauncherError::RegistryDownloadFailed,
                21,
            ),
            (
                "RegistrySignatureInvalid",
                LauncherError::RegistrySignatureInvalid,
                13,
            ),
            ("SchemaTooNew", LauncherError::SchemaTooNew, 13),
            ("ZipBomb", LauncherError::ZipBomb, 30),
            (
                "OverrideSecurityViolation",
                LauncherError::OverrideSecurityViolation,
                30,
            ),
            ("HashMismatch", LauncherError::HashMismatch, 30),
            (
                "HashConfirmationRequired",
                LauncherError::HashConfirmationRequired(confirmation()),
                30,
            ),
            ("UntrustedSource", LauncherError::UntrustedSource, 31),
            ("DiskFull", LauncherError::DiskFull, 34),
            ("AuthExpired", LauncherError::AuthExpired, 40),
            ("AuthRequired", LauncherError::AuthRequired, 40),
            ("MsaAuthRequired", LauncherError::MsaAuthRequired, 40),
            ("ModrinthDisabled", LauncherError::ModrinthDisabled, 50),
            ("InstanceLocked", LauncherError::InstanceLocked, 11),
            ("SandboxUnavailable", LauncherError::SandboxUnavailable, 50),
            ("MojangNotFound", LauncherError::MojangNotFound, 60),
            ("LaunchFailed", LauncherError::LaunchFailed, 61),
            ("GameCrash", LauncherError::GameCrash, 7),
            ("LocalStateFailed", LauncherError::LocalStateFailed, 10),
            (
                "InstanceCreateFailed",
                LauncherError::InstanceCreateFailed,
                12,
            ),
            ("ProfileWriteFailed", LauncherError::ProfileWriteFailed, 60),
            ("RegistryMissing", LauncherError::RegistryMissing, 13),
            ("UnsupportedLoader", LauncherError::UnsupportedLoader, 61),
            ("VersionNotFound", LauncherError::VersionNotFound, 61),
            (
                "GameVersionNotFound",
                LauncherError::GameVersionNotFound,
                61,
            ),
            (
                "LoaderProfileNotFound",
                LauncherError::LoaderProfileNotFound,
                61,
            ),
            ("ProfileMissing", LauncherError::ProfileMissing(issue()), 11),
            (
                "ProfileUnsupportedMetadata",
                LauncherError::ProfileUnsupportedMetadata(issue()),
                11,
            ),
            ("ProfileCorrupt", LauncherError::ProfileCorrupt(issue()), 11),
            ("JavaIncompatible", LauncherError::JavaIncompatible, 62),
            (
                "JavaRuntimeMissing",
                LauncherError::JavaRuntimeMissing {
                    major: 21,
                    component: "java-runtime-delta".into(),
                },
                62,
            ),
            (
                "JavaRuntimeCatalogMissing",
                LauncherError::JavaRuntimeCatalogMissing {
                    major: 21,
                    os: "windows".into(),
                    arch: "x64".into(),
                },
                62,
            ),
            (
                "UnresolvedPlaceholder",
                LauncherError::UnresolvedPlaceholder,
                70,
            ),
            ("DependencyMissing", LauncherError::DependencyMissing, 70),
            ("McpTooManyRequests", LauncherError::McpTooManyRequests, 80),
            ("McpDenied", LauncherError::McpDenied, 81),
            ("McpUnauthorized", LauncherError::McpUnauthorized, 82),
            (
                "NetworkMojangMetadataDisabled",
                LauncherError::NetworkMojangMetadataDisabled,
                90,
            ),
            (
                "NetworkMojangContentDisabled",
                LauncherError::NetworkMojangContentDisabled,
                91,
            ),
            (
                "NetworkLoaderDisabled",
                LauncherError::NetworkLoaderDisabled,
                92,
            ),
            ("NetworkMsaDisabled", LauncherError::NetworkMsaDisabled, 93),
            (
                "NetworkJavaDisabled",
                LauncherError::NetworkJavaDisabled,
                94,
            ),
            (
                "JavaRuntimeCancelled",
                LauncherError::JavaRuntimeCancelled {
                    major: 21,
                    component: "java-runtime-delta".into(),
                },
                62,
            ),
            (
                "JavaRuntimeDownloadDisabled",
                LauncherError::JavaRuntimeDownloadDisabled {
                    major: 21,
                    component: "java-runtime-delta".into(),
                },
                94,
            ),
            ("MavenDescriptor", LauncherError::MavenDescriptor, 30),
            (
                "MigrationConflict",
                LauncherError::MigrationConflict {
                    message: "conflict".into(),
                },
                71,
            ),
            (
                "MigrationFailed",
                LauncherError::MigrationFailed {
                    message: "failed".into(),
                },
                72,
            ),
            (
                "ProcessCaptureFailed",
                LauncherError::ProcessCaptureFailed {
                    pid: 42,
                    detail: "detail".into(),
                },
                100,
            ),
            (
                "ProcessStale",
                LauncherError::ProcessStale {
                    pid: 42,
                    detail: "detail".into(),
                },
                101,
            ),
            (
                "UserDecisionRequired",
                LauncherError::UserDecisionRequired,
                71,
            ),
        ];

        for (name, error, expected) in typed {
            let code = error.code();
            assert_eq!(
                exit_code_from_launcher_error(&error),
                expected,
                "{name} ({code}) must exit {expected}"
            );
            assert_eq!(
                exit_code_for_code(&code),
                expected,
                "{code} must be in the exit-code table as {expected}"
            );
            let wrapped = LauncherError::Generic {
                code: code.clone(),
                message: format!(
                    "existing install could not be verified; reinstall failed: {error}"
                ),
            };
            assert_eq!(
                exit_code_from_launcher_error(&wrapped),
                expected,
                "a Generic carrying {code} must exit like {name}"
            );
        }

        // A code the table does not classify is still unclassified.
        assert_eq!(
            exit_code_from_launcher_error(&LauncherError::Generic {
                code: "ERR_NOT_A_CODE".into(),
                message: "x".into(),
            }),
            1
        );
    }

    /// The exit-code table as it stood before `agora_core::error_code` held it,
    /// kept as the reference the registry must keep matching: every code the
    /// CLI classified, and 1 for everything else.
    fn pre_registry_exit_table(code: &str) -> i32 {
        match code {
            "ERR_NETWORK_OFFLINE" => 20,
            "ERR_REGISTRY_DOWNLOAD_FAILED" => 21,
            "ERR_REGISTRY_SIGNATURE_INVALID" => 13,
            "ERR_SCHEMA_TOO_NEW" => 13,
            "ERR_ZIP_BOMB" => 30,
            "ERR_OVERRIDE_SECURITY_VIOLATION" => 30,
            "ERR_HASH_MISMATCH" => 30,
            "ERR_HASH_CONFIRMATION_REQUIRED" => 30,
            "ERR_UNTRUSTED_SOURCE" => 31,
            "ERR_DISKFULL" => 34,
            "ERR_AUTH_EXPIRED" => 40,
            "ERR_AUTH_REQUIRED" => 40,
            "ERR_MSA_AUTH_REQUIRED" => 40,
            "ERR_MODRINTH_DISABLED" => 50,
            "ERR_INSTANCE_LOCKED" => 11,
            "ERR_SANDBOX_UNAVAILABLE" => 50,
            "ERR_MOJANG_NOT_FOUND" => 60,
            "ERR_LAUNCH_FAILED" => 61,
            "ERR_GAME_CRASH" => 7,
            "ERR_LOCAL_STATE_FAILED" => 10,
            "ERR_INSTANCE_CREATE_FAILED" => 12,
            "ERR_PROFILE_WRITE_FAILED" => 60,
            "ERR_REGISTRY_MISSING" => 13,
            "ERR_UNSUPPORTED_LOADER" => 61,
            "ERR_VERSION_NOT_FOUND" => 61,
            "ERR_GAME_VERSION_NOT_FOUND" => 61,
            "ERR_LOADER_PROFILE_NOT_FOUND" => 61,
            "ERR_PROFILE_MISSING" => 11,
            "ERR_PROFILE_UNSUPPORTED_METADATA" => 11,
            "ERR_PROFILE_CORRUPT" => 11,
            "ERR_JAVA_INCOMPATIBLE" => 62,
            "ERR_JAVA_RUNTIME_MISSING" => 62,
            "ERR_JAVA_RUNTIME_CATALOG_MISSING" => 62,
            "ERR_UNRESOLVED_PLACEHOLDER" => 70,
            "ERR_DEPENDENCY_MISSING" => 70,
            "ERR_MCP_TOO_MANY_REQUESTS" => 80,
            "ERR_MCP_DENIED" => 81,
            "ERR_MCP_UNAUTHORIZED" => 82,
            "ERR_NETWORK_MOJANG_METADATA_DISABLED" => 90,
            "ERR_NETWORK_MOJANG_CONTENT_DISABLED" => 91,
            "ERR_NETWORK_LOADER_DISABLED" => 92,
            "ERR_NETWORK_MSA_DISABLED" => 93,
            "ERR_NETWORK_JAVA_DISABLED" => 94,
            "ERR_JAVA_RUNTIME_CANCELLED" => 62,
            "ERR_JAVA_RUNTIME_DOWNLOAD_DISABLED" => 94,
            "ERR_MAVEN_DESCRIPTOR" => 30,
            "ERR_MIGRATION_CONFLICT" => 71,
            "ERR_MIGRATION_FAILED" => 72,
            "ERR_PROCESS_CAPTURE_FAILED" => 100,
            "ERR_PROCESS_STALE" => 101,
            "ERR_USER_DECISION_REQUIRED" => 71,
            // Declared after the registry (MASTER_SPEC 32.3); frozen here like the rest.
            "ERR_ZIP_UNSAFE_NAMES" => 30,
            "ERR_STEAM_SANDBOXED" => 71,
            // A rejected certificate is a failure to reach the server, like offline.
            "ERR_NETWORK_CERTIFICATE_UNTRUSTED" => 20,
            _ => 1,
        }
    }

    /// No code may change exit code by moving into the registry: every declared
    /// code answers exactly what the table answered before, and a code the
    /// table classified is still classified (and vice versa).
    #[test]
    fn every_declared_code_keeps_its_pre_registry_exit_code() {
        for code in agora_core::error_code::ALL {
            assert_eq!(
                exit_code_for_code(code.as_str()),
                pre_registry_exit_table(code.as_str()),
                "{} ({:?}) exits differently than before the registry",
                code.as_str(),
                code.area(),
            );
        }

        // The old table classified 51 codes, plus three declared since. If the registry stops
        // declaring one of them the loop above cannot notice, so the count is pinned too.
        let classified = agora_core::error_code::ALL
            .iter()
            .filter(|code| pre_registry_exit_table(code.as_str()) != 1)
            .count();
        assert_eq!(
            classified, 54,
            "the table classifies 54 codes; the registry declares {classified} of them"
        );

        // A string no declaration holds is still unclassified, not a new code.
        assert_eq!(exit_code_for_code("ERR_NOT_A_CODE"), 1);
        assert!(agora_core::error_code::ErrorCode::from_code("ERR_NOT_A_CODE").is_none());
    }

    #[test]
    fn exit_code_from_plain_bail_is_one() {
        let err = anyhow::anyhow!("Instance 'foo' not found");
        assert_eq!(exit_code_from_error(&err), 1);
    }

    // --- OutputFormat tests ---

    #[test]
    fn output_format_human_is_not_json() {
        assert!(!OutputFormat::Human.is_json_output());
    }

    #[test]
    fn output_format_json_is_json() {
        assert!(OutputFormat::Json.is_json_output());
    }

    // --- JSON error envelope tests ---

    #[test]
    fn json_error_envelope_has_required_fields() {
        let err = anyhow::anyhow!("Instance 'foo' not found");
        let code = exit_code_from_error(&err);
        let envelope = serde_json::json!({
            "error": err.to_string(),
            "exitCode": code,
        });
        assert_eq!(envelope["error"], "Instance 'foo' not found");
        assert_eq!(envelope["exitCode"], 1);
    }

    #[test]
    fn json_error_envelope_includes_semantic_code_for_launcher_error() {
        let le = LauncherError::LocalStateFailed;
        let err = anyhow::Error::from(le);
        let code = exit_code_from_error(&err);
        let envelope = serde_json::json!({
            "error": err.to_string(),
            "exitCode": code,
        });
        assert_eq!(envelope["exitCode"], 10);
        assert!(
            envelope["error"].as_str().unwrap().contains("database"),
            "error should mention database"
        );
    }

    #[test]
    fn json_error_envelope_blocks_install() {
        let err =
            anyhow::anyhow!("Install blocked: unresolved errors, conflicts, or pending choices");
        let code = exit_code_from_error(&err);
        assert_eq!(code, 1);
        assert!(
            err.to_string().contains("blocked"),
            "blocked error should contain 'blocked'"
        );
    }

    #[test]
    fn json_error_envelope_blocks_remove() {
        let err = anyhow::anyhow!("Remove blocked: unresolved errors");
        let code = exit_code_from_error(&err);
        assert_eq!(code, 1);
        assert!(
            err.to_string().contains("blocked"),
            "blocked error should contain 'blocked'"
        );
    }

    #[test]
    fn bail_messages_include_expected_content() {
        // Verify that the bail messages used in run_command replacements
        // produce meaningful error text through the top-level envelope.
        let cases: Vec<(&str, &[&str])> = vec![
            ("No local state database found", &["database", "found"]),
            (
                "Instance 'my-instance' not found",
                &["Instance", "not found"],
            ),
            ("Setting 'foo' not found", &["Setting", "not found"]),
            (
                "Path 'C:\\missing' does not exist",
                &["Path", "does not exist"],
            ),
            ("No input provided", &["No input", "provided"]),
        ];
        for (msg, keywords) in cases {
            let err = anyhow::anyhow!("{}", msg);
            let s = err.to_string();
            for kw in keywords {
                assert!(s.contains(kw), "error '{}' should contain '{}'", s, kw);
            }
        }
    }

    #[test]
    fn local_database_overrides_parse_as_global_flags() {
        let cli = Cli::try_parse_from([
            "agora",
            "--fresh-database",
            "--migrate-without-backup",
            "paths",
        ])
        .expect("both overrides are global");
        assert!(cli.fresh_database);
        assert!(cli.migrate_without_backup);
    }

    #[test]
    fn skill_parses_and_prints_a_skill_document() {
        let cli = Cli::try_parse_from(["agora", "skill"]).expect("should parse");
        assert!(matches!(cli.command, Commands::Skill));
        // Agents load it as a skill file, so the frontmatter has to come first.
        assert!(crate::AGENT_SKILL.starts_with("---\nname: agora\n"));
        assert!(crate::AGENT_SKILL.contains("Never pass `--yes` on your own."));
    }

    #[test]
    fn exit_code_user_decision_required() {
        assert_eq!(
            exit_code_from_launcher_error(&LauncherError::UserDecisionRequired),
            71
        );
    }
}
