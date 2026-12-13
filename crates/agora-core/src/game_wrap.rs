//! `agora games wrap`: Steam and external launchers run instances in the Linux view
//! (MASTER_SPEC §26.5).
//!
//! Steam starts a game through the command the player puts in its launch options. When that is
//! `agora games wrap %command%`, this module picks the instance to play, opens the session in the
//! ledger, mounts the instance's view over the game's install folder (or steps down to links or
//! copies, announced), waits, closes the session and diagnoses it with the same crash pipeline
//! `games instance launch --wait` uses on Windows.
//!
//! `games instance launch` writes a [`PendingLaunch`] and hands the game to Steam, or asks the
//! player to start the game in an external launcher. The wrapper claims the record when the
//! requested game arrives. With no record it can use a Steam store game's default instance.
//! With neither it runs the launcher's command untouched and says why.
//!
//! The install record and launcher supply the prefix. The game definition supplies per-user paths.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, UNIX_EPOCH};

use agora_game_api::path::absolute_host_path;
use agora_game_api::{
    BaseReference, ConditionFacts, GameDefinition, GameId, GamePath, StoreId, UserFileStrategy,
    VersionSource,
};
use serde::{Deserialize, Serialize};

use crate::crash_live::LivePacks;
use crate::ctx::Ctx;
use crate::error_code::ErrorCode;
use crate::game_deploy::{DeployError, DeployMode, RedirectedFolders};
use crate::game_discovery::steam::{
    self,
    roots::{SandboxedSteam, SteamClient},
};
use crate::game_instance;
use crate::game_launch::{AppliedAlternative, LaunchRoots, ResolvedLaunch};
use crate::linux_view::{self, CommandSpec, PerUserMount, ViewOutcome, ViewRequest};
use crate::lock_manager::LockResource;
use crate::wrap_log::{LaunchRetry, LaunchRetryReason};

/// How long a `games instance launch` record is trusted. Steam starts the wrapper within seconds;
/// two minutes leaves room for the store's own start-up without letting yesterday's launch claim
/// today's.
pub const PENDING_WINDOW: Duration = Duration::from_secs(120);

/// Points Steam launches at an invented command. Test hook; nothing in the product sets it.
pub const STEAM_COMMAND_ENV: &str = "AGORA_STEAM_COMMAND";

/// One `games instance launch` waiting for the launcher to start the wrapper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingLaunch {
    pub instance_id: String,
    pub game: String,
    pub created_unix_ms: i64,
    /// The launch asked to skip framework loaders, so the wrapper must not substitute one either.
    #[serde(default)]
    pub plain: bool,
    /// If the wrapper receives this hand-off, pass the Steam command through unchanged.
    #[serde(default)]
    pub without_mods: bool,
    #[serde(default)]
    pub route: PendingRoute,
    /// The player answered "start this one anyway" while another instance of the game runs. The
    /// wrapper makes the same decision as the launch, so it must hear the same answer.
    #[serde(default)]
    pub alongside: bool,
    /// The player chose to leave files below redirected folders alone.
    #[serde(default)]
    pub skip_redirected: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingRoute {
    #[default]
    Steam,
    Shortcut {
        app_id: u32,
        steam_root: PathBuf,
    },
    Launcher,
}

impl PendingRoute {
    /// How the launcher reached the wrapper, for the wrap log.
    pub fn describe(&self) -> String {
        match self {
            Self::Steam => "Steam store app".to_string(),
            Self::Shortcut { app_id, .. } => format!("Steam shortcut {app_id}"),
            Self::Launcher => "another launcher".to_string(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WrapError {
    #[error("no command was given; configure the launcher to pass its game command after 'agora games wrap'")]
    NoCommand,
    #[error("{0}")]
    Instance(#[from] game_instance::InstanceError),
    #[error("{0}")]
    UserFiles(#[from] crate::game_user_files::UserFilesError),
    #[error("{0}")]
    Deploy(#[from] crate::game_deploy::DeployError),
    #[error("the game's definition could not be read: {0}")]
    Definition(String),
    #[error(
        "Instance '{0}' has no Steam store install or matching Steam shortcut. Add its game executable to Steam, or configure another launcher with 'agora games wrap' and select the launcher route."
    )]
    NotSteam(String),
    #[error("the source install for '{0}' could not be found")]
    InstallNotFound(String),
    #[error("Steam shortcuts could not be resolved: {0}")]
    Shortcut(String),
    #[error("launching through an external Wine or Proton launcher is available on Linux")]
    LauncherPlatform,
    #[error("the command could not be matched to the declared game executable for '{0}'")]
    Executable(String),
    #[error("Steam is not installed, or its 'steam' command is not on PATH")]
    SteamMissing,
    #[error("Steam could not be asked to start the game: {0}")]
    SteamStart(String),
    #[error("{0}")]
    SandboxedSteam(String),
    #[error("--without-mods is available for Steam instance launches on Linux")]
    WithoutModsPlatform,
    #[error("the instance's view could not run: {0}")]
    View(#[from] crate::linux_view::ViewError),
    #[error("the per-user file '{}' cannot be used: {reason}", path.display())]
    PerUserFile { path: PathBuf, reason: String },
    #[error("the Wine or Proton prefix could not be found: {0}")]
    Prefix(String),
    #[error("the command could not be started: {0}")]
    Command(String),
    #[error("the instance's default could not be saved: {0}")]
    Settings(String),
    #[error("the wrapper launch record could not be updated: {0}")]
    LaunchRecord(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Paths(#[from] crate::error::LauncherError),
}

impl WrapError {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::SandboxedSteam(_) => Some(ErrorCode::SteamSandboxed),
            Self::Instance(game_instance::InstanceError::AnotherInstanceRunning { .. }) => {
                Some(ErrorCode::InstanceRunning)
            }
            _ => None,
        }
    }
}

/// What a wrapper run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WrapOutcome {
    /// The command ran with the instance's view (or its announced step-down).
    Ran {
        instance_id: String,
        mechanism: String,
        exit_code: Option<i32>,
        stepped_down: Option<String>,
        /// Why putting the player's files back after a step-down failed, if it did. The files
        /// stay swapped in and the next launch or a restore finishes the job.
        restore_error: Option<String>,
    },
    /// No instance was chosen, so Steam's command ran untouched and the reason says why.
    PassedThrough {
        reason: String,
        exit_code: Option<i32>,
    },
}

impl WrapOutcome {
    /// The exit code the wrapper process should return.
    pub fn exit_code(&self) -> i32 {
        match self {
            WrapOutcome::Ran { exit_code, .. } | WrapOutcome::PassedThrough { exit_code, .. } => {
                exit_code.unwrap_or(1)
            }
        }
    }
}

/// What the Steam wrapper decided about starting the game through a framework loader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoaderSubstitution {
    /// Steam's arguments, with the game executable replaced by the loader when one applies.
    pub args: Vec<String>,
    /// The alternative that was applied, for the one-line announcement the Windows launch prints.
    pub applied: Option<AppliedAlternative>,
    /// Why the command was left unchanged when the loader was wanted, for stderr.
    pub reason: Option<String>,
}

/// Rewrite Steam's command so the game starts through the launch alternative the game definition
/// declares, using the same [`apply_launch_alternative_with_facts`](crate::game_launch::apply_launch_alternative_with_facts)
/// decision the Windows launch uses.
///
/// Steam starts a Proton game as `<proton> waitforexitandrun <game exe>` (Valve's Proton README,
/// <https://github.com/ValveSoftware/Proton>): its command names the game's own executable, so a
/// framework loader installed beside it is never used. When an alternative applies, the game
/// executable argument is replaced by the loader's executable from the same folder; Proton's
/// wrapper, its arguments and everything else Steam passed stay untouched. An argument matches the
/// game's executable when its file name, case-insensitively, is one the definition declares (the
/// launch recipe or a version source), or is a launcher variant sharing that name's stem (Steam
/// names Skyrim SE's game `SkyrimSELauncher.exe`, the definition declares `SkyrimSE.exe`).
///
/// `plain` skips the alternative, as `games instance launch --plain` does. A wanted loader with no
/// matching argument, or one that cannot be started, leaves the command unchanged and says why.
pub fn loader_substitution(
    definition: &GameDefinition,
    roots: &LaunchRoots,
    facts: &dyn ConditionFacts,
    plain: bool,
    args: &[String],
) -> LoaderSubstitution {
    if plain {
        return LoaderSubstitution {
            args: args.to_vec(),
            applied: None,
            reason: None,
        };
    }

    let mut resolved = ResolvedLaunch {
        program: PathBuf::new(),
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: PathBuf::new(),
    };
    let mut notes = Vec::new();
    let alternative = match crate::game_launch::apply_launch_alternative_with_facts(
        definition,
        roots,
        &mut resolved,
        facts,
        &mut notes,
    ) {
        Ok(alternative) => alternative,
        Err(error) => {
            return LoaderSubstitution {
                args: args.to_vec(),
                applied: None,
                reason: Some(format!("the game's loader could not be used ({error})")),
            }
        }
    };
    let Some(alternative) = alternative else {
        return LoaderSubstitution {
            args: args.to_vec(),
            applied: None,
            reason: None,
        };
    };

    let Some(index) = args
        .iter()
        .position(|arg| is_game_executable_arg(arg, definition))
    else {
        return LoaderSubstitution {
            args: args.to_vec(),
            applied: None,
            reason: Some(
                "no argument in Steam's command named the game's executable, so the loader was not used"
                    .to_string(),
            ),
        };
    };

    let Some(loader_name) = resolved
        .program
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
    else {
        return LoaderSubstitution {
            args: args.to_vec(),
            applied: None,
            reason: Some("the game's loader has no executable name".to_string()),
        };
    };

    let mut rewritten = args.to_vec();
    rewritten[index] = replace_file_name(&rewritten[index], &loader_name);
    LoaderSubstitution {
        args: rewritten,
        applied: Some(alternative),
        reason: None,
    }
}

/// Replace just the last path component of `value`, keeping the folder and the separator style
/// Steam used (Proton names the game's executable as a path, Unix- or Windows-style).
fn replace_file_name(value: &str, name: &str) -> String {
    match value.rfind(['/', '\\']) {
        Some(index) => format!("{}{}", &value[..=index], name),
        None => name.to_string(),
    }
}

/// The last path component of a command argument, with either separator style.
fn argument_file_name(value: &str) -> &str {
    value.rsplit(['/', '\\']).next().unwrap_or(value)
}

/// Whether a Steam command argument names the game's own executable, which is what a framework's
/// loader replaces. The names come from the game definition; a launcher variant (Steam names Skyrim
/// SE's game `SkyrimSELauncher.exe` where the definition declares `SkyrimSE.exe`) shares the
/// declared name's stem. Comparison ignores case, and the argument may be a full path.
pub(crate) fn is_game_executable_arg(argument: &str, definition: &GameDefinition) -> bool {
    let name = argument_file_name(argument);
    if name.is_empty() {
        return false;
    }
    declared_executable_names(definition)
        .iter()
        .any(|declared| {
            if name.eq_ignore_ascii_case(declared) {
                return true;
            }
            let declared_stem = declared
                .rsplit_once('.')
                .map(|(stem, _)| stem)
                .unwrap_or(declared);
            let name_stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name);
            !declared_stem.is_empty()
                && name_stem.len() > declared_stem.len()
                && name_stem
                    .get(..declared_stem.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(declared_stem))
        })
}

/// The game executable names the definition declares: its launch recipe's executable and any
/// executable version sources.
fn declared_executable_paths(definition: &GameDefinition) -> Vec<&str> {
    let mut paths = Vec::new();
    if let Some(recipe) = &definition.launch {
        let path = match &recipe.executable {
            GamePath::Runtime { path }
            | GamePath::Install { path, .. }
            | GamePath::Base { path, .. }
            | GamePath::Instance { path }
            | GamePath::Layer { path, .. }
            | GamePath::RuntimeComponent { path, .. }
            | GamePath::UserData { path, .. } => Some(path.as_str()),
            GamePath::Artifact { .. } => None,
        };
        if let Some(path) = path.filter(|path| !path.is_empty()) {
            paths.push(path);
        }
    }
    for source in &definition.version_sources {
        if let VersionSource::Executable { path } = source {
            if !path.as_str().is_empty() {
                paths.push(path.as_str());
            }
        }
    }
    paths
}

fn declared_executable_names(definition: &GameDefinition) -> Vec<&str> {
    declared_executable_paths(definition)
        .into_iter()
        .filter_map(|path| path.rsplit('/').next())
        .collect()
}

fn install_executables(
    ctx: &Ctx,
    game: &GameId,
    install: &Path,
) -> Result<Vec<PathBuf>, WrapError> {
    let definition = ctx
        .games
        .game(game)
        .ok_or_else(|| WrapError::Definition(game.to_string()))?;
    Ok(declared_executable_paths(definition)
        .into_iter()
        .map(|path| install.join(path))
        .collect())
}

/// What Steam's launch options look like for one instance.
pub fn launch_status(ctx: &Ctx, instance_id: &str) -> Result<steam::SteamLaunchStatus, WrapError> {
    let found = crate::game_discovery::platform::find_steam_launch_roots();
    let roots = steam::roots::with_connected_for_launch(&ctx.paths, &found)?;
    let (clients, problems) = steam::roots::client_roots(&roots);
    let manifest = game_instance::get_manifest(ctx, instance_id)?;
    let target = steam_target(ctx, &manifest, &clients)?;
    let client = target.client(&clients, dirs::home_dir().as_deref(), &problems);
    Ok(target.status(client.as_ref().map_err(String::as_str)))
}

enum SteamTarget<'a> {
    Store {
        app_id: String,
        clients: Vec<&'a Path>,
    },
    Shortcut(steam::shortcuts::Shortcut),
}

impl SteamTarget<'_> {
    fn client<'a>(
        &'a self,
        clients: &'a [PathBuf],
        home: Option<&Path>,
        problems: &[String],
    ) -> Result<SteamClient<'a>, String> {
        match self {
            Self::Shortcut(shortcut) => {
                steam::roots::select_client([shortcut.steam_root.as_path()], home, true)
            }
            Self::Store { clients, .. } if !clients.is_empty() => {
                steam::roots::select_client(clients.iter().copied(), home, true)
            }
            Self::Store { .. } => {
                if let Some(problem) = problems.first() {
                    return Err(problem.clone());
                }
                steam::roots::select_client(clients.iter().map(PathBuf::as_path), home, false)
            }
        }
    }

    fn status(&self, client: Result<&SteamClient<'_>, &str>) -> steam::SteamLaunchStatus {
        match self {
            Self::Store { app_id, .. } => steam::proton::client_launch_status(app_id, client),
            Self::Shortcut(shortcut) => {
                let mut status = shortcut.status.clone();
                match client {
                    Ok(client) => {
                        status.sandbox_warning = client.sandbox.map(SandboxedSteam::warning)
                    }
                    Err(problem) => status.problems.push(problem.into()),
                }
                status
            }
        }
    }
}

fn steam_target<'a>(
    ctx: &Ctx,
    manifest: &game_instance::GameInstanceManifest,
    clients: &'a [PathBuf],
) -> Result<SteamTarget<'a>, WrapError> {
    let (install, app_id) = instance_install(ctx, manifest)?;
    if let Some(app) = steam::adapter::app_at(clients, &install, app_id.as_deref())
        .map_err(WrapError::SteamStart)?
    {
        return Ok(SteamTarget::Store {
            app_id: app.app_id,
            clients: app.roots,
        });
    }
    if let Some(app_id) = app_id {
        return Ok(SteamTarget::Store {
            app_id,
            clients: Vec::new(),
        });
    }
    let executables = install_executables(ctx, &manifest.game, &install)?;
    // Only a client's account configuration can select a shortcut.
    steam::shortcuts::find(clients, &install, &executables)
        .map_err(WrapError::Shortcut)?
        .map(SteamTarget::Shortcut)
        .ok_or_else(|| WrapError::NotSteam(manifest.instance_id.clone()))
}

/// Which platform route an instance launch takes. `Native` follows the build target; tests pass
/// `Linux` to exercise the Steam hand-off on any host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchPlatform {
    Linux,
    Native,
}

impl LaunchPlatform {
    fn is_linux(self) -> bool {
        self == Self::Linux || cfg!(target_os = "linux")
    }
}

/// The one decision a launch has to make before it starts anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformLaunch {
    /// Run the ordinary launch. The caller owns the session and the exit watch.
    Ordinary,
    /// Steam was asked to run the game through `agora games wrap`. The wrapper owns the session
    /// and the exit watch; the caller only reports the hand-off.
    Steam(steam::SteamLaunchStatus),
}

/// Ask Steam to open a launch URL. The store's command implements this; tests inject a fake that
/// records the URL instead of starting a process.
pub trait SteamLauncher: Send + Sync {
    fn start(&self, url: &str) -> std::io::Result<()>;
    /// The command used, shown in the launch status.
    fn describe(&self) -> String;
    /// The Steam trees this launcher can see. Fixtures supply their own tree.
    fn steam_roots(&self) -> Vec<PathBuf> {
        crate::game_discovery::platform::find_steam_launch_roots()
    }
    /// The home directory used to classify the roots. Fixtures can supply their own home.
    fn home(&self) -> Option<PathBuf> {
        dirs::home_dir()
    }
}

/// Ask Steam to start an instance: record the pending launch, then open `steam://rungameid/<app>`.
/// The wrapper Steam starts finds the record and runs the instance.
pub fn start_via_steam(
    ctx: &Ctx,
    instance_id: &str,
    plain: bool,
) -> Result<steam::SteamLaunchStatus, WrapError> {
    // A caller with no user to ask does not answer the "another copy is running" question.
    start_steam_launch(ctx, instance_id, None, plain, false, false, false)
}

/// [`start_via_steam`] with an injected launcher, so a launch hand-off can be tested without a
/// Steam install or a real process. `plain` travels in the pending launch so the wrapper skips the
/// game's framework loader too.
pub fn start_via_steam_with(
    ctx: &Ctx,
    instance_id: &str,
    launcher: &dyn SteamLauncher,
    plain: bool,
) -> Result<steam::SteamLaunchStatus, WrapError> {
    start_steam_launch(ctx, instance_id, Some(launcher), plain, false, false, false)
}

fn start_steam_launch(
    ctx: &Ctx,
    instance_id: &str,
    launcher: Option<&dyn SteamLauncher>,
    plain: bool,
    without_mods: bool,
    alongside: bool,
    skip_redirected: bool,
) -> Result<steam::SteamLaunchStatus, WrapError> {
    let manifest = game_instance::get_manifest(ctx, instance_id)?;
    let found = launcher.map_or_else(
        crate::game_discovery::platform::find_steam_launch_roots,
        SteamLauncher::steam_roots,
    );
    let roots = match steam::roots::with_connected_for_launch(&ctx.paths, &found) {
        Ok(roots) => roots,
        // The opt-in can use a detected client even when Agora cannot read connected roots.
        Err(_) if without_mods => steam::roots::unique_roots(found),
        Err(error) => return Err(unverified_steam(&error.to_string())),
    };
    let (clients, problems) = steam::roots::client_roots(&roots);
    let target = steam_target(ctx, &manifest, &clients)?;
    let (game_id, route) = match &target {
        SteamTarget::Store { app_id, .. } => (app_id.clone(), PendingRoute::Steam),
        SteamTarget::Shortcut(shortcut) => (
            steam::shortcuts::game_id(shortcut.app_id).to_string(),
            PendingRoute::Shortcut {
                app_id: shortcut.app_id,
                steam_root: shortcut.steam_root.clone(),
            },
        ),
    };
    let home = launcher.map_or_else(dirs::home_dir, SteamLauncher::home);
    let client = target.client(&clients, home.as_deref(), &problems);
    if !without_mods {
        match &client {
            Ok(SteamClient {
                sandbox: Some(sandbox),
                ..
            }) => return Err(sandbox_refusal(*sandbox)),
            Err(reason) => return Err(unverified_steam(reason)),
            Ok(_) => {}
        }
    }
    let native;
    let launcher = match launcher {
        Some(launcher) => launcher,
        None => {
            native = native_steam_launcher(&clients, &client, home.as_deref())
                .map_err(|reason| unverified_steam(&reason))?
                .ok_or(WrapError::SteamMissing)?;
            if !without_mods {
                match native.sandbox() {
                    Ok(Some(sandbox)) => return Err(sandbox_refusal(sandbox)),
                    Err(reason) => return Err(unverified_steam(&reason)),
                    Ok(None) => {}
                }
            }
            &native
        }
    };
    let mut status = target.status(client.as_ref().map_err(String::as_str));
    check_handoff_peer(ctx, instance_id, &manifest.game, alongside)?;
    if !without_mods {
        status.plugin_warning = plugin_warning(ctx, &manifest)?;
    }
    let record = launch_record(ctx, instance_id)?;
    let lock = pending_lock(ctx)?;
    let mut pending = pending_launch(ctx, &record, plain, route, alongside, skip_redirected);
    pending.without_mods = without_mods;
    write_pending_locked(ctx, &pending)?;
    let started = launcher.start(&format!("steam://rungameid/{game_id}"));
    if let Err(error) = started {
        // Nothing will pick the record up, so it must not claim a later launch.
        remove_pending(ctx)?;
        if error.kind() == std::io::ErrorKind::NotFound {
            return Err(WrapError::SteamMissing);
        }
        return Err(WrapError::SteamStart(error.to_string()));
    }
    drop(lock);
    status.launcher = launcher.describe();
    status.without_mods = without_mods;
    Ok(status)
}

fn sandbox_refusal(sandbox: SandboxedSteam) -> WrapError {
    WrapError::SandboxedSteam(format!(
        "Your mods won't load: this Steam is the {} version, which runs games in a sandbox Agora can't reach, so the game would start without your mods or SKSE. Install Steam from Valve's package (on Ubuntu: `sudo apt install steam-installer`), or launch through another launcher (see `agora games instance launch --via-launcher`). To start the game anyway without your mods, use --without-mods.",
        sandbox.package()
    ))
}

fn unverified_steam(reason: &str) -> WrapError {
    WrapError::SandboxedSteam(format!(
        "Agora could not verify whether Steam can load your mods: {reason}. Launch through another launcher (see `agora games instance launch --via-launcher`), or use --without-mods to start this game without your mods."
    ))
}

/// Arm one launch for a player who will start their own Wine or Proton launcher.
pub fn arm_launcher_launch(
    ctx: &Ctx,
    instance_id: &str,
    platform: LaunchPlatform,
    plain: bool,
    alongside: bool,
    skip_redirected: bool,
) -> Result<i64, WrapError> {
    if !platform.is_linux() {
        return Err(WrapError::LauncherPlatform);
    }
    let manifest = game_instance::get_manifest(ctx, instance_id)?;
    check_handoff_peer(ctx, instance_id, &manifest.game, alongside)?;
    let (install, _) = instance_install(ctx, &manifest)?;
    if !install_executables(ctx, &manifest.game, &install)?
        .iter()
        .any(|path| path.is_file())
    {
        return Err(WrapError::Executable(instance_id.to_string()));
    }
    let record = launch_record(ctx, instance_id)?;
    let _lock = pending_lock(ctx)?;
    let pending = pending_launch(
        ctx,
        &record,
        plain,
        PendingRoute::Launcher,
        alongside,
        skip_redirected,
    );
    write_pending_locked(ctx, &pending)?;
    Ok(pending
        .created_unix_ms
        .saturating_add(PENDING_WINDOW.as_millis() as i64))
}

pub const LAUNCHER_NEXT_STEP: &str =
    "Start the game from your launcher now. This instance is armed for two minutes and will use the launcher's Wine or Proton prefix. The launcher's command prefix must be 'agora games wrap'.";

pub const LAUNCHER_UNTESTED: &str =
    "Launching through an external Wine or Proton launcher on Linux has not been tested on real hardware yet.";

fn check_handoff_peer(
    ctx: &Ctx,
    instance_id: &str,
    game: &GameId,
    alongside: bool,
) -> Result<(), WrapError> {
    let definition = ctx
        .games
        .game(game)
        .ok_or_else(|| WrapError::Definition(game.to_string()))?;
    Ok(game_instance::check_no_other_instance_running(
        ctx,
        instance_id,
        definition,
        alongside,
    )?)
}

/// A warning the hand-off can show before the other process runs the plugin sync.
pub fn launch_plugin_warning(ctx: &Ctx, instance_id: &str) -> Result<Option<String>, WrapError> {
    plugin_warning(ctx, &game_instance::get_manifest(ctx, instance_id)?)
}

fn plugin_warning(
    ctx: &Ctx,
    manifest: &game_instance::GameInstanceManifest,
) -> Result<Option<String>, WrapError> {
    let Some(definition) = ctx.games.game(&manifest.game) else {
        return Ok(None);
    };
    Ok(game_instance::plugin_mapping_warning(
        ctx, manifest, definition,
    )?)
}

fn pending_launch(
    ctx: &Ctx,
    record: &game_instance::GameInstanceRecord,
    plain: bool,
    route: PendingRoute,
    alongside: bool,
    skip_redirected: bool,
) -> PendingLaunch {
    PendingLaunch {
        instance_id: record.instance_id.clone(),
        game: record.game.to_string(),
        created_unix_ms: now_ms(ctx),
        plain,
        without_mods: false,
        route,
        alongside,
        skip_redirected,
    }
}

fn launch_record(
    ctx: &Ctx,
    instance_id: &str,
) -> Result<game_instance::GameInstanceRecord, WrapError> {
    game_instance::get(ctx, instance_id)?
        .ok_or_else(|| game_instance::InstanceError::NotFound(instance_id.to_string()).into())
}

/// The shared platform dispatch: the CLI and the desktop both call it so a Linux Steam install
/// always goes through the wrapper, whichever surface started the launch. `alongside` is the
/// player's answer to "another instance of this game is running"; it is recorded in the pending
/// launch so the wrapper makes the same decision.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_launch(
    ctx: &Ctx,
    instance_id: &str,
    platform: LaunchPlatform,
    plain: bool,
    without_mods: bool,
    alongside: bool,
    skip_redirected: bool,
) -> Result<PlatformLaunch, WrapError> {
    dispatch_launch_using(
        ctx,
        instance_id,
        platform,
        None,
        plain,
        without_mods,
        alongside,
        skip_redirected,
    )
}

/// [`dispatch_launch`] with an injected Steam launcher, for testing the hand-off both surfaces
/// use.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_launch_with(
    ctx: &Ctx,
    instance_id: &str,
    platform: LaunchPlatform,
    launcher: &dyn SteamLauncher,
    plain: bool,
    without_mods: bool,
    alongside: bool,
    skip_redirected: bool,
) -> Result<PlatformLaunch, WrapError> {
    dispatch_launch_using(
        ctx,
        instance_id,
        platform,
        Some(launcher),
        plain,
        without_mods,
        alongside,
        skip_redirected,
    )
}

#[allow(clippy::too_many_arguments)]
fn dispatch_launch_using(
    ctx: &Ctx,
    instance_id: &str,
    platform: LaunchPlatform,
    launcher: Option<&dyn SteamLauncher>,
    plain: bool,
    without_mods: bool,
    alongside: bool,
    skip_redirected: bool,
) -> Result<PlatformLaunch, WrapError> {
    if !platform.is_linux() {
        if without_mods {
            return Err(WrapError::WithoutModsPlatform);
        }
        return Ok(PlatformLaunch::Ordinary);
    }
    start_steam_launch(
        ctx,
        instance_id,
        launcher,
        plain,
        without_mods,
        alongside,
        skip_redirected,
    )
    .map(PlatformLaunch::Steam)
}

fn native_steam_launcher(
    roots: &[PathBuf],
    client: &Result<SteamClient<'_>, String>,
    home: Option<&Path>,
) -> Result<Option<StoreSteamLauncher>, String> {
    if let Some(program) = std::env::var_os(STEAM_COMMAND_ENV) {
        return Ok(Some(StoreSteamLauncher::Native(PathBuf::from(program))));
    }
    let path = std::env::var_os("PATH");
    if let Ok(client) = client {
        return match client.sandbox {
            Some(SandboxedSteam::Flatpak) => {
                Ok(find_executable(path.as_deref(), "flatpak").map(StoreSteamLauncher::Flatpak))
            }
            Some(SandboxedSteam::Snap) => {
                Ok(find_executable(path.as_deref(), "snap").map(StoreSteamLauncher::Snap))
            }
            None => find_native_steam(path.as_deref()),
        };
    }
    // Only the explicit unmodded override can reach here without a selected client.
    let sandbox = |root: &Path| SandboxedSteam::at(root, home);
    let flatpak_root = roots
        .iter()
        .any(|root| sandbox(root) == Some(SandboxedSteam::Flatpak));
    Ok(launcher_in(path.as_deref(), flatpak_root).or_else(|| {
        roots
            .iter()
            .any(|root| sandbox(root) == Some(SandboxedSteam::Snap))
            .then(|| find_executable(path.as_deref(), "snap").map(StoreSteamLauncher::Snap))
            .flatten()
    }))
}

/// How Steam can be asked to start a game on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StoreSteamLauncher {
    /// The store's own `steam` command.
    Native(PathBuf),
    /// A Flatpak install has no `steam` on `PATH`; its command names the sandbox.
    Flatpak(PathBuf),
    Snap(PathBuf),
}

impl StoreSteamLauncher {
    fn sandbox(&self) -> Result<Option<SandboxedSteam>, String> {
        match self {
            Self::Snap(_) => Ok(Some(SandboxedSteam::Snap)),
            Self::Flatpak(_) => Ok(Some(SandboxedSteam::Flatpak)),
            Self::Native(program) => {
                let resolved = program.canonicalize().map_err(|error| {
                    format!(
                        "Steam's command '{}' could not be resolved: {error}",
                        program.display()
                    )
                })?;
                // Ubuntu exposes the Steam Snap as a `steam` command pointing at `snap`.
                Ok((resolved.file_name() == Some(OsStr::new("snap")))
                    .then_some(SandboxedSteam::Snap))
            }
        }
    }

    fn command(&self, url: &str) -> Command {
        match self {
            StoreSteamLauncher::Native(program) => {
                let mut command = Command::new(program);
                command.arg(url);
                command
            }
            StoreSteamLauncher::Flatpak(program) => {
                let mut command = Command::new(program);
                command.args(["run", "com.valvesoftware.Steam", url]);
                command
            }
            StoreSteamLauncher::Snap(program) => {
                let mut command = Command::new(program);
                command.args(["run", "steam", url]);
                command
            }
        }
    }

    fn label(&self) -> &'static str {
        match self {
            StoreSteamLauncher::Native(_) => "steam",
            StoreSteamLauncher::Flatpak(_) => "flatpak run com.valvesoftware.Steam",
            StoreSteamLauncher::Snap(_) => "snap run steam",
        }
    }
}

impl SteamLauncher for StoreSteamLauncher {
    fn start(&self, url: &str) -> std::io::Result<()> {
        self.command(url).spawn().map(|_| ())
    }

    fn describe(&self) -> String {
        self.label().to_string()
    }
}

/// `steam` when it is on `PATH`; `flatpak` when only a Flatpak Steam root exists. A machine with
/// neither cannot be asked to start a game, which is an error, never a silent no-op.
fn launcher_in(path: Option<&OsStr>, flatpak_root: bool) -> Option<StoreSteamLauncher> {
    if let Some(steam) = find_executable(path, "steam") {
        return Some(StoreSteamLauncher::Native(steam));
    }
    if flatpak_root {
        if let Some(flatpak) = find_executable(path, "flatpak") {
            return Some(StoreSteamLauncher::Flatpak(flatpak));
        }
    }
    None
}

fn find_executable(path: Option<&OsStr>, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path?).find_map(|dir| executable_in(&dir, name))
}

fn find_native_steam(path: Option<&OsStr>) -> Result<Option<StoreSteamLauncher>, String> {
    let Some(path) = path else { return Ok(None) };
    for program in std::env::split_paths(path).filter_map(|dir| executable_in(&dir, "steam")) {
        let launcher = StoreSteamLauncher::Native(program);
        if launcher.sandbox()?.is_none() {
            return Ok(Some(launcher));
        }
    }
    Ok(None)
}

fn executable_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let candidate = dir.join(name);
    if is_executable(&candidate) {
        return Some(candidate);
    }
    #[cfg(windows)]
    {
        let with_exe = dir.join(format!("{name}.exe"));
        is_executable(&with_exe).then_some(with_exe)
    }
    #[cfg(not(windows))]
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// Run Steam's command through the chosen instance, or untouched when there is none.
///
/// Every decision this makes is written to the wrap log ([`crate::wrap_log`]) and, when it can be
/// attributed, recorded beside the instance: Steam throws a game's standard error away, so a
/// launch that had no mods used to leave no way to find out why.
pub fn wrap(ctx: &Ctx, live: &LivePacks<'_>, command: &[String]) -> Result<WrapOutcome, WrapError> {
    let mut report = WrapReport::start(ctx, command);
    let outcome = wrap_through(ctx, live, command, &mut report);
    report.finish(ctx, &outcome);
    outcome
}

/// The wrapper run itself, reported as it goes.
fn wrap_through(
    ctx: &Ctx,
    live: &LivePacks<'_>,
    command: &[String],
    report: &mut WrapReport,
) -> Result<WrapOutcome, WrapError> {
    let Some(mut program) = command.first().map(PathBuf::from) else {
        return Err(WrapError::NoCommand);
    };
    let args: Vec<String> = command.iter().skip(1).cloned().collect();

    let cwd = std::env::current_dir()?;
    let (instance_id, plain, route, alongside, redirects) =
        match choose_instance(ctx, command, &cwd, report)? {
            WrapperLaunch::Instance {
                instance_id,
                plain,
                route,
                alongside,
                redirects,
            } => (instance_id, plain, route, alongside, redirects),
            WrapperLaunch::PassThrough { reason, .. } => {
                return Ok(run_passthrough(&program, &args, None, reason, report));
            }
        };
    report.answers = Some((route.clone(), alongside, redirects));

    let record = game_instance::get(ctx, &instance_id)?
        .ok_or_else(|| game_instance::InstanceError::NotFound(instance_id.clone()))?;
    let definition = ctx
        .games
        .game(&record.game)
        .ok_or_else(|| WrapError::Definition(record.game.as_str().to_string()))?
        .clone();

    // One live copy of a game at a time. Instances of one game share its save folder and its
    // per-user files, so this run would overwrite the running copy's (or read a half-written one).
    // Keep admission locked until the wrapper's session is visible to another launch or restore.
    let admission = crate::instance_runtime::lock_game_activity(ctx, &definition.id, "wrap")?;
    if let Err(error) =
        game_instance::check_no_other_instance_running(ctx, &instance_id, &definition, alongside)
    {
        report.say(format!(
            "{}: {error}",
            crate::error_code::ErrorCode::InstanceRunning.as_str()
        ));
        return Err(WrapError::Instance(error));
    }

    // Share admission with tool runs and keep the lower layer stable through the whole session.
    let guard = crate::instance_runtime::InstanceGuard::for_mutation(ctx, &instance_id, "wrap")?;

    let manifest = game_instance::get_manifest(ctx, &instance_id)?;
    let (install, app_id) = instance_install(ctx, &manifest)?;
    let recorded = game_instance::recorded_store(&manifest).unwrap_or_else(StoreId::direct);
    let store = game_instance::effective_store(ctx, &manifest.game, &recorded, &install)?;

    if !cfg!(target_os = "linux") {
        return Ok(run_passthrough(
            &program,
            &args,
            None,
            "the Linux game view is only available on Linux",
            report,
        ));
    }

    // A prefix that cannot be found is an error that stops the launch: "no prefix" would resolve
    // the Windows game's per-user files in the Linux home and bind the wrong files.
    let compatdata = std::env::var_os("STEAM_COMPAT_DATA_PATH");
    let resolved = if route == PendingRoute::Steam && app_id.is_none() {
        let roots = steam::roots::active(&ctx.paths)?;
        steam::adapter::app_at(&roots, &install, None)
            .map_err(WrapError::Prefix)?
            .map(|app| (app.location, app.app_id))
    } else {
        None
    };
    let (prefix_install, prefix_app) = match &resolved {
        Some((location, app)) => (location.as_path(), Some(app.as_str())),
        None => (install.as_path(), app_id.as_deref()),
    };
    let prefix = wrapper_prefix(
        &route,
        prefix_install,
        prefix_app,
        compatdata.as_deref(),
        std::env::var_os("WINEPREFIX").as_deref(),
    )?;
    let prefix_lock = prefix
        .as_deref()
        .map(|prefix| lock_proton_prefix(ctx, prefix))
        .transpose()?;
    // A custom compatdata in the launch options is the prefix Proton opens, not the library's.
    // Record which one this run used: the save folder and the per-user file sources core resolves
    // for the instance follow it (`recorded_steam_prefix`).
    if route == PendingRoute::Steam {
        report.prefix = prefix.clone();
    }
    let tool_runner = if route == PendingRoute::Steam {
        prefix.as_deref().zip(prefix_app).and_then(|(prefix, app)| {
            let game = command.iter().map(Path::new).find(|path| {
                path.parent() == Some(install.as_path())
                    && path
                        .to_str()
                        .is_some_and(|arg| is_game_executable_arg(arg, &definition))
            })?;
            crate::wrap_log::ToolRunnerTemplate::from_steam(
                command,
                game,
                prefix,
                app,
                std::env::vars_os().filter_map(|(key, value)| {
                    Some((key.to_str()?.to_owned(), value.to_str()?.to_owned()))
                }),
            )
        })
    } else {
        None
    };
    if let Some((prefix, lock)) = prefix.as_deref().zip(prefix_lock.as_ref()) {
        if let Err(message) = crate::game_tools::dpi::recover_prefix(
            ctx,
            &instance_id,
            prefix,
            tool_runner.as_ref(),
            lock,
        ) {
            report.say(message);
        }
    }
    let mounts = per_user_mounts(ctx, &instance_id, &definition, &store, prefix.as_deref())?;
    if route != PendingRoute::Steam && program.is_relative() {
        let local = cwd.join(&program);
        program = if program
            .parent()
            .is_some_and(|parent| parent.as_os_str().is_empty())
        {
            find_executable(std::env::var_os("PATH").as_deref(), &command[0])
                .map(|path| cwd.join(path))
                .ok_or_else(|| {
                    WrapError::Command(format!("'{}' was not found on PATH", program.display()))
                })?
        } else {
            local
        };
    }
    // Supply the compatdata we found to Proton too, since it uses the variable to open the prefix.
    let environment = if matches!(route, PendingRoute::Shortcut { .. }) {
        prefix.as_deref().and_then(Path::parent).map(|compatdata| {
            let mut vars: Vec<(OsString, OsString)> = std::env::vars_os()
                .filter(|(key, _)| key != "STEAM_COMPAT_DATA_PATH")
                .collect();
            vars.push((
                "STEAM_COMPAT_DATA_PATH".into(),
                compatdata.as_os_str().to_owned(),
            ));
            vars
        })
    } else {
        None
    };

    // Steam's command names the game's own executable, so SKSE would never load under Proton.
    // Decide on the loader with the same rule the Windows launch uses, against the instance's
    // deployed view, and swap only that one argument; the rest of Steam's command stays as it came.
    let facts = crate::game_conditions::InstanceFacts::for_instance(ctx, &instance_id, &definition);
    let roots = LaunchRoots {
        runtime: crate::game_deploy::deployment_dir(ctx, &instance_id)
            .ok()
            .flatten()
            .unwrap_or_else(|| install.clone()),
        install: Some(install.clone()),
        base: Some(install.clone()),
    };
    let substitution = loader_substitution(&definition, &roots, &facts, plain, &args);
    match (&substitution.applied, &substitution.reason) {
        (Some(alternative), _) => {
            report.line(
                "loader",
                format!("'{}': {}", alternative.id, alternative.reason),
            );
            report.say(format!(
                "agora games wrap: Starting through '{}': {}.",
                alternative.id, alternative.reason
            ));
        }
        (None, Some(reason)) => {
            report.line("loader", format!("none: {reason}"));
            report.say(format!(
                "agora games wrap: {reason}. Starting the game's own executable instead."
            ));
        }
        (None, None) => report.line(
            "loader",
            if plain {
                "none: the launch asked for the game's own executable"
            } else {
                "none: the instance's deployment declares no launch alternative"
            },
        ),
    }
    let command_args = substitution.args;

    // Re-enter the launcher's working directory after mounting the view.
    let working_directory = if route == PendingRoute::Steam {
        install.clone()
    } else {
        cwd
    };
    let request = ViewRequest {
        instance_id: instance_id.clone(),
        redirects,
        target: install.clone(),
        command: CommandSpec {
            program: program.clone(),
            args: command_args.clone(),
            environment,
            // Steam starts the command with the game folder as its working directory. Re-enter
            // that path inside the namespace after the overlay is mounted, so a relative read or
            // write goes through the view instead of the folder underneath it.
            working_directory: Some(working_directory),
        },
        per_user_files: mounts,
    };

    // Make the actual Steam prefix visible to a later save operation before publishing the session.
    report.started(ctx)?;
    let session_id =
        crate::session_ledger::record_launch(ctx, &instance_id, &definition, &store, None);
    // With no ledger row, retain admission for the run so another copy cannot miss this session.
    let _admission = if session_id.is_some() {
        drop(admission);
        None
    } else {
        Some(admission)
    };
    let session = WrapSession {
        id: session_id.as_deref(),
        prefix: prefix.as_deref(),
    };
    let started = std::time::Instant::now();
    // The view's own account of the deploy (its plugin warnings) goes through the run's log, so it
    // is where the player can read it rather than on a standard error Steam throws away.
    let outcome =
        linux_view::view_and_run_locked(ctx, &guard, &definition, &request, &mut |line| {
            report.say(line)
        });

    match outcome {
        Ok(ViewOutcome::Ran(run)) => {
            if route == PendingRoute::Steam && run.status.success() {
                save_tool_runner(ctx, &instance_id, tool_runner.as_ref(), report);
            }
            finish_session(
                ctx,
                live,
                &definition,
                session,
                &program,
                run.pid,
                Some(&run.status),
                started.elapsed(),
            );
            Ok(WrapOutcome::Ran {
                instance_id,
                mechanism: run.mechanism.as_str().to_string(),
                exit_code: run.status.code(),
                stepped_down: None,
                restore_error: None,
            })
        }
        Ok(ViewOutcome::SteppedDown(step)) => {
            // The existing swap journal independently derives the Steam store prefix at
            // restore time. Only use it when it can recover this launch's destinations.
            if route != PendingRoute::Steam
                && definition.user_files.iter().any(|mapping| {
                    mapping.strategy == UserFileStrategy::JournaledSwap
                        && mapping.applies_to_store(&store)
                })
            {
                finish_session(
                    ctx,
                    live,
                    &definition,
                    session,
                    &program,
                    0,
                    None,
                    started.elapsed(),
                );
                return Err(WrapError::View(crate::linux_view::ViewError::Setup(format!(
                    "{}. This launch needs the Linux view to isolate per-user files in its Wine or Proton prefix",
                    step.reason
                ))));
            }
            report.say(format!(
                "The Linux game view could not mount over the game folder ({}). Running from {} instead; writes go into that deployment.",
                step.reason,
                step.next.plain_name()
            ));
            let outcome = run_step_down(
                ctx,
                live,
                &guard,
                &definition,
                &store,
                &request,
                step.next,
                &step.reason,
                session,
                started,
                report,
            )?;
            if route == PendingRoute::Steam && outcome.exit_code() == 0 {
                save_tool_runner(ctx, &instance_id, tool_runner.as_ref(), report);
            }
            Ok(outcome)
        }
        Err(crate::linux_view::ViewError::Deploy(
            crate::game_deploy::DeployError::UnpinnedInstance(_),
        )) => {
            let outcome = run_passthrough(
                &program,
                &args,
                request.command.environment.as_deref(),
                UNPINNED_PASSTHROUGH,
                report,
            );
            finish_session(
                ctx,
                live,
                &definition,
                session,
                &program,
                0,
                None,
                started.elapsed(),
            );
            Ok(outcome)
        }
        Err(error) => {
            finish_session(
                ctx,
                live,
                &definition,
                session,
                &program,
                0,
                None,
                started.elapsed(),
            );
            Err(WrapError::View(error))
        }
    }
}

fn save_tool_runner(
    ctx: &Ctx,
    instance_id: &str,
    runner: Option<&crate::wrap_log::ToolRunnerTemplate>,
    report: &mut WrapReport,
) {
    let saved = crate::game_tools::dpi::has_journal(ctx, instance_id).and_then(|pending| {
        if pending {
            return Ok(());
        }
        crate::wrap_log::write_tool_runner(ctx, instance_id, runner)
    });
    if let Err(error) = saved {
        report.say(format!(
            "Could not update this game's Proton command for tools: {error}"
        ));
    }
}

pub(crate) fn lock_proton_prefix(
    ctx: &Ctx,
    prefix: &Path,
) -> Result<crate::lock_manager::LockGuard, WrapError> {
    let canonical = std::fs::canonicalize(prefix)?;
    Ok(ctx
        .lock_manager
        .acquire(LockResource::ProtonPrefix(canonical), "use Wine prefix")?)
}

/// Record which instance is an instance's game's default, so the wrapper can pick it when Steam
/// starts the game without a pending launch.
pub fn set_default_instance(ctx: &Ctx, instance_id: &str) -> Result<(), WrapError> {
    let record = game_instance::get(ctx, instance_id)?
        .ok_or_else(|| game_instance::InstanceError::NotFound(instance_id.to_string()))?;
    let conn = ctx
        .db()
        .map_err(|error| WrapError::Settings(error.to_string()))?;
    crate::db::set_setting(
        &conn,
        &default_key(&record.game),
        &serde_json::Value::String(instance_id.to_string()),
    )
    .map_err(|error| WrapError::Settings(error.to_string()))?;
    Ok(())
}

/// The instance the wrapper plays for a game when Steam starts it directly.
pub fn default_instance(ctx: &Ctx, game: &GameId) -> Option<String> {
    let conn = ctx.db().ok()?;
    let value = crate::db::get_setting(&conn, &default_key(game))
        .ok()
        .flatten()?;
    value.as_str().map(str::to_string)
}

fn default_key(game: &GameId) -> String {
    format!("game_instance_default.{}", game.as_str())
}

/// The fresh pending launch, removed as it is read. Expired records are dropped too.
pub fn take_pending(ctx: &Ctx) -> Option<PendingLaunch> {
    let _lock = pending_lock(ctx).ok()?;
    let pending = read_pending(ctx).ok().flatten()?;
    remove_pending(ctx).ok()?;
    Some(pending)
}

fn pending_lock(ctx: &Ctx) -> Result<crate::lock_manager::LockGuard, WrapError> {
    Ok(ctx
        .lock_manager
        .acquire(LockResource::PendingGameLaunch, "Linux launch hand-off")?)
}

fn read_pending(ctx: &Ctx) -> Result<Option<PendingLaunch>, WrapError> {
    let text = match std::fs::read_to_string(ctx.paths.pending_launch_path()) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let pending: PendingLaunch = serde_json::from_str(&text)?;
    let age = now_ms(ctx).saturating_sub(pending.created_unix_ms);
    if age < 0 || age > PENDING_WINDOW.as_millis() as i64 {
        remove_pending(ctx)?;
        return Ok(None);
    }
    Ok(Some(pending))
}

/// Write a pending launch, replacing any older one.
pub fn write_pending(ctx: &Ctx, pending: &PendingLaunch) -> Result<(), WrapError> {
    let _lock = pending_lock(ctx)?;
    write_pending_locked(ctx, pending)
}

fn write_pending_locked(ctx: &Ctx, pending: &PendingLaunch) -> Result<(), WrapError> {
    let path = ctx.paths.pending_launch_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| WrapError::Settings(error.to_string()))?;
    }
    let bytes = serde_json::to_vec_pretty(pending)
        .map_err(|error| WrapError::Settings(error.to_string()))?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|error| WrapError::Settings(error.to_string()))?;
    std::fs::rename(&tmp, &path).map_err(|error| WrapError::Settings(error.to_string()))?;
    Ok(())
}

fn remove_pending(ctx: &Ctx) -> Result<(), WrapError> {
    match std::fs::remove_file(ctx.paths.pending_launch_path()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn now_ms(ctx: &Ctx) -> i64 {
    ctx.clock
        .now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, PartialEq, Eq)]
enum WrapperLaunch {
    Instance {
        instance_id: String,
        plain: bool,
        route: PendingRoute,
        /// The player's answer, when a pending launch carries one. The wrapper refuses a second
        /// copy of a game the same way the launch does, so it must hear the same answer.
        alongside: bool,
        redirects: crate::game_deploy::RedirectedFolders,
    },
    PassThrough {
        reason: &'static str,
        /// The game the command belongs to, when Agora could tell. A run that finds exactly one
        /// instance of it can still be recorded there, even though it did not play it.
        game: Option<GameId>,
    },
}

impl From<PendingLaunch> for WrapperLaunch {
    fn from(pending: PendingLaunch) -> Self {
        if pending.without_mods {
            Self::PassThrough {
                reason: "the player chose --without-mods",
                game: GameId::new(&pending.game).ok(),
            }
        } else {
            Self::Instance {
                instance_id: pending.instance_id,
                plain: pending.plain,
                route: pending.route,
                alongside: pending.alongside,
                redirects: if pending.skip_redirected {
                    crate::game_deploy::RedirectedFolders::Skip
                } else {
                    crate::game_deploy::RedirectedFolders::Refuse
                },
            }
        }
    }
}

/// The pending launch's choice, or the default instance for the game the command belongs to.
fn choose_instance(
    ctx: &Ctx,
    command: &[String],
    cwd: &Path,
    report: &mut WrapReport,
) -> Result<WrapperLaunch, WrapError> {
    let app_id = std::env::var("SteamAppId").ok();
    let lock = pending_lock(ctx)?;
    let pending = read_pending(ctx)?;
    if let Some(pending) = pending
        .as_ref()
        .filter(|pending| pending.route != PendingRoute::Steam)
    {
        let manifest = game_instance::get_manifest(ctx, &pending.instance_id)?;
        let (install, _) = instance_install(ctx, &manifest)?;
        let executables = install_executables(ctx, &manifest.game, &install)?;
        // A Wine/Proton command can name the game in an argument, with spaces in the path.
        // Require an exact declared executable before claiming the hand-off. A wrapper for
        // another game must leave it armed for the one the player selected.
        let shortcut_matches = match &pending.route {
            PendingRoute::Shortcut { app_id, .. } => std::env::var("SteamGameId")
                .ok()
                .filter(|id| !id.is_empty() && id != "0")
                .is_none_or(|id| id.parse::<u64>() == Ok(steam::shortcuts::game_id(*app_id))),
            _ => true,
        };
        let matches = shortcut_matches
            && manifest.game.as_str() == pending.game
            && command.iter().any(|word| {
                let candidate = cwd.join(steam::shortcuts::unquoted_path(word));
                executables
                    .iter()
                    .any(|exe| steam::shortcuts::same_executable(&candidate, exe))
            });
        if matches {
            remove_pending(ctx)?;
            report.chosen_because(
                &pending.instance_id,
                &pending.route,
                format!(
                    "a pending launch from {}s ago",
                    pending_age_seconds(ctx, pending.created_unix_ms)
                ),
            );
            return Ok(pending.clone().into());
        }
    }

    let program = Path::new(&command[0]);
    let identified = identify_game(ctx, program, app_id.as_deref());
    if let Some(pending) = pending.filter(|pending| pending.route == PendingRoute::Steam) {
        remove_pending(ctx)?;
        if let Some(game) = identified
            .as_ref()
            .filter(|game| game.as_str() != pending.game)
        {
            report.say(format!(
                "The pending launch names '{}', but Steam is starting '{}'; using the default instance instead.",
                pending.game,
                game.as_str()
            ));
        } else {
            report.chosen_because(
                &pending.instance_id,
                &pending.route,
                format!(
                    "a pending launch from {}s ago",
                    pending_age_seconds(ctx, pending.created_unix_ms)
                ),
            );
            return Ok(pending.into());
        }
    }
    drop(lock);

    if let Some(id) = identified
        .as_ref()
        .and_then(|game| default_instance(ctx, game))
    {
        let manifest = game_instance::get_manifest(ctx, &id)?;
        let (install, app_id) = instance_install(ctx, &manifest)?;
        if app_id.is_some()
            || steam::adapter::app_at(&steam::roots::active(&ctx.paths)?, &install, None)
                .map_err(WrapError::Prefix)?
                .is_some()
        {
            report.chosen_because(&id, &PendingRoute::Steam, "this game's default instance");
            return Ok(WrapperLaunch::Instance {
                instance_id: id,
                plain: false,
                route: PendingRoute::Steam,
                // Steam started the game with no pending launch, so nobody was asked.
                alongside: false,
                redirects: crate::game_deploy::RedirectedFolders::Refuse,
            });
        }
        report.instance_none(
            &format!("'{id}' is this game's default, but Steam does not list the game"),
            identified.as_ref(),
        );
        return Ok(WrapperLaunch::PassThrough {
            reason: "no pending launch and no default instance for this game",
            game: identified,
        });
    }
    report.instance_none(
        "no pending launch and no default instance for this game",
        identified.as_ref(),
    );
    Ok(WrapperLaunch::PassThrough {
        reason: "no pending launch and no default instance for this game",
        game: identified,
    })
}

/// How old a pending launch was when the wrapper read it, in whole seconds.
fn pending_age_seconds(ctx: &Ctx, created_unix_ms: i64) -> i64 {
    (now_ms(ctx) - created_unix_ms).max(0) / 1000
}

/// A Wine prefix Agora may use: an absolute host path that is a folder now. One validator for the
/// prefix this run opens and for the prefix a later run reads back from the record.
fn checked_prefix(path: PathBuf) -> Result<PathBuf, String> {
    if absolute_host_path(&path).is_some() && path.is_dir() {
        Ok(path)
    } else {
        Err(format!(
            "'{}' is not an existing absolute Wine prefix folder",
            path.display()
        ))
    }
}

/// The prefix the instance's last Steam-route wrap ran in, when Steam passed a custom
/// `STEAM_COMPAT_DATA_PATH`.
///
/// Proton opens the prefix the variable names, not the library's `compatdata/<appid>`, so the
/// game's saves and per-user files are in that one. `Ok(None)` means the last run used the
/// library's prefix (or no run is recorded). A recorded prefix that cannot be used now is an
/// error: guessing the library's would point Agora at another prefix's files.
pub(crate) fn recorded_steam_prefix(
    ctx: &Ctx,
    instance_id: &str,
) -> Result<Option<PathBuf>, String> {
    let path = crate::wrap_log::last_launch_path(ctx, instance_id).map_err(|e| e.to_string())?;
    recorded_steam_prefix_at(&path)
}

/// [`recorded_steam_prefix`] for the record's own path, so the decision is testable without a data
/// root.
pub(crate) fn recorded_steam_prefix_at(record: &Path) -> Result<Option<PathBuf>, String> {
    let Some(recorded) = crate::wrap_log::read_last_launch_at(record)? else {
        return Ok(None);
    };
    let Some(prefix) = recorded.steam_prefix else {
        return Ok(None);
    };
    checked_prefix(prefix.clone()).map(Some).map_err(|reason| {
        format!(
            "the last Steam launch of this instance ran in the prefix {} ({reason}), so the files \
             it uses cannot be found. Launch the game from Steam again to record the prefix it \
             uses now.",
            prefix.display()
        )
    })
}

fn wrapper_prefix(
    route: &PendingRoute,
    install: &Path,
    steam_app: Option<&str>,
    compatdata: Option<&OsStr>,
    wine: Option<&OsStr>,
) -> Result<Option<PathBuf>, WrapError> {
    let checked = checked_prefix;

    let result = match route {
        PendingRoute::Steam => {
            if let Some(compatdata) = compatdata {
                return checked(Path::new(compatdata).join("pfx"))
                    .map(Some)
                    .map_err(|reason| {
                        WrapError::Prefix(format!("STEAM_COMPAT_DATA_PATH: {reason}"))
                    });
            }
            let app =
                steam_app.ok_or_else(|| WrapError::Prefix("missing Steam store app id".into()))?;
            return steam::proton_prefix_checked(install, app).map_err(WrapError::Prefix);
        }
        PendingRoute::Shortcut { app_id, steam_root } => {
            let expected = steam_root
                .join("steamapps/compatdata")
                .join(app_id.to_string());
            let selected = compatdata
                .map(Path::new)
                .and_then(absolute_host_path)
                .filter(|path| {
                    agora_game_api::compare_folder(path, &expected)
                        == agora_game_api::PathRelation::Same
                })
                .unwrap_or(&expected);
            checked(selected.join("pfx"))
                .map_err(|reason| format!("Steam shortcut {app_id}: {reason}"))
        }
        PendingRoute::Launcher => {
            let compat = compatdata
                .filter(|path| !path.is_empty())
                .map(|path| checked(Path::new(path).join("pfx")));
            if let Some(Ok(prefix)) = compat {
                Ok(prefix)
            } else {
                let wine = wine
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| "unset or empty".to_string())
                    .and_then(|path| checked(PathBuf::from(path)));
                wine.map_err(|reason| {
                    format!(
                        "WINEPREFIX: {reason}; STEAM_COMPAT_DATA_PATH: {}",
                        compat
                            .and_then(Result::err)
                            .unwrap_or_else(|| "unset or empty".to_string())
                    )
                })
            }
        }
    };
    result.map(Some).map_err(WrapError::Prefix)
}

/// Which game a Steam command belongs to: its app id names one in the registry, else the install
/// folder that holds the command does.
fn identify_game(ctx: &Ctx, program: &Path, app_id: Option<&str>) -> Option<GameId> {
    let steam = StoreId::steam();
    if let Some(app_id) = app_id {
        if let Some(game) = ctx.games.game_for_store_product(&steam, app_id) {
            return Some(game.clone());
        }
    }
    let report = crate::game_discovery::discover_with_folders(&ctx.paths);
    let program = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
    let install = report.installs.iter().find(|install| {
        let location =
            std::fs::canonicalize(&install.location).unwrap_or_else(|_| install.location.clone());
        program.starts_with(&location)
    });
    if let Some(install) = install {
        if let Some(game) = ctx
            .games
            .game_for_store_product(&install.store, &install.product)
        {
            return Some(game.clone());
        }
    }
    let folder = program.parent()?;
    ctx.games.game_for_folder(folder)
}

/// The stock install folder and its store app id, when it is a Steam store install.
pub(crate) fn instance_install(
    ctx: &Ctx,
    manifest: &game_instance::GameInstanceManifest,
) -> Result<(PathBuf, Option<String>), WrapError> {
    let not_found = || WrapError::InstallNotFound(manifest.instance_id.clone());
    let steam_app = |store: &str, product: Option<&str>| {
        if store != "steam" {
            return Ok(None);
        }
        product
            .filter(|id| {
                id.bytes().all(|byte| byte.is_ascii_digit())
                    && id.parse::<u32>().is_ok_and(|id| id != 0)
            })
            .map(|id| Some(id.to_owned()))
            .ok_or_else(not_found)
    };
    match &manifest.base {
        BaseReference::Pinned { id, .. } => {
            let text = std::fs::read_to_string(ctx.paths.base_manifest_path(id))?;
            let base: crate::game_base::BaseManifest = serde_json::from_str(&text)?;
            let (store, _) = base
                .source_install
                .as_str()
                .split_once(':')
                .ok_or_else(not_found)?;
            let app_id = steam_app(store, base.source_product.as_deref())?;
            Ok((base.source_location, app_id))
        }
        BaseReference::Unpinned { install, .. } => {
            let (store, product) = install.as_str().split_once(':').ok_or_else(not_found)?;
            let report = crate::game_discovery::discover_with_folders(&ctx.paths);
            let found = report
                .install_for_id(&ctx.paths, install)
                .ok_or_else(not_found)?;
            Ok((found.location, steam_app(store, Some(product))?))
        }
    }
}

pub(crate) fn per_user_mounts(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    store: &StoreId,
    prefix: Option<&Path>,
) -> Result<Vec<PerUserMount>, WrapError> {
    let instance_dir = ctx.paths.instance_dir(instance_id)?;
    let mut mounts = Vec::new();
    for mapping in &definition.user_files {
        if mapping.strategy != UserFileStrategy::JournaledSwap || !mapping.applies_to_store(store) {
            continue;
        }
        let real = crate::game_user_files::resolve_user_file_source_in(prefix, &mapping.source)?;
        let instance_copy = instance_dir.join(mapping.instance_path.as_str());
        // A bind mount needs a file at both ends, but the real prefix is the player's and is
        // never written by the wrapper: no empty placeholder, no first-run blanking. A file the
        // player does not have is not bound at all, so the game creates it itself, as it would
        // without Agora.
        match std::fs::metadata(&real) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(WrapError::PerUserFile {
                    path: real,
                    reason: "it is not a regular file".to_string(),
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(WrapError::PerUserFile {
                    path: real,
                    reason: error.to_string(),
                })
            }
        }
        // The instance's first launch keeps the player's settings, as Windows does: with no copy
        // of its own the instance starts from the player's file.
        if !instance_copy.is_file() {
            if instance_copy.exists() {
                return Err(WrapError::PerUserFile {
                    path: instance_copy,
                    reason: "it is not a regular file".to_string(),
                });
            }
            seed_instance_copy(&real, &instance_copy)?;
        }
        mounts.push(PerUserMount {
            real_path: real,
            instance_copy,
        });
    }
    Ok(mounts)
}

/// Copy the player's file into the instance folder, through a temporary name, so a first Linux
/// launch reads their settings and an interrupted copy never becomes the instance's copy.
fn seed_instance_copy(real: &Path, instance_copy: &Path) -> Result<(), WrapError> {
    let parent = instance_copy
        .parent()
        .ok_or_else(|| WrapError::PerUserFile {
            path: instance_copy.to_path_buf(),
            reason: "it has no parent folder".to_string(),
        })?;
    std::fs::create_dir_all(parent).map_err(|error| WrapError::PerUserFile {
        path: parent.to_path_buf(),
        reason: error.to_string(),
    })?;
    let temporary = instance_copy.with_file_name(format!(
        ".agora-seed-{}-{}",
        std::process::id(),
        instance_copy
            .file_name()
            .map(|name| name.to_string_lossy().replace(['/', '\\'], "_"))
            .unwrap_or_default()
    ));
    std::fs::copy(real, &temporary).map_err(|error| WrapError::PerUserFile {
        path: real.to_path_buf(),
        reason: error.to_string(),
    })?;
    std::fs::rename(&temporary, instance_copy).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        WrapError::PerUserFile {
            path: instance_copy.to_path_buf(),
            reason: error.to_string(),
        }
    })?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_step_down(
    ctx: &Ctx,
    live: &LivePacks<'_>,
    guard: &crate::instance_runtime::InstanceGuard,
    definition: &GameDefinition,
    store: &StoreId,
    request: &ViewRequest,
    mode: DeployMode,
    reason: &str,
    session: WrapSession<'_>,
    started: std::time::Instant,
    report: &mut WrapReport,
) -> Result<WrapOutcome, WrapError> {
    let instance_id = guard.instance_id();
    let install = &request.target;
    let program = &request.command.program;
    // Steam's Stop sends SIGTERM. Install the handler before the swap, so a stop at any point
    // after the player's files change still puts them back before this process exits.
    let _stop = install_step_down_stop();

    // The wrapper opened its own session before deploying; `wrap` already refused while
    // another session was live, and the instance lock is still taken here.
    let outcome = crate::game_deploy::deploy_checked_locked::<WrapError>(
        ctx,
        guard,
        definition,
        mode,
        request.redirects,
        |_, _| Ok(()),
    );
    let (outcome, _) = match outcome? {
        Ok(deployed) => deployed,
        Err(error) => {
            finish_session(
                ctx,
                live,
                definition,
                session,
                program,
                0,
                None,
                started.elapsed(),
            );
            return Err(error.into());
        }
    };
    report_plugin_warnings(&outcome, Some(report));
    let farm = crate::game_deploy::deployment_dir(ctx, instance_id)?.ok_or_else(|| {
        crate::game_deploy::DeployError::Other(format!(
            "the deployment for '{instance_id}' was not built"
        ))
    })?;
    let swapped = crate::game_user_files::swap_in(ctx, instance_id, definition, store, &farm);
    let launch_id = match swapped {
        Ok(swapped) => swapped.launch_id,
        Err(error) => {
            // Nothing ran, so the session that was opened must not stay open as if it had.
            finish_session(
                ctx,
                live,
                definition,
                session,
                program,
                0,
                None,
                started.elapsed(),
            );
            return Err(WrapError::UserFiles(error));
        }
    };

    // A stop that arrived during the deploy or the swap must still put the player's files back.
    if step_down_stop_requested() {
        let restore_error = end_step_down(
            ctx, live, definition, store, session, program, &launch_id, None, started,
        );
        return Ok(WrapOutcome::Ran {
            instance_id: instance_id.to_string(),
            mechanism: mode.plain_name().to_string(),
            exit_code: Some(STOP_EXIT_CODE),
            stepped_down: Some(reason.to_string()),
            restore_error,
        });
    }

    let mode_program = remap(program, install, &farm);
    let mode_args: Vec<String> = request
        .command
        .args
        .iter()
        .map(|arg| remap_arg(arg, install, &farm))
        .collect();
    let working_directory = request
        .command
        .working_directory
        .as_deref()
        .map_or_else(|| farm.clone(), |cwd| remap(cwd, install, &farm));
    let mut command = Command::new(&mode_program);
    command.args(&mode_args).current_dir(working_directory);
    if let Some(environment) = &request.command.environment {
        command
            .env_clear()
            .envs(environment.iter().map(|(key, value)| (key, value)));
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            end_step_down(
                ctx, live, definition, store, session, program, &launch_id, None, started,
            );
            return Err(WrapError::Command(error.to_string()));
        }
    };
    set_step_down_child(Some(child.id()));
    let wait = child.wait();
    set_step_down_child(None);
    let status = match wait {
        Ok(status) => status,
        Err(error) => {
            end_step_down(
                ctx, live, definition, store, session, program, &launch_id, None, started,
            );
            return Err(WrapError::Command(error.to_string()));
        }
    };
    if step_down_stop_requested() {
        // The player asked for this; the session ledger says a stop ended it.
        crate::session_ledger::record_stop(ctx, instance_id);
    }
    let restore_error = end_step_down(
        ctx,
        live,
        definition,
        store,
        session,
        program,
        &launch_id,
        Some(&status),
        started,
    );
    Ok(WrapOutcome::Ran {
        instance_id: instance_id.to_string(),
        mechanism: mode.plain_name().to_string(),
        exit_code: status.code(),
        stepped_down: Some(reason.to_string()),
        restore_error,
    })
}

/// The exit code a wrapper yields when Steam's Stop asked it to end: 128 + SIGTERM.
const STOP_EXIT_CODE: i32 = 143;

#[cfg(test)]
#[test]
fn external_wrapper_prefix_uses_the_pending_route() {
    let tmp = tempfile::tempdir().unwrap();
    let steam_root = tmp.path().join("Steam");
    let fallback = steam_root.join("steamapps/compatdata/2309737967/pfx");
    let compatdata = tmp.path().join("custom-compatdata");
    let wine = tmp.path().join("wine");
    for prefix in [&fallback, &compatdata.join("pfx"), &wine] {
        std::fs::create_dir_all(prefix).unwrap();
    }
    let shortcut = PendingRoute::Shortcut {
        app_id: 2309737967,
        steam_root,
    };
    let install = tmp.path().join("game");
    assert_eq!(
        wrapper_prefix(
            &shortcut,
            &install,
            None,
            Some(compatdata.as_os_str()),
            None
        )
        .unwrap(),
        Some(fallback.clone())
    );
    assert_eq!(
        wrapper_prefix(&shortcut, &install, None, None, None).unwrap(),
        Some(fallback.clone())
    );
    std::fs::remove_dir(&fallback).unwrap();
    assert!(wrapper_prefix(
        &shortcut,
        &install,
        None,
        Some(compatdata.as_os_str()),
        None
    )
    .is_err());
    assert_eq!(
        wrapper_prefix(
            &PendingRoute::Launcher,
            &install,
            None,
            None,
            Some(wine.as_os_str())
        )
        .unwrap(),
        Some(wine)
    );
    assert_eq!(
        wrapper_prefix(
            &PendingRoute::Launcher,
            &install,
            None,
            Some(compatdata.as_os_str()),
            None
        )
        .unwrap(),
        Some(compatdata.join("pfx"))
    );
    let missing = wrapper_prefix(&PendingRoute::Launcher, &install, None, None, None)
        .unwrap_err()
        .to_string();
    assert!(missing.contains("WINEPREFIX") && missing.contains("STEAM_COMPAT_DATA_PATH"));
}

#[cfg(test)]
#[test]
fn save_review_steam_wrapper_honors_custom_compatdata() {
    let tmp = tempfile::tempdir().unwrap();
    let install = tmp.path().join("steamapps/common/Game");
    let default = tmp.path().join("steamapps/compatdata/4242/pfx");
    let custom = tmp.path().join("custom-compatdata/pfx");
    for path in [&default, &custom] {
        std::fs::create_dir_all(path).unwrap();
    }
    let select = |compatdata: Option<&OsStr>| {
        wrapper_prefix(
            &PendingRoute::Steam,
            &install,
            Some("4242"),
            compatdata,
            None,
        )
    };
    assert_eq!(
        select(Some(custom.parent().unwrap().as_os_str())).unwrap(),
        Some(custom)
    );
    assert_eq!(select(None).unwrap(), Some(default));
    for invalid in [
        OsStr::new(""),
        OsStr::new("relative"),
        tmp.path().join("missing").as_os_str(),
    ] {
        let error = select(Some(invalid)).unwrap_err();
        assert!(
            error.to_string().contains("STEAM_COMPAT_DATA_PATH"),
            "{error}"
        );
    }
}

/// Both records a run writes carry the prefix it used, so a launch Steam stops mid-run still leaves
/// the right one behind.
#[test]
fn save_review_a_run_records_the_prefix_it_opened_at_start_and_at_the_end() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = crate::ctx::CoreContext::for_testing(tmp.path().join("data"));
    crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let prefix = tmp.path().join("custom-compatdata/pfx");
    std::fs::create_dir_all(&prefix).unwrap();

    let mut report = WrapReport::start(&ctx, &["SkyrimSE.exe".to_string()]);
    report.chosen_because("recorded", &PendingRoute::Steam, "a pending launch");
    report.prefix = Some(prefix.clone());
    report.started(&ctx).unwrap();
    assert_eq!(
        crate::wrap_log::read_last_launch(&ctx, "recorded")
            .expect("the started run is recorded")
            .steam_prefix,
        Some(prefix.clone()),
        "a run Steam stops mid-way must still leave the prefix it opened"
    );

    report.finish(
        &ctx,
        &Ok(WrapOutcome::PassedThrough {
            reason: UNPINNED_PASSTHROUGH.to_string(),
            exit_code: Some(0),
        }),
    );
    assert_eq!(
        crate::wrap_log::read_last_launch(&ctx, "recorded")
            .expect("the ended run is recorded")
            .steam_prefix,
        Some(prefix.clone())
    );

    let mut retry = WrapReport::start(&ctx, &["SkyrimSE.exe".to_string()]);
    retry.chosen_because("recorded", &PendingRoute::Steam, "a pending launch");
    retry.prefix = Some(tmp.path().join("other-compatdata/pfx"));
    retry.started(&ctx).unwrap();
    retry.finish(
        &ctx,
        &Err(WrapError::Command("the game could not start".into())),
    );
    assert_eq!(
        crate::wrap_log::read_last_launch(&ctx, "recorded")
            .unwrap()
            .steam_prefix,
        Some(prefix.clone()),
    );

    let path = crate::wrap_log::last_launch_path(&ctx, "recorded").unwrap();
    std::fs::write(path, b"damaged record").unwrap();
    let mut repair = WrapReport::start(&ctx, &["SkyrimSE.exe".to_string()]);
    repair.chosen_because("recorded", &PendingRoute::Steam, "a pending launch");
    repair.prefix = Some(prefix.clone());
    repair.started(&ctx).unwrap();
    assert_eq!(
        recorded_steam_prefix(&ctx, "recorded").unwrap(),
        Some(prefix)
    );
}

/// The prefix a run recorded is the one a later save backup or restore must use: a recorded prefix
/// that no longer exists is an error naming it, never a quiet fall back to the library's.
#[test]
fn save_review_a_recorded_steam_prefix_is_used_and_a_vanished_one_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let record = tmp.path().join("last-wrap.json");
    let custom = tmp.path().join("custom-compatdata/pfx");
    std::fs::create_dir_all(&custom).unwrap();
    let write = |prefix: Option<PathBuf>| {
        let launch = crate::wrap_log::LastLaunch {
            at: "2026-12-07T01:00:00Z".into(),
            started_only: false,
            mods_applied: true,
            mechanism: "untouched".into(),
            note: None,
            entry: String::new(),
            steam_prefix: prefix,
            retry: None,
        };
        std::fs::write(&record, serde_json::to_vec(&launch).unwrap()).unwrap();
    };

    // No record at all: the library's prefix, as before.
    assert_eq!(recorded_steam_prefix_at(&record).unwrap(), None);
    // A run without a custom prefix: the library's, as before.
    write(None);
    assert_eq!(recorded_steam_prefix_at(&record).unwrap(), None);
    // A run that used one: that prefix.
    write(Some(custom.clone()));
    assert_eq!(
        recorded_steam_prefix_at(&record).unwrap(),
        Some(custom.clone())
    );

    // The player removed it since: refuse and name it, never use the library's instead.
    std::fs::remove_dir_all(tmp.path().join("custom-compatdata")).unwrap();
    let error = recorded_steam_prefix_at(&record).unwrap_err();
    assert!(error.contains(&custom.display().to_string()), "{error}");
    assert!(
        error.contains("Launch the game from Steam again"),
        "{error}"
    );
}

/// Put the player's per-user files back after a step-down, report a failure instead of
/// discarding it, and record the session's end. Returns the failure, if any.
#[allow(clippy::too_many_arguments)]
fn end_step_down(
    ctx: &Ctx,
    live: &LivePacks<'_>,
    definition: &GameDefinition,
    store: &StoreId,
    session: WrapSession<'_>,
    program: &Path,
    launch_id: &str,
    status: Option<&ExitStatus>,
    started: std::time::Instant,
) -> Option<String> {
    // This launch swapped the files in itself, so it may give up its own start before putting
    // them back; a restore from another caller would refuse while it is starting.
    let _ = crate::game_user_files::finish_starting_launch(ctx, &definition.id, store, launch_id);
    let restore_error = match crate::game_instance::end_session(ctx, definition, store) {
        Ok(_) => None,
        Err(error) => {
            let reason = error.to_string();
            eprintln!(
                "agora games wrap: {}",
                crate::game_user_files::restore_failure_message(
                    &reason,
                    definition.id.as_str(),
                    store.as_str()
                )
            );
            Some(reason)
        }
    };
    finish_session(
        ctx,
        live,
        definition,
        session,
        program,
        0,
        status,
        started.elapsed(),
    );
    restore_error
}

#[cfg(target_os = "linux")]
static STEP_DOWN_CHILD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(target_os = "linux")]
static STEP_DOWN_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Installs a SIGTERM handler for the step-down command's lifetime and restores the old one.
#[cfg(target_os = "linux")]
struct StepDownStop {
    previous: nix::sys::signal::SigAction,
}

#[cfg(target_os = "linux")]
extern "C" fn on_step_down_signal(_signal: i32) {
    use std::sync::atomic::Ordering;
    let child = STEP_DOWN_CHILD.load(Ordering::SeqCst);
    if child > 0 {
        // Forward to the command only. Its own group is left alone, so a wineserver that
        // belongs to the prefix and is shared with another launch is never signalled.
        unsafe { nix::libc::kill(child, nix::libc::SIGTERM) };
    }
    STEP_DOWN_STOP.store(true, Ordering::SeqCst);
}

#[cfg(target_os = "linux")]
fn install_step_down_stop() -> StepDownStop {
    use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};
    use std::sync::atomic::Ordering;
    STEP_DOWN_CHILD.store(0, Ordering::SeqCst);
    STEP_DOWN_STOP.store(false, Ordering::SeqCst);
    let action = SigAction::new(
        SigHandler::Handler(on_step_down_signal),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    let previous = unsafe { sigaction(Signal::SIGTERM, &action) }
        .unwrap_or_else(|_| SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty()));
    StepDownStop { previous }
}

#[cfg(target_os = "linux")]
impl Drop for StepDownStop {
    fn drop(&mut self) {
        let _ = unsafe {
            nix::sys::signal::sigaction(nix::sys::signal::Signal::SIGTERM, &self.previous)
        };
    }
}

#[cfg(target_os = "linux")]
fn set_step_down_child(pid: Option<u32>) {
    use std::sync::atomic::Ordering;
    STEP_DOWN_CHILD.store(pid.map(|pid| pid as i32).unwrap_or(0), Ordering::SeqCst);
}

#[cfg(target_os = "linux")]
fn step_down_stop_requested() -> bool {
    STEP_DOWN_STOP.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(target_os = "linux"))]
struct StepDownStop;

#[cfg(not(target_os = "linux"))]
fn install_step_down_stop() -> StepDownStop {
    StepDownStop
}

#[cfg(not(target_os = "linux"))]
fn set_step_down_child(_pid: Option<u32>) {}

#[cfg(not(target_os = "linux"))]
fn step_down_stop_requested() -> bool {
    false
}

fn remap(path: &Path, install: &Path, farm: &Path) -> PathBuf {
    match path.strip_prefix(install) {
        Ok(relative) => farm.join(relative),
        Err(_) => path.to_path_buf(),
    }
}

fn remap_arg(arg: &str, install: &Path, farm: &Path) -> String {
    let path = Path::new(arg);
    if absolute_host_path(path).is_some() && path.starts_with(install) {
        remap(path, install, farm).to_string_lossy().to_string()
    } else {
        arg.to_string()
    }
}

pub(crate) fn report_plugin_warnings(
    outcome: &crate::game_deploy::DeployOutcome,
    report: Option<&mut WrapReport>,
) {
    match report {
        Some(report) => narrate_plugin_warnings(outcome, &mut |line| report.say(line)),
        None => narrate_plugin_warnings(outcome, &mut |line| eprintln!("{line}")),
    }
}

/// One deploy's plugin warnings and skipped paths, said through `narrate`.
///
/// The wrapper hands the view a sink for this ([`crate::linux_view::Narration`]), so a warning the
/// mounted view hit is in the run's log entry exactly as it is on the step-down path, instead of
/// reaching only a standard error Steam throws away.
pub(crate) fn narrate_plugin_warnings(
    outcome: &crate::game_deploy::DeployOutcome,
    narrate: &mut dyn FnMut(&str),
) {
    if let Some(sync) = outcome.plugins() {
        for warning in &sync.warnings {
            narrate(&format!("Warning: {warning}"));
        }
    }
    if let crate::game_deploy::DeployOutcome::Built {
        harvest: Some(harvest),
        ..
    } = outcome
    {
        for path in &harvest.skipped_redirected {
            narrate(&format!("Skipped '{path}' under a redirected folder."));
        }
    }
}

fn run_passthrough(
    program: &Path,
    args: &[String],
    environment: Option<&[(OsString, OsString)]>,
    reason: &str,
    report: &mut WrapReport,
) -> WrapOutcome {
    report.say(format!(
        "agora games wrap: {reason}. Starting the game untouched, without this instance's mods."
    ));
    let mut command = Command::new(program);
    command.args(args);
    if let Some(environment) = environment {
        command
            .env_clear()
            .envs(environment.iter().map(|(key, value)| (key, value)));
    }
    let status = command.status();
    match status {
        Ok(status) => WrapOutcome::PassedThrough {
            reason: reason.to_string(),
            exit_code: status.code(),
        },
        Err(error) => {
            report.say(format!(
                "agora games wrap: the command '{}' could not be started: {error}",
                program.display()
            ));
            WrapOutcome::PassedThrough {
                reason: reason.to_string(),
                exit_code: None,
            }
        }
    }
}

/// Why a run leaves the launcher's command alone when the instance is not pinned to a base: there is
/// no deployment to show, so the game cannot get the instance's content. Recorded as the note the
/// instance page shows, so the player reads the same reason in the log and on the page.
pub const UNPINNED_PASSTHROUGH: &str =
    "the instance is not pinned to a base, so its content cannot be shown";

/// The note recorded for an instance Steam started with nothing pending, when the game has exactly
/// one instance: it is the only instance the outcome can have come from.
pub const NO_PENDING_SINGLE_INSTANCE: &str =
    "Steam started this game without a pending launch, and it has no default instance";

/// One wrapper run's report: the entry it appends to the wrap log, and the outcome recorded beside
/// the instance it played. Every line the wrapper used to print only to standard error is written
/// here too, and standard error keeps the same text, so a terminal launch reads as it always did.
///
/// The entry is written as the run goes, so a launch Steam stops still leaves what it decided.
pub(crate) struct WrapReport {
    at: String,
    entry: crate::wrap_log::Entry,
    /// The instance this run was for, once one was chosen.
    instance: Option<String>,
    /// The prefix selected for this Steam launch, and the last one to restore if setup fails.
    prefix: Option<PathBuf>,
    previous_prefix: Option<Option<PathBuf>>,
    answers: Option<(PendingRoute, bool, RedirectedFolders)>,
    /// The game the command belonged to, when no instance was chosen.
    game: Option<GameId>,
}

impl WrapReport {
    fn start(ctx: &Ctx, command: &[String]) -> Self {
        let at = crate::wrap_log::timestamp(ctx);
        let mut entry = crate::wrap_log::WrapLog::for_paths(&ctx.paths).start(&at);
        match command.split_first() {
            Some((program, args)) => {
                entry.line(
                    "command",
                    format!(
                        "{}, {} argument(s)",
                        command_program_name(program),
                        args.len()
                    ),
                );
                entry.line("arguments", quoted_arguments(args));
            }
            None => entry.line("command", "none"),
        }
        Self {
            at,
            entry,
            instance: None,
            prefix: None,
            previous_prefix: None,
            answers: None,
            game: None,
        }
    }

    /// Print one sentence on standard error and put it in the log: the same words both places.
    fn say(&mut self, text: impl std::fmt::Display) {
        let text = text.to_string();
        eprintln!("{text}");
        self.entry.say(text);
    }

    /// A fact only the log needs.
    fn line(&mut self, key: &str, value: impl std::fmt::Display) {
        self.entry.line(key, value);
    }

    /// The instance this run plays, how the launcher reached the wrapper, and how the instance was
    /// chosen.
    fn chosen_because(
        &mut self,
        instance_id: &str,
        route: &PendingRoute,
        why: impl std::fmt::Display,
    ) {
        self.instance = Some(instance_id.to_string());
        self.line("instance", format!("'{instance_id}', {why}"));
        self.line("route", route.describe());
    }

    /// No instance was chosen, and this is why. The game is remembered so the outcome can still be
    /// attributed when it has exactly one instance.
    fn instance_none(&mut self, reason: &str, game: Option<&GameId>) {
        self.game = game.cloned();
        self.line("instance", format!("none, {reason}"));
    }

    /// Finish the entry and record the outcome beside the instance it belongs to, when there is one.
    fn finish(mut self, ctx: &Ctx, outcome: &Result<WrapOutcome, WrapError>) {
        let (mods_applied, mechanism, note) = match outcome {
            Ok(WrapOutcome::Ran {
                mechanism,
                exit_code,
                stepped_down,
                restore_error,
                ..
            }) => {
                match stepped_down {
                    Some(reason) => {
                        self.line("result", format!("stepped down to {mechanism}: {reason}"))
                    }
                    None => self.line("result", format!("view mounted ({mechanism})")),
                }
                if let Some(error) = restore_error {
                    self.line("restore", error);
                }
                self.line("exit", exit_text(*exit_code));
                (true, mechanism.clone(), stepped_down.clone())
            }
            Ok(WrapOutcome::PassedThrough { reason, exit_code }) => {
                self.line("result", format!("ran untouched: {reason}"));
                self.line("exit", exit_text(*exit_code));
                (false, "untouched".to_string(), Some(reason.clone()))
            }
            Err(error) => {
                self.line("error", error.to_string());
                self.line("exit", "none, the launch did not start");
                (false, "untouched".to_string(), Some(error.to_string()))
            }
        };
        let entry = self.entry.text().to_string();
        let instance = match &self.instance {
            Some(instance_id) => Some(instance_id.clone()),
            None => self.only_instance_of_game(ctx),
        };
        let retry = self
            .answers
            .as_ref()
            .and_then(|(route, alongside, redirects)| {
                let (reason, alongside, skip_redirected) = match outcome {
                    Err(WrapError::Instance(
                        game_instance::InstanceError::AnotherInstanceRunning { .. },
                    )) => (
                        LaunchRetryReason::AnotherInstanceRunning,
                        true,
                        *redirects == RedirectedFolders::Skip,
                    ),
                    Err(
                        WrapError::Deploy(DeployError::RedirectedFolder { .. })
                        | WrapError::View(linux_view::ViewError::Deploy(
                            DeployError::RedirectedFolder { .. },
                        )),
                    ) if *redirects == RedirectedFolders::Refuse => {
                        (LaunchRetryReason::RedirectedFolder, *alongside, true)
                    }
                    _ => return None,
                };
                Some(LaunchRetry {
                    reason,
                    via_launcher: *route == PendingRoute::Launcher,
                    alongside,
                    skip_redirected,
                })
            });
        let Some(instance_id) = instance else {
            return;
        };
        let steam_prefix = match (outcome, self.previous_prefix) {
            (Err(_), Some(previous)) if self.prefix.is_some() => Ok(previous),
            _ => Self::read_prefix(ctx, &instance_id),
        };
        let Ok(steam_prefix) = steam_prefix else {
            return;
        };
        let record = crate::wrap_log::LastLaunch {
            at: self.at,
            started_only: false,
            mods_applied,
            mechanism,
            note: match &self.instance {
                Some(_) => note,
                None => Some(NO_PENDING_SINGLE_INSTANCE.to_string()),
            },
            entry,
            steam_prefix,
            retry,
        };
        crate::wrap_log::write_last_launch(ctx, &instance_id, &record);
    }

    /// Record that this run has started for its instance, before anything about its end is known.
    ///
    /// The wrapper writes this when it opens the session, so a launch Steam stops (or one that dies)
    /// leaves "started, no end recorded" rather than an older run's line, which would claim the game
    /// had the mods when this launch may not have. `finish` replaces it with the outcome.
    fn started(&mut self, ctx: &Ctx) -> Result<(), WrapError> {
        let Some(instance_id) = &self.instance else {
            return Ok(());
        };
        let previous = match Self::read_prefix(ctx, instance_id) {
            Ok(previous) => Some(previous),
            // A Steam launch with a verified prefix can repair an unreadable older record.
            Err(_) if self.prefix.is_some() => None,
            Err(error) => return Err(error),
        };
        let record = crate::wrap_log::LastLaunch {
            at: self.at.clone(),
            started_only: true,
            // Not known yet, and never assumed: the page says "started", not "with your mods".
            mods_applied: false,
            mechanism: String::new(),
            note: None,
            entry: self.entry.text().to_string(),
            steam_prefix: self.prefix.clone().or_else(|| previous.clone().flatten()),
            retry: None,
        };
        crate::wrap_log::write_last_launch_checked(ctx, instance_id, &record)
            .map_err(WrapError::LaunchRecord)?;
        self.previous_prefix = previous;
        Ok(())
    }

    fn read_prefix(ctx: &Ctx, instance_id: &str) -> Result<Option<PathBuf>, WrapError> {
        let path = crate::wrap_log::last_launch_path(ctx, instance_id)
            .map_err(|error| WrapError::LaunchRecord(error.to_string()))?;
        crate::wrap_log::read_last_launch_at(&path)
            .map(|record| record.and_then(|record| record.steam_prefix))
            .map_err(WrapError::LaunchRecord)
    }

    /// The game's only instance, when a run chose none: the outcome can only have been for that
    /// one. More than one instance, or none, means nothing is attributed.
    fn only_instance_of_game(&self, ctx: &Ctx) -> Option<String> {
        let game = self.game.as_ref()?;
        let instances: Vec<_> = game_instance::list(ctx)
            .ok()?
            .into_iter()
            .filter(|record| &record.game == game)
            .collect();
        match instances.as_slice() {
            [only] => Some(only.instance_id.clone()),
            _ => None,
        }
    }
}

/// The file name of the program a launcher ran, for the log's command line.
fn command_program_name(program: &str) -> String {
    Path::new(program)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| program.to_string())
}

/// The command's arguments as one line, quoted where a space would otherwise run two together.
fn quoted_arguments(args: &[String]) -> String {
    if args.is_empty() {
        return "none".to_string();
    }
    args.iter()
        .map(|arg| {
            if arg.contains(char::is_whitespace) {
                format!("\"{arg}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn exit_text(exit_code: Option<i32>) -> String {
    match exit_code {
        Some(code) => code.to_string(),
        None => "none, the command ended without an exit code".to_string(),
    }
}

#[derive(Clone, Copy)]
struct WrapSession<'a> {
    id: Option<&'a str>,
    prefix: Option<&'a Path>,
}
#[allow(clippy::too_many_arguments)]
fn finish_session(
    ctx: &Ctx,
    live: &LivePacks<'_>,
    definition: &GameDefinition,
    session: WrapSession<'_>,
    program: &Path,
    pid: u32,
    status: Option<&ExitStatus>,
    elapsed: Duration,
) {
    let Some(session_id) = session.id else {
        return;
    };
    let image = program
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| program.display().to_string());
    let exit = match status.map(ExitStatus::code) {
        Some(Some(code)) => agora_game_api::crash::ExitObservation::Code {
            pid,
            image,
            code: code as u32,
        },
        Some(None) => agora_game_api::crash::ExitObservation::unavailable(
            "the command ended without an exit code (a signal)",
        ),
        None => agora_game_api::crash::ExitObservation::unavailable("the command did not run"),
    };
    let report = crate::game_launch::SessionExitReport {
        processes: Vec::new(),
        relaunched_outside: false,
        exit,
        game_runtime_ms: Some(i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX) as u64),
    };
    crate::session_ledger::record_end(
        ctx,
        session_id,
        definition,
        &report,
        i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
    );
    let _ = crate::crash_live::diagnose_session_in_prefix(
        ctx,
        session_id,
        LivePacks {
            packs: live.packs,
            built_in: live.built_in,
            host: live.host,
            instances: None,
        },
        session.prefix,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use agora_game_api::{
        DeploymentStrategy, FrameworkId, LaunchAlternative, LaunchRecipe, LaunchValue, RelPath,
        StoreIdentifier,
    };

    fn loader_definition() -> GameDefinition {
        GameDefinition {
            long_path_aware: false,
            snapshot: None,
            mo2_game_name: None,
            session: Default::default(),
            id: GameId::new("loader-test-game").unwrap(),
            extends: None,
            name: "Loader Test Game".into(),
            import_ids: Default::default(),
            stores: vec![StoreIdentifier {
                store: StoreId::steam(),
                product: "4242".into(),
                install_markers: Vec::new(),
            }],
            version_sources: vec![VersionSource::Executable {
                path: RelPath::new("SkyrimSE.exe").unwrap(),
            }],
            deployment: DeploymentStrategy::VirtualFileSystem,
            content_rules: vec![],
            framework_ids: vec![],
            tool_ids: vec![],
            launch: Some(LaunchRecipe {
                executable: GamePath::Runtime {
                    path: RelPath::new("SkyrimSE.exe").unwrap(),
                },
                arguments: vec![LaunchValue::Literal {
                    value: "-test".into(),
                }],
                environment: Default::default(),
                working_directory: GamePath::Runtime {
                    path: RelPath::default(),
                },
            }),
            user_files: vec![],
            save_paths: vec![],
            linked_archive_patterns: vec![],
            declared_writes: vec![],
            excluded_paths: vec![],
            load_orders: Vec::new(),
            runtime_files: Vec::new(),
            save_location: Vec::new(),
            ini_checks: Vec::new(),
            launch_alternatives: vec![LaunchAlternative {
                id: "skse".into(),
                when: agora_game_api::Condition::Present(
                    RelPath::new("skse64_loader.exe").unwrap(),
                ),
                executable: GamePath::Runtime {
                    path: RelPath::new("skse64_loader.exe").unwrap(),
                },
                reason: "SKSE is installed, so the game starts through its loader".into(),
            }],
            content_layout: None,
            copy_patterns: Vec::new(),
        }
    }

    struct FakeFacts {
        present: bool,
    }

    impl ConditionFacts for FakeFacts {
        fn present(&self, _path: &RelPath) -> Option<bool> {
            Some(self.present)
        }
        fn framework(&self, _framework: &FrameworkId) -> Option<Option<String>> {
            None
        }
        fn game_version(&self) -> Option<String> {
            None
        }
    }

    fn test_roots(root: &Path) -> LaunchRoots {
        LaunchRoots {
            runtime: root.to_path_buf(),
            install: Some(root.to_path_buf()),
            base: Some(root.to_path_buf()),
        }
    }

    #[test]
    fn a_proton_command_is_pointed_at_the_loader_from_the_game_folder() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("skse64_loader.exe"), b"loader").unwrap();
        let args = vec![
            "/home/player/.steam/steamapps/common/Proton/proton".into(),
            "waitforexitandrun".into(),
            "/home/player/.steam/steamapps/common/Skyrim/SkyrimSELauncher.exe".into(),
            "-windowed".into(),
        ];
        let result = loader_substitution(
            &loader_definition(),
            &test_roots(tmp.path()),
            &FakeFacts { present: true },
            false,
            &args,
        );
        assert_eq!(result.args[0], args[0]);
        assert_eq!(result.args[1], args[1]);
        assert_eq!(
            result.args[2],
            "/home/player/.steam/steamapps/common/Skyrim/skse64_loader.exe"
        );
        assert_eq!(result.args[3], "-windowed");
        assert_eq!(result.applied.as_ref().unwrap().id, "skse");
        assert_eq!(result.reason, None);
    }

    #[test]
    fn both_the_launcher_and_the_game_exe_map_to_the_loader() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("skse64_loader.exe"), b"loader").unwrap();
        for game_exe in [
            "SkyrimSELauncher.exe",
            "SkyrimSE.exe",
            "SKYRIMSE.EXE",
            "skyrimseLauncher.exe",
        ] {
            let args = vec![
                "proton".into(),
                "waitforexitandrun".into(),
                format!("/games/Skyrim/{game_exe}"),
            ];
            let result = loader_substitution(
                &loader_definition(),
                &test_roots(tmp.path()),
                &FakeFacts { present: true },
                false,
                &args,
            );
            assert_eq!(
                result.args[2], "/games/Skyrim/skse64_loader.exe",
                "{game_exe} was not mapped to the loader"
            );
        }
    }

    #[test]
    fn without_the_loader_the_command_is_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let args = vec![
            "proton".into(),
            "waitforexitandrun".into(),
            "/games/Skyrim/SkyrimSELauncher.exe".into(),
        ];
        let result = loader_substitution(
            &loader_definition(),
            &test_roots(tmp.path()),
            &FakeFacts { present: false },
            false,
            &args,
        );
        assert_eq!(result.args, args);
        assert_eq!(result.applied, None);
        assert_eq!(result.reason, None);
    }

    #[test]
    fn no_matching_argument_leaves_the_command_unchanged_with_a_reason() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("skse64_loader.exe"), b"loader").unwrap();
        let args = vec![
            "proton".into(),
            "waitforexitandrun".into(),
            "/games/Some Other Game/OtherGame.exe".into(),
        ];
        let result = loader_substitution(
            &loader_definition(),
            &test_roots(tmp.path()),
            &FakeFacts { present: true },
            false,
            &args,
        );
        assert_eq!(result.args, args);
        assert_eq!(result.applied, None);
        assert!(
            result
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("no argument")),
            "the reason must say why nothing was substituted: {:?}",
            result.reason
        );
    }

    #[test]
    fn a_plain_launch_leaves_the_command_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("skse64_loader.exe"), b"loader").unwrap();
        let args = vec![
            "proton".into(),
            "waitforexitandrun".into(),
            "/games/Skyrim/SkyrimSELauncher.exe".into(),
        ];
        let result = loader_substitution(
            &loader_definition(),
            &test_roots(tmp.path()),
            &FakeFacts { present: true },
            true,
            &args,
        );
        assert_eq!(result.args, args);
        assert_eq!(result.applied, None);
        assert_eq!(result.reason, None);
    }

    /// An older pending launch has no answer recorded, so the wrapper must read it as "nobody was
    /// asked" rather than as the player agreeing to start beside a running copy.
    #[test]
    fn a_pending_launch_written_before_the_answer_reads_as_no_answer() {
        let pending: PendingLaunch =
            serde_json::from_str(r#"{"instance_id":"old","game":"a-game","created_unix_ms":0}"#)
                .expect("an older pending launch still reads");
        assert!(!pending.alongside);
        assert!(!pending.skip_redirected);
        assert_eq!(pending.route, PendingRoute::Steam);
        assert!(matches!(
            WrapperLaunch::from(pending),
            WrapperLaunch::Instance {
                redirects: crate::game_deploy::RedirectedFolders::Refuse,
                ..
            }
        ));
    }

    #[test]
    fn a_pending_skip_answer_reaches_the_wrapper() {
        let pending: PendingLaunch = serde_json::from_str(
            r#"{"instance_id":"play","game":"a-game","created_unix_ms":0,"route":{"kind":"launcher"},"skip_redirected":true}"#,
        ).unwrap();
        let pending =
            serde_json::from_slice::<PendingLaunch>(&serde_json::to_vec(&pending).unwrap())
                .unwrap();
        assert!(matches!(
            WrapperLaunch::from(pending),
            WrapperLaunch::Instance {
                route: PendingRoute::Launcher,
                redirects: crate::game_deploy::RedirectedFolders::Skip,
                ..
            }
        ));
    }

    #[test]
    fn a_stale_pending_launch_is_not_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::ctx::CoreContext::for_testing(tmp.path().join("data"));
        crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        let clock = std::sync::Arc::new(crate::ctx::TestClock::new(
            std::time::SystemTime::UNIX_EPOCH,
        ));
        let ctx = ctx.with_clock(clock.clone());
        write_pending(
            &ctx,
            &PendingLaunch {
                instance_id: "old".into(),
                game: "a-game".into(),
                created_unix_ms: 0,
                plain: false,
                without_mods: false,
                route: PendingRoute::Steam,
                alongside: false,
                skip_redirected: false,
            },
        )
        .unwrap();
        clock.advance(PENDING_WINDOW + Duration::from_secs(1));
        assert!(take_pending(&ctx).is_none());
        // Taking it removed the file, even though it was stale.
        assert!(!ctx.paths.pending_launch_path().exists());
    }

    #[test]
    fn a_fresh_pending_launch_is_taken_once() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::ctx::CoreContext::for_testing(tmp.path().join("data"));
        crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        write_pending(
            &ctx,
            &PendingLaunch {
                instance_id: "fresh".into(),
                game: "a-game".into(),
                created_unix_ms: now_ms(&ctx),
                plain: false,
                without_mods: false,
                route: PendingRoute::Steam,
                alongside: false,
                skip_redirected: false,
            },
        )
        .unwrap();
        assert_eq!(take_pending(&ctx).unwrap().instance_id, "fresh");
        assert!(take_pending(&ctx).is_none());
    }

    #[test]
    fn a_steam_launch_without_mods_passes_through_the_wrapper() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::ctx::CoreContext::for_testing(tmp.path().join("data"));
        write_pending(
            &ctx,
            &PendingLaunch {
                instance_id: "fresh".into(),
                game: "a-game".into(),
                created_unix_ms: now_ms(&ctx),
                plain: false,
                without_mods: true,
                route: PendingRoute::Steam,
                alongside: false,
                skip_redirected: false,
            },
        )
        .unwrap();
        let mut report = WrapReport::start(&ctx, &["not-a-game".into()]);
        assert_eq!(
            choose_instance(&ctx, &["not-a-game".into()], tmp.path(), &mut report).unwrap(),
            WrapperLaunch::PassThrough {
                reason: "the player chose --without-mods",
                game: GameId::new("a-game").ok(),
            },
        );
        assert!(take_pending(&ctx).is_none());
    }

    #[test]
    fn steam_is_preferred_and_flatpak_is_used_only_when_steam_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let path = tmp.path().join(if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            });
            std::fs::write(
                &path,
                b"#!/bin/sh
exit 0
",
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            path
        };
        let path = std::env::join_paths([tmp.path()]).unwrap();

        let steam = make("steam");
        let flatpak = make("flatpak");
        assert_eq!(
            launcher_in(Some(&path), true),
            Some(StoreSteamLauncher::Native(steam.clone()))
        );
        assert_eq!(
            find_native_steam(Some(&path)).unwrap(),
            Some(StoreSteamLauncher::Native(steam))
        );

        std::fs::remove_file(
            tmp.path()
                .join(if cfg!(windows) { "steam.exe" } else { "steam" }),
        )
        .unwrap();
        assert_eq!(
            launcher_in(Some(&path), true),
            Some(StoreSteamLauncher::Flatpak(flatpak))
        );
        assert_eq!(launcher_in(Some(&path), false), None);
        assert_eq!(launcher_in(None, true), None);
    }

    #[test]
    fn only_a_wrapper_with_the_passthrough_counts() {
        assert!(steam::runs_wrapper("agora games wrap %command%"));
        assert!(steam::runs_wrapper("FOO=1 agora games wrap %command% -x"));
        assert!(!steam::runs_wrapper("agora games wrap"));
        assert!(!steam::runs_wrapper("%command%"));
    }

    #[test]
    fn a_command_under_the_install_is_remapped_into_the_farm() {
        let root = std::env::temp_dir();
        let install = root.join("games").join("A Game");
        let farm = root.join("agora/deployments/i1/game");
        let game = install.join("Game.exe");
        assert_eq!(
            remap_arg(&game.display().to_string(), &install, &farm),
            farm.join("Game.exe").display().to_string()
        );
        assert_eq!(remap_arg("-windowed", &install, &farm), "-windowed");
        let elsewhere = root.join("elsewhere/tool");
        assert_eq!(
            remap_arg(&elsewhere.display().to_string(), &install, &farm),
            elsewhere.display().to_string()
        );
    }

    /// An instance that is not pinned to a base has no deployment to show, so the wrapper runs the
    /// launcher's command and the instance page must say the mods were not applied and why. The
    /// report is where that record is made, whichever platform reached the branch.
    #[test]
    fn a_passthrough_for_an_unpinned_instance_is_recorded_on_the_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::ctx::CoreContext::for_testing(tmp.path().join("data"));
        crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        let mut report = WrapReport::start(&ctx, &["SkyrimSE.exe".to_string()]);
        report.chosen_because(
            "unpinned-one",
            &PendingRoute::Steam,
            "a pending launch from 1s ago",
        );
        report.finish(
            &ctx,
            &Ok(WrapOutcome::PassedThrough {
                reason: UNPINNED_PASSTHROUGH.to_string(),
                exit_code: Some(0),
            }),
        );

        let record = crate::wrap_log::read_last_launch(&ctx, "unpinned-one")
            .expect("the run is recorded on the instance it was for");
        assert!(!record.mods_applied);
        assert_eq!(record.note.as_deref(), Some(UNPINNED_PASSTHROUGH));
        assert!(
            record
                .entry
                .contains("  instance: 'unpinned-one', a pending launch from 1s ago"),
            "{}",
            record.entry
        );
        assert!(
            record
                .entry
                .contains(&format!("  result: ran untouched: {UNPINNED_PASSTHROUGH}")),
            "{}",
            record.entry
        );
        assert!(record.entry.contains("  exit: 0"), "{}", record.entry);
    }

    /// The wrapper records that a run started before it runs anything, so a launch Steam stops
    /// cannot leave an older run's line claiming the game had the mods.
    #[test]
    fn a_started_run_replaces_an_older_outcome_and_says_it_has_not_ended() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::ctx::CoreContext::for_testing(tmp.path().join("data"));
        crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        crate::wrap_log::write_last_launch(
            &ctx,
            "yesterday",
            &crate::wrap_log::LastLaunch {
                at: "2026-12-02T18:00:00Z".into(),
                started_only: false,
                mods_applied: true,
                mechanism: "kernel overlayfs with userxattr".into(),
                note: None,
                entry: "2026-12-02T18:00:00Z agora games wrap\n".into(),
                steam_prefix: None,
                retry: None,
            },
        );
        assert!(
            crate::wrap_log::read_last_launch(&ctx, "yesterday")
                .expect("the older run is recorded")
                .mods_applied
        );

        let mut report = WrapReport::start(&ctx, &["SkyrimSE.exe".to_string()]);
        report.chosen_because(
            "yesterday",
            &PendingRoute::Steam,
            "a pending launch from 1s ago",
        );
        report.started(&ctx).unwrap();

        let started = crate::wrap_log::read_last_launch(&ctx, "yesterday")
            .expect("the started run is recorded");
        assert!(started.started_only, "the run has not ended");
        assert!(
            !started.mods_applied,
            "an unfinished run never claims the mods were shown"
        );
        assert_eq!(started.at, report.at);
        assert!(
            started.entry.contains("instance: 'yesterday'"),
            "the entry says which instance: {}",
            started.entry
        );

        // The end replaces it, so the page never keeps "started" for a run that finished.
        report.finish(
            &ctx,
            &Ok(WrapOutcome::PassedThrough {
                reason: UNPINNED_PASSTHROUGH.to_string(),
                exit_code: Some(0),
            }),
        );
        let ended = crate::wrap_log::read_last_launch(&ctx, "yesterday")
            .expect("the ended run is recorded");
        assert!(!ended.started_only);
        assert_eq!(ended.note.as_deref(), Some(UNPINNED_PASSTHROUGH));
    }

    /// A deploy's plugin warnings go through the sink the view is given, so the mounted-view path
    /// puts them in the run's log entry exactly as the step-down path does.
    #[test]
    fn a_deploys_plugin_warnings_are_written_into_the_runs_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::ctx::CoreContext::for_testing(tmp.path().join("data"));
        crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        let mut report = WrapReport::start(&ctx, &["SkyrimSE.exe".to_string()]);
        report.chosen_because("one", &PendingRoute::Steam, "a pending launch from 1s ago");

        let outcome = crate::game_deploy::DeployOutcome::UpToDate {
            note: None,
            plugins: Some(crate::game_plugins::PluginSyncReport {
                added: Vec::new(),
                removed: Vec::new(),
                warnings: vec!["Plugins.txt could not be written: the file is read-only".into()],
            }),
        };
        narrate_plugin_warnings(&outcome, &mut |line| report.say(line));

        assert!(
            report
                .entry
                .text()
                .contains("Warning: Plugins.txt could not be written: the file is read-only"),
            "the warning is in the entry: {}",
            report.entry.text()
        );

        // And the record carries that entry, so the page's details show the warning too.
        report.finish(
            &ctx,
            &Ok(WrapOutcome::PassedThrough {
                reason: UNPINNED_PASSTHROUGH.to_string(),
                exit_code: Some(0),
            }),
        );
        let record =
            crate::wrap_log::read_last_launch(&ctx, "one").expect("the run is recorded on it");
        assert!(
            record
                .entry
                .contains("Warning: Plugins.txt could not be written"),
            "{}",
            record.entry
        );
    }
}
