use clap::Subcommand;

use crate::{
    cli_discovery, cli_game_catalog, cli_game_content, cli_game_import, cli_game_instances,
    cli_game_launch, cli_game_tools, cli_game_user_files,
};

#[derive(Subcommand)]
pub(crate) enum GamesCmd {
    /// Discover all game installs on the machine.
    Discover,
    /// List supported games and their identified installs.
    List,
    /// Add or remove game folders that Agora's store scan did not find (MASTER_SPEC §26.3).
    Folder {
        #[command(subcommand)]
        action: cli_discovery::FolderCmd,
    },
    /// Find and connect Steam client folders.
    Steam {
        #[command(subcommand)]
        action: cli_discovery::SteamCmd,
    },
    /// Manage pinned bases for games.
    Base {
        #[command(subcommand)]
        action: cli_game_catalog::BaseCmd,
    },
    /// Manage content store for mod assets.
    Content {
        #[command(subcommand)]
        action: cli_game_content::ContentCmd,
    },
    /// Browse the catalog entries for games other than Minecraft.
    Catalog {
        #[command(subcommand)]
        action: cli_game_catalog::CatalogCmd,
    },
    /// Run a game through an instance from Steam's launch options (Linux, Proton).
    Wrap {
        /// The command Steam supplies as %command%, with its arguments.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Show what the wrapper did on its last runs, from its own log.
    #[command(name = "wrap-log")]
    WrapLog {
        /// How many of the last entries to print.
        #[arg(long, default_value_t = 3, value_name = "N")]
        lines: usize,
    },
    /// Manage game instances.
    Instance {
        #[command(subcommand)]
        action: cli_game_instances::GameInstanceCmd,
    },
    /// Launch a game from its pinned base.
    Launch {
        /// Base ID of the pinned base to launch.
        base_id: String,
        /// Wait for the game process to exit.
        #[arg(long)]
        wait: bool,
        /// Launch even if the base fails verification.
        #[arg(long)]
        launch_anyway: bool,
        /// Start the game's own executable, not a framework loader such as SKSE's.
        #[arg(long)]
        plain: bool,
    },
    /// Manage per-user game files and journaled swap sessions.
    #[command(name = "user-files")]
    UserFiles {
        #[command(subcommand)]
        action: cli_game_user_files::UserFilesCmd,
    },
    /// Show or put back the real install's Data folder when a tool run swapped it (MASTER_SPEC §26.9).
    #[command(name = "tools-swap")]
    ToolsSwap {
        #[command(subcommand)]
        action: cli_game_tools::ToolsSwapCmd,
    },
    /// Import an existing setup from another mod manager (MASTER_SPEC §26.10).
    Import {
        #[command(subcommand)]
        action: cli_game_import::ImportCmd,
    },
}

pub(crate) async fn run_games_command(
    action: GamesCmd,
    ctx: &agora_core::ctx::Ctx,
    paths: &agora_core::app_paths::AppPaths,
    json: bool,
    while_running: bool,
) -> anyhow::Result<()> {
    match action {
        GamesCmd::Discover => cli_discovery::run_discover(ctx, json)?,
        GamesCmd::Wrap { command } => cli_game_launch::run_wrap_command(ctx, command, json)?,
        GamesCmd::WrapLog { lines } => cli_game_launch::run_wrap_log_command(ctx, lines, json)?,
        GamesCmd::List => cli_discovery::run_list(ctx, json)?,
        GamesCmd::Folder { action } => cli_discovery::run_games_folder(action, ctx, json)?,
        GamesCmd::Steam { action } => cli_discovery::run_games_steam(action, ctx, json)?,
        GamesCmd::Base { action } => cli_game_catalog::run_base_command(ctx, action, json)?,
        GamesCmd::Catalog { action } => {
            cli_game_catalog::run_catalog_command(ctx, action, json).await?
        }
        GamesCmd::Content { action } => {
            cli_game_content::run_content_command(ctx, paths, action, json)?
        }
        GamesCmd::Instance { action } => {
            cli_game_instances::run_game_instance_command(ctx, action, json, while_running)?
        }
        GamesCmd::Launch {
            base_id,
            wait,
            launch_anyway,
            plain,
        } => cli_game_launch::run_pinned_base_launch_command(
            ctx,
            base_id,
            wait,
            launch_anyway,
            plain,
            json,
        )?,
        GamesCmd::ToolsSwap { action } => {
            cli_game_tools::run_tools_swap_command(ctx, json, action)?
        }
        GamesCmd::Import { action } => cli_game_import::run_games_import(ctx, action, json)?,
        GamesCmd::UserFiles { action } => {
            cli_game_user_files::run_user_files_command(ctx, action, json)?
        }
    }
    Ok(())
}
