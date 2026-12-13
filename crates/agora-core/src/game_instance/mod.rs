//! Generic game instances for non-Minecraft games (MASTER_SPEC §26.3, §26.4, §26.12, §26.13).

use std::path::{Path, PathBuf};

use rusqlite::OptionalExtension;

use agora_game_api::{
    BaseMode, BaseReference, DeploymentStrategy, GameDefinition, GameId, InstalledFramework,
    LayerStack, RuntimeIdentity, StoreId,
};
use serde::{Deserialize, Serialize};

use crate::app_paths::AppPaths;
use crate::ctx::Ctx;
use crate::game_base::{BuildOutcome, BuildProgress};
use crate::game_deploy::DeployMode;
use crate::game_discovery::DiscoveryReport;
use crate::game_launch::{LaunchError, LaunchRoots, Launcher, PreparedLaunch, SystemLauncher};
use crate::game_registry::{IdentifiedInstall, RuntimeResolution};
use crate::instance_runtime::{may_mutate, BusyCause, MayMutate};

mod clone;
mod session;
pub mod trash;

pub use clone::{clone_instance, CloneOptions, ClonedInstance};
pub use session::{end_session, stop, watch_session, SessionEnd, StopOutcome};
pub use trash::{DeletedEntry, PurgeSummary, RestoreOutcome, TrashFn};

/// A generic instance manifest stored at `<instances_root>/<id>/instance_manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameInstanceManifest {
    pub manifest_version: u32,
    pub game: GameId,
    pub instance_id: String,
    pub name: String,
    pub runtime_identity: Option<RuntimeIdentity>,
    /// Where the runtime version came from when the instance was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_source: Option<String>,
    pub base: BaseReference,
    pub frameworks: Vec<InstalledFramework>,
    pub layers: LayerStack,
    /// The deployment rung the user chose for this instance. `None` leaves the choice to the game
    /// definition and the machine, which may step down (announced); a chosen rung never does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<crate::game_deploy::DeployMode>,
    /// Whether the instance's saves are the game's shared folder or its own (MASTER_SPEC §26.5).
    /// Absent in older manifests, which read as `Shared`.
    #[serde(default, skip_serializing_if = "SavesChoice::is_shared")]
    pub saves: SavesChoice,
    /// The loadout whose own save folder this instance is using, when one was applied. Absent is
    /// the instance's single own folder, the layout instances had before per-loadout saves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_scope: Option<String>,
    /// Where the instance was imported from, when it came from another manager's setup (MASTER_SPEC
    /// §26.10). An import refuses to repeat itself unless it is given a new name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_from: Option<crate::game_import::ImportRecord>,
}

/// Where an instance's saves are: the game's shared save folder, or a folder of its own that the
/// game's own setting redirects to (`SaveLocationRule`). Switching never moves save files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavesChoice {
    #[default]
    Shared,
    Own,
}

impl SavesChoice {
    pub fn is_shared(&self) -> bool {
        matches!(self, SavesChoice::Shared)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            SavesChoice::Shared => "shared",
            SavesChoice::Own => "own",
        }
    }
}

impl GameInstanceManifest {
    pub fn new(
        game: GameId,
        instance_id: impl Into<String>,
        name: impl Into<String>,
        runtime_identity: Option<RuntimeIdentity>,
        base: BaseReference,
    ) -> Self {
        Self {
            manifest_version: 3,
            game,
            instance_id: instance_id.into(),
            name: name.into(),
            runtime_identity,
            runtime_source: None,
            base,
            frameworks: Vec::new(),
            layers: LayerStack::default(),
            deployment: None,
            saves: SavesChoice::Shared,
            save_scope: None,
            imported_from: None,
        }
    }
}

/// A persistent index record from the `game_instances` database table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameInstanceRecord {
    pub instance_id: String,
    pub game: GameId,
    pub name: String,
    pub base: BaseReference,
    pub created_at: String,
    pub last_launched_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_outcome: Option<BuildOutcome>,
}

/// A cross-game summary of an instance (Minecraft or generic).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceSummary {
    pub instance_id: String,
    pub game: GameId,
    pub name: String,
    pub runtime: String,
    pub pinned: Option<bool>,
    pub last_launched_at: Option<String>,
}

/// Outcome of deleting an instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteOutcome {
    pub instance_id: String,
    pub orphaned_base: Option<String>,
    /// A deployed game folder Agora could not prove was this instance's, left where it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_in_place: Option<PathBuf>,
    /// The Recently deleted entry the instance went to, when the delete was recoverable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash_entry_id: Option<String>,
}

/// Options for [`delete`].
#[derive(Debug, Clone, Copy)]
pub struct DeleteOptions {
    /// Delete the instance even when its base record cannot be read. The instance's own folder goes;
    /// a deployed game folder Agora cannot prove is the instance's stays, and is named in the
    /// outcome.
    pub force_unreadable_base: bool,
    /// Keep the instance in Recently deleted instead of removing its folder. On by default: a
    /// delete is a player action and its work should be recoverable. A rollback of a half-created
    /// instance passes false.
    pub recoverable: bool,
}

impl Default for DeleteOptions {
    fn default() -> Self {
        Self {
            force_unreadable_base: false,
            recoverable: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InstanceError {
    #[error("runtime is unknown or unidentified: {}", .0.join(", "))]
    RuntimeUnidentified(Vec<String>),
    #[error("instance '{0}' already exists")]
    AlreadyExists(String),
    /// A deleted instance's id has been taken again; restoring needs a new name.
    #[error("an instance called '{0}' exists again; choose a new name to restore it")]
    RestoreIdTaken(String),
    /// A recoverable operation refused, with a code the page branches on.
    #[error("{message}")]
    Trash { code: &'static str, message: String },
    #[error("instance '{0}' not found")]
    NotFound(String),
    #[error("instance '{0}' is running; close the game first")]
    Running(String),
    /// Another instance of the same game is live. Instances of one game share its save folder and
    /// its per-user files, so two copies running at once can overwrite each other's.
    #[error(
        "{game} is already running as {instance}. Close it first, or start this one anyway with \
         --alongside."
    )]
    AnotherInstanceRunning {
        game: String,
        instance: String,
        /// The running instance's ID, for the machine-readable answer. The message names it.
        instance_id: String,
    },
    #[error("nothing is running for instance '{0}'")]
    NothingRunning(String),
    /// The session's process was not one Agora started, so it is never killed.
    #[error("the game running for instance '{0}' was not started by Agora; close it yourself")]
    NotStartedByAgora(String),
    #[error("instance '{0}' is a Minecraft instance; use 'agora launch {0}' to launch or 'agora instance delete {0}' to delete")]
    MinecraftInstance(String),
    #[error("invalid instance ID '{0}': {1}")]
    InvalidId(String, String),
    #[error("instance directory '{0}' is invalid: must be directly inside instances root")]
    InvalidInstanceDir(PathBuf),
    #[error("game install '{0}' is no longer installed")]
    InstallNotFound(String),
    #[error("game install directory '{0}' does not exist")]
    InstallDirMissing(PathBuf),
    #[error("pinned base '{0}' not found")]
    BaseNotFound(String),
    #[error(transparent)]
    BaseError(#[from] crate::game_base::BaseError),
    #[error(transparent)]
    LaunchError(#[from] LaunchError),
    /// The virtual file system could not start. Core never decides what happens next: `next` is
    /// the rung a retry would use, for the caller to offer to the user (or take, with
    /// [`VfsFailure::FallBack`]). Nothing has been launched.
    #[error("the virtual file system could not start for instance '{instance_id}': {reason}")]
    VfsUnavailable {
        instance_id: String,
        reason: String,
        next: Option<DeployMode>,
    },
    /// Tools the game says should run before a launch have not, or their output is stale, and the
    /// caller asked to see them instead of answering (MASTER_SPEC §30.12). Nothing was launched.
    #[error("instance '{instance_id}' needs these tools run before launch: {}", .tools.iter().map(|t| format!("{} ({})", t.name, t.reason)).collect::<Vec<_>>().join("; "))]
    BeforeLaunchNeeded {
        instance_id: String,
        tools: Vec<crate::game_tools::BeforeLaunchNeed>,
    },
    /// A before-launch tool ran and failed. Nothing was launched; the caller may launch anyway.
    #[error("{} could not run before launch: {message}", .name)]
    BeforeLaunchFailed {
        tool: String,
        name: String,
        message: String,
    },
    #[error(transparent)]
    Deploy(#[from] crate::game_deploy::DeployError),
    #[error(transparent)]
    UserFiles(#[from] crate::game_user_files::UserFilesError),
    #[error(transparent)]
    Saves(#[from] crate::game_saves::SavesError),
    #[error(transparent)]
    Plugins(#[from] crate::game_plugins::PluginListError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("{0}")]
    Other(String),
}

/// Generate a valid instance id from a display name:
/// lowercase, `[a-z0-9-]`, runs of `-` collapsed, at most 40 characters,
/// then `-` and 6 random hex characters.
pub fn generate_instance_id_from_name(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        let lc = c.to_ascii_lowercase();
        if lc.is_ascii_alphanumeric() {
            slug.push(lc);
        } else if lc == '-' || !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() {
        "instance"
    } else if slug.len() > 40 {
        slug[..40].trim_end_matches('-')
    } else {
        slug
    };
    let hex = &uuid::Uuid::new_v4().simple().to_string()[..6];
    format!("{slug}-{hex}")
}

/// The one insert a new game instance uses, whether it came from an install,
/// a clone, a restored deletion or an imported backup.
///
/// The identity row and the base record it is keyed from go together: a failed base write leaves
/// no identity row behind, rather than an instance that lists and has no base.
fn insert_instance_row(
    conn: &rusqlite::Connection,
    instance_id: &str,
    game: &GameId,
    name: &str,
    base: &BaseReference,
) -> rusqlite::Result<()> {
    crate::db::in_one_transaction(conn, |conn| {
        conn.execute(
            "INSERT INTO instances (instance_id, game, name, created_at, last_launched_at)
             VALUES (?1, ?2, ?3, datetime('now'), NULL)",
            rusqlite::params![instance_id, game.as_str(), name],
        )?;
        conn.execute(
            "INSERT INTO game_instance_bases (instance_id, base_json) VALUES (?1, ?2)",
            rusqlite::params![instance_id, serde_json::to_string(base).unwrap_or_default()],
        )?;
        Ok(())
    })
}

fn check_id_exists(
    paths: &AppPaths,
    conn: &rusqlite::Connection,
    candidate: &str,
) -> Result<bool, InstanceError> {
    // Only "no row" means free: a query that fails must not read as "unused". One
    // identity table means one question, which covers both kinds of instance.
    if crate::db::instance_id_exists(conn, candidate)
        .map_err(|error| InstanceError::Other(error.to_string()))?
    {
        return Ok(true);
    }
    let dir = paths
        .instance_dir(candidate)
        .map_err(|e| InstanceError::InvalidId(candidate.to_string(), e.to_string()))?;
    Ok(dir.exists())
}

/// Take `base_id`'s lock for a pin this operation is about to publish, and say what the base's own
/// record reads under it (MASTER_SPEC §32.8).
///
/// A base is built, or an imported instance's manifest read, some time before its pin exists in
/// the database. In between the base looks unpinned, so a removal could finish and leave a live
/// instance pointing at a folder that is no longer there. The lock is first in the documented
/// order and nothing else is acquired while it is held; the read under it catches a removal that
/// decided first, and one that starts after must wait and answer to the pin.
///
/// A base that is there but unusable (a damaged record, another base's record, a record whose
/// folder is gone, or a folder that is a link) is always an error: publishing a pin to it would
/// name a base nobody can read. A record that is simply not there is left to the caller, because
/// a base made a moment ago and one from another machine's backup look the same on disk.
fn lock_base_for_pin(
    ctx: &Ctx,
    base_id: &str,
    operation: &str,
) -> Result<
    (
        crate::lock_manager::LockGuard,
        crate::game_base::PinnableBase,
    ),
    InstanceError,
> {
    let hold = ctx
        .lock_manager
        .acquire(
            crate::lock_manager::LockResource::Base(base_id.to_string()),
            operation,
        )
        .map_err(|error| {
            InstanceError::Other(format!(
                "could not lock base {base_id} to publish this instance's pin: {error}"
            ))
        })?;
    let found = crate::game_base::pinnable_base(&ctx.paths, base_id).map_err(|error| {
        InstanceError::Other(format!(
            "the base {base_id} this instance would pin cannot be read ({error}), so Agora \
             cannot tell whether its removal finished while the instance was being made. \
             Try again."
        ))
    })?;
    if matches!(found, crate::game_base::PinnableBase::Unusable) {
        return Err(InstanceError::Other(format!(
            "the base {base_id} this instance would pin is not usable: its record is damaged or \
             names another base, the folder it names is gone, or the folder is a link somewhere \
             else. Its removal may have finished while the instance was being made. Try again."
        )));
    }
    Ok((hold, found))
}

/// Hold the base this operation just built until its pin is published, and answer the record the
/// pin names. A base built a moment ago and not there now means a removal finished in the gap, so
/// the pin is refused rather than published to a folder that is gone.
fn hold_base_for_new_pin(
    ctx: &Ctx,
    base_id: &str,
    operation: &str,
) -> Result<
    (
        crate::lock_manager::LockGuard,
        crate::game_base::BaseManifest,
    ),
    InstanceError,
> {
    let (hold, found) = lock_base_for_pin(ctx, base_id, operation)?;
    match found {
        crate::game_base::PinnableBase::Ready(record) => Ok((hold, *record)),
        _ => Err(InstanceError::Other(format!(
            "the base {base_id} this instance would pin is gone: its record is not there any \
             more, so a removal finished while the instance was being made. Try again."
        ))),
    }
}

/// Hold the base an imported manifest names until its pin is published.
///
/// A backup from another machine names a base that was machine-local there, so a base with no
/// record here is not a removal: the pin is published as the backup recorded it, and opening the
/// instance reports a base Agora cannot find (rather than the import failing and the person left
/// with no instance at all). A base that *is* here but unusable still refuses.
fn hold_base_for_imported_pin(
    ctx: &Ctx,
    base_id: &str,
    operation: &str,
) -> Result<crate::lock_manager::LockGuard, InstanceError> {
    let (hold, _found) = lock_base_for_pin(ctx, base_id, operation)?;
    Ok(hold)
}

/// Refuse an instance action whose settings could not be checked (MASTER_SPEC §32.9).
///
/// Read-only views do not call this: listing and details must keep working when the settings
/// database cannot be read, and they change nothing that the settings decide.
pub(crate) fn admit(ctx: &Ctx) -> Result<(), InstanceError> {
    crate::settings::admit_major_action(ctx)
        .map_err(|error| InstanceError::Other(error.to_string()))
}

/// Create a generic game instance from an identified install.
pub fn create(
    ctx: &Ctx,
    install: &IdentifiedInstall,
    definition: &GameDefinition,
    name: &str,
    id: Option<String>,
    mode: BaseMode,
    progress: &(dyn Fn(BuildProgress) + Send + Sync),
) -> Result<GameInstanceRecord, InstanceError> {
    create_with_options(
        ctx,
        install,
        definition,
        name,
        id,
        mode,
        crate::game_base::BuildOptions::default(),
        progress,
    )
}

/// Create a generic game instance from an identified install with build options.
#[allow(clippy::too_many_arguments)]
pub fn create_with_options(
    ctx: &Ctx,
    install: &IdentifiedInstall,
    definition: &GameDefinition,
    name: &str,
    id: Option<String>,
    mode: BaseMode,
    options: crate::game_base::BuildOptions,
    progress: &(dyn Fn(BuildProgress) + Send + Sync),
) -> Result<GameInstanceRecord, InstanceError> {
    admit(ctx)?;
    let (runtime, source) = match &install.runtime {
        RuntimeResolution::Identified { runtime, source } => (runtime.clone(), source.clone()),
        RuntimeResolution::Unidentified { reasons } => {
            return Err(InstanceError::RuntimeUnidentified(reasons.clone()));
        }
    };

    let instance_name = if name.trim().is_empty() {
        definition.name.as_str()
    } else {
        name.trim()
    };

    let conn = ctx.db().map_err(|e| InstanceError::Other(e.to_string()))?;

    let instance_id = if let Some(chosen_id) = id {
        ctx.paths
            .instance_dir(&chosen_id)
            .map_err(|e| InstanceError::InvalidId(chosen_id.clone(), e.to_string()))?;
        if check_id_exists(&ctx.paths, &conn, &chosen_id)? {
            return Err(InstanceError::AlreadyExists(chosen_id));
        }
        chosen_id
    } else {
        let mut candidate = generate_instance_id_from_name(instance_name);
        for _ in 0..100 {
            if !check_id_exists(&ctx.paths, &conn, &candidate)? {
                break;
            }
            candidate = generate_instance_id_from_name(instance_name);
        }
        if check_id_exists(&ctx.paths, &conn, &candidate)? {
            return Err(InstanceError::AlreadyExists(candidate));
        }
        candidate
    };

    // The id is settled before the base is built: a duplicate or invalid id
    // must not cost a full build and hash first.
    let mut base_lock: Option<crate::lock_manager::LockGuard> = None;
    let (base_ref, build_outcome) = if install.discovered.capabilities.executables_readable
        && install.discovered.capabilities.relocatable
    {
        let frameworks = ctx.games.frameworks_for(&definition.id);
        let outcome = crate::game_base::build_base_with_frameworks(
            &ctx.paths,
            install,
            definition,
            &frameworks,
            mode,
            None,
            options,
            &ctx.test_seams,
            progress,
        )?;
        let manifest = outcome.manifest();
        let base_id = manifest.base_id.clone();
        // The build released its lock on the base, and the pin this instance will publish does
        // not exist yet, so a removal could sweep the base out from between those two moments.
        // A test can park the create in that gap to race a removal against it.
        #[cfg(debug_assertions)]
        ctx.test_seams.create_lock_pause_point(&base_id);
        let (hold, record) = hold_base_for_new_pin(ctx, &base_id, "create-instance")?;
        let b_ref = BaseReference::Pinned {
            id: record.base_id.clone(),
            runtime: record.runtime.clone(),
            mode: record.mode,
        };
        base_lock = Some(hold);
        (b_ref, Some(outcome))
    } else {
        let reason = if !install.discovered.capabilities.executables_readable
            && !install.discovered.capabilities.relocatable
        {
            "executables are not readable and game is not relocatable".to_string()
        } else if !install.discovered.capabilities.executables_readable {
            if install.discovered.store.as_str() == "microsoft-store" {
                "executables are not readable (Microsoft Store)".to_string()
            } else {
                "executables are not readable".to_string()
            }
        } else {
            "game cannot run from outside its store folder".to_string()
        };
        let b_ref = BaseReference::Unpinned {
            install: install.install_id.clone(),
            reason,
        };
        (b_ref, None)
    };

    // Test seam for the window between choosing a pinned base and publishing this
    // instance's row (the pin). While paused, a test races a base removal against
    // the create, exactly like the base build pauses. The seam belongs to the
    // context, so it parks this create and no other.
    #[cfg(debug_assertions)]
    if let BaseReference::Pinned { id, .. } = &base_ref {
        ctx.test_seams.create_pin_pause_point(id);
    }

    let instance_dir = ctx
        .paths
        .instance_dir(&instance_id)
        .map_err(|e| InstanceError::InvalidId(instance_id.clone(), e.to_string()))?;

    let manifest = GameInstanceManifest {
        manifest_version: 3,
        game: definition.id.clone(),
        instance_id: instance_id.clone(),
        name: instance_name.to_string(),
        runtime_identity: Some(runtime),
        runtime_source: Some(source),
        base: base_ref.clone(),
        frameworks: Vec::new(),
        layers: LayerStack::default(),
        deployment: None,
        saves: SavesChoice::Shared,
        save_scope: None,
        imported_from: None,
    };

    let manifest_path = instance_dir.join("instance_manifest.json");
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let tmp_path = instance_dir.join(format!(
        "instance_manifest.json.{}.tmp",
        uuid::Uuid::new_v4()
    ));

    if let Some(parent) = instance_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Creating the folder is how a create wins its id. A folder that is already there belongs to
    // another create (or an earlier one): this one must not touch it.
    match std::fs::create_dir(&instance_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(InstanceError::AlreadyExists(instance_id));
        }
        Err(e) => return Err(e.into()),
    }

    let write_result: Result<(), InstanceError> = (|| {
        std::fs::write(&tmp_path, &manifest_bytes)?;
        std::fs::rename(&tmp_path, &manifest_path)?;
        insert_instance_row(
            &conn,
            &instance_id,
            &definition.id,
            instance_name,
            &base_ref,
        )?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = std::fs::remove_dir_all(&instance_dir);
        return Err(e);
    }
    // The pin's row is published, so the base cannot be removed silently out from
    // under the new instance anymore; its lock can go.
    drop(base_lock);

    let created_at: String = conn.query_row(
        "SELECT created_at FROM instances WHERE instance_id = ?1",
        [&instance_id],
        |row| row.get(0),
    )?;

    Ok(GameInstanceRecord {
        instance_id,
        game: definition.id.clone(),
        name: instance_name.to_string(),
        base: base_ref,
        created_at,
        last_launched_at: None,
        build_outcome,
    })
}

/// Register an instance whose manifest already exists, or write the manifest
/// and register it. This is the one core path a backup import and a normal
/// create share, so an imported instance is listed and opened the same way.
pub fn register_manifest(
    ctx: &Ctx,
    manifest: &GameInstanceManifest,
) -> Result<GameInstanceRecord, InstanceError> {
    let instance_id = manifest.instance_id.as_str();
    let instance_dir = ctx
        .paths
        .instance_dir(instance_id)
        .map_err(|e| InstanceError::InvalidId(instance_id.to_string(), e.to_string()))?;
    if ctx.games.game(&manifest.game).is_none() {
        return Err(InstanceError::Other(format!(
            "the definition for game '{}' is not installed, so an instance of it cannot be registered",
            manifest.game.as_str()
        )));
    }

    // An imported instance that names a base publishes the same pin a create does, so it holds
    // the base from here until its row is inserted, under the record re-read: a removal that
    // started first has to answer to the pin, and a local base left unusable by one fails the
    // registration instead of leaving the instance pinned to it (the backup stays restorable).
    let _base_hold = match &manifest.base {
        BaseReference::Pinned { id, .. } => {
            Some(hold_base_for_imported_pin(ctx, id, "register-manifest")?)
        }
        BaseReference::Unpinned { .. } => None,
    };
    #[cfg(debug_assertions)]
    if let BaseReference::Pinned { id, .. } = &manifest.base {
        ctx.test_seams.create_pin_pause_point(id);
    }

    let manifest_path = instance_dir.join("instance_manifest.json");
    if manifest_path.exists() {
        let bytes = std::fs::read(&manifest_path)?;
        let existing: GameInstanceManifest = serde_json::from_slice(&bytes).map_err(|error| {
            InstanceError::Other(format!(
                "the instance manifest at {} cannot be read: {error}",
                manifest_path.display()
            ))
        })?;
        if existing != *manifest {
            return Err(InstanceError::AlreadyExists(instance_id.to_string()));
        }
    } else {
        std::fs::create_dir_all(&instance_dir)?;
        let bytes = serde_json::to_vec_pretty(manifest)?;
        crate::snapshot::atomic_write_pub(&manifest_path, &bytes).map_err(InstanceError::Other)?;
    }

    let conn = ctx.db().map_err(|e| InstanceError::Other(e.to_string()))?;
    let registered: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM instances WHERE instance_id = ?1",
            [instance_id],
            |row| row.get(0),
        )
        .optional()?;
    if registered.is_some() {
        return Err(InstanceError::AlreadyExists(instance_id.to_string()));
    }
    insert_instance_row(
        &conn,
        instance_id,
        &manifest.game,
        manifest.name.as_str(),
        &manifest.base,
    )?;
    let created_at: String = conn.query_row(
        "SELECT created_at FROM instances WHERE instance_id = ?1",
        [instance_id],
        |row| row.get(0),
    )?;
    Ok(GameInstanceRecord {
        instance_id: instance_id.to_string(),
        game: manifest.game.clone(),
        name: manifest.name.clone(),
        base: manifest.base.clone(),
        created_at,
        last_launched_at: None,
        build_outcome: None,
    })
}

/// Make an imported game snapshot into a usable instance: read the manifest it
/// carries, write it into the empty instance folder, and register the row
/// through [`register_manifest`]. The snapshot stays restorable; nothing else
/// in the live instance is touched.
pub fn adopt_imported_snapshot(
    ctx: &Ctx,
    instance_id: &str,
    snapshot_id: &str,
) -> Result<GameInstanceRecord, InstanceError> {
    let instance_dir = ctx
        .paths
        .instance_dir(instance_id)
        .map_err(|e| InstanceError::InvalidId(instance_id.to_string(), e.to_string()))?;
    if get(ctx, instance_id)?.is_some() {
        return Err(InstanceError::AlreadyExists(instance_id.to_string()));
    }
    let entries = crate::snapshot::snapshot_file_entries(&instance_dir, snapshot_id)
        .map_err(InstanceError::Other)?;
    let entry = entries
        .iter()
        .find(|entry| entry.relative_path == "instance_manifest.json" && !entry.absent)
        .ok_or_else(|| {
            InstanceError::Other(format!(
                "snapshot {snapshot_id} carries no instance manifest, so it cannot create an instance"
            ))
        })?;
    let hash = entry.sha256.as_deref().ok_or_else(|| {
        InstanceError::Other(format!(
            "snapshot {snapshot_id} has no hash for its instance manifest"
        ))
    })?;
    let blob_path = crate::snapshot::snapshot_blob_source(&instance_dir, hash, entry.size)
        .map_err(InstanceError::Other)?
        .ok_or_else(|| {
            InstanceError::Other(format!(
                "snapshot {snapshot_id}'s instance manifest is not in any object store"
            ))
        })?;
    let bytes = std::fs::read(&blob_path)?;
    if bytes.len() as u64 != entry.size
        || !crate::snapshot::sha256_hex(&bytes).eq_ignore_ascii_case(hash)
    {
        return Err(InstanceError::Other(format!(
            "snapshot {snapshot_id}'s instance manifest does not match its recorded hash"
        )));
    }
    let mut manifest: GameInstanceManifest = serde_json::from_slice(&bytes).map_err(|error| {
        InstanceError::Other(format!(
            "snapshot {snapshot_id}'s instance manifest cannot be read: {error}"
        ))
    })?;
    // Importing under a different id is how a backup becomes a second copy on
    // the same machine. The row and the live manifest use the destination id;
    // the snapshot itself keeps the source instance's recorded state.
    if manifest.instance_id != instance_id {
        manifest.instance_id = instance_id.to_string();
    }
    register_manifest(ctx, &manifest)
}

/// Retrieve a generic instance record by ID.
/// The game an instance belongs to, from the identity table every instance has a row in
/// (MASTER_SPEC §32.7).
///
/// `Ok(None)` means there is no row, which is an instance created before the identity table or by
/// a caller that has not registered one; a database that cannot be read is an error, never a guess.
pub fn game_of(ctx: &Ctx, id: &str) -> Result<Option<GameId>, String> {
    let db_path = ctx.paths.local_state_db();
    if !db_path.exists() {
        return Ok(None);
    }
    let conn = ctx.db().map_err(|e| e.to_string())?;
    let game: Option<String> = conn
        .query_row(
            "SELECT game FROM instances WHERE instance_id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| format!("cannot read the game of instance '{id}': {e}"))?;
    match game {
        None => Ok(None),
        Some(game) => GameId::new(&game)
            .map(Some)
            .map_err(|e| format!("instance '{id}' records a game id that cannot be used: {e}")),
    }
}

pub fn get(ctx: &Ctx, id: &str) -> Result<Option<GameInstanceRecord>, InstanceError> {
    let db_path = ctx.paths.local_state_db();
    if !db_path.exists() {
        return Ok(None);
    }
    let conn = ctx.db().map_err(|e| InstanceError::Other(e.to_string()))?;
    let mut stmt = conn.prepare(
        "SELECT instances.instance_id, instances.game, instances.name,
                game_instance_bases.base_json, instances.created_at, instances.last_launched_at
           FROM instances
           JOIN game_instance_bases
             ON game_instance_bases.instance_id = instances.instance_id
          WHERE instances.instance_id = ?1",
    )?;
    let mut rows = stmt.query([id])?;
    if let Some(row) = rows.next()? {
        let instance_id: String = row.get(0)?;
        let game_str: String = row.get(1)?;
        let name: String = row.get(2)?;
        let base_json: String = row.get(3)?;
        let created_at: String = row.get(4)?;
        let last_launched_at: Option<String> = row.get(5)?;
        let base: BaseReference = serde_json::from_str(&base_json)?;
        let game = GameId::new(&game_str)
            .map_err(|e| InstanceError::Other(format!("invalid game id in db: {e}")))?;
        Ok(Some(GameInstanceRecord {
            instance_id,
            game,
            name,
            base,
            created_at,
            last_launched_at,
            build_outcome: None,
        }))
    } else {
        Ok(None)
    }
}

/// Read the generic instance manifest from disk for an instance ID.
pub fn get_manifest(ctx: &Ctx, id: &str) -> Result<GameInstanceManifest, InstanceError> {
    let manifest_path = ctx
        .paths
        .instance_dir(id)
        .map_err(|e| InstanceError::InvalidId(id.to_string(), e.to_string()))?
        .join("instance_manifest.json");
    if !manifest_path.exists() {
        return Err(InstanceError::NotFound(id.to_string()));
    }
    let content = std::fs::read_to_string(&manifest_path)?;
    let manifest: GameInstanceManifest = serde_json::from_str(&content)?;
    Ok(manifest)
}

/// The launch log an instance's launches append plain-word notes to.
pub fn launch_log_path(ctx: &Ctx, id: &str) -> Result<PathBuf, InstanceError> {
    launch_log_path_for(&ctx.paths, id)
}

pub(crate) fn launch_log_path_for(
    paths: &crate::app_paths::AppPaths,
    id: &str,
) -> Result<PathBuf, InstanceError> {
    let dir = paths
        .instance_dir(id)
        .map_err(|e| InstanceError::InvalidId(id.to_string(), e.to_string()))?;
    Ok(dir.join("logs").join("launch.log"))
}

/// Append one line to an instance's launch log.
pub fn append_launch_log(ctx: &Ctx, id: &str, line: &str) -> Result<(), InstanceError> {
    let path = launch_log_path(ctx, id)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(file, "{line}")?;
    Ok(())
}

fn write_launch_notes(ctx: &Ctx, id: &str, notes: &[String]) -> Result<(), InstanceError> {
    for note in notes {
        append_launch_log(ctx, id, note)?;
    }
    Ok(())
}

/// The facts a scripted package's hooks ask about one instance (MASTER_SPEC §30.12).
pub(crate) fn hook_context(
    ctx: &Ctx,
    record: &GameInstanceRecord,
    definition: &GameDefinition,
) -> Result<agora_game_api::GameContext, InstanceError> {
    let manifest = get_manifest(ctx, &record.instance_id)?;
    Ok(hook_context_from_manifest(
        &record.instance_id,
        &manifest,
        definition,
    ))
}

/// The hook context for an instance whose manifest is already read. A folder-only instance (one
/// with a manifest but no `game_instances` row) has the same facts for a hook as one in the table.
pub(crate) fn hook_context_from_manifest(
    instance_id: &str,
    manifest: &GameInstanceManifest,
    definition: &GameDefinition,
) -> agora_game_api::GameContext {
    let runtime = manifest
        .runtime_identity
        .clone()
        .or_else(|| match &manifest.base {
            BaseReference::Pinned { runtime, .. } => Some(runtime.clone()),
            BaseReference::Unpinned { .. } => None,
        })
        .unwrap_or_else(|| RuntimeIdentity {
            game: definition.id.clone(),
            store: StoreId::direct(),
            version: String::new(),
            build: None,
        });
    agora_game_api::GameContext {
        instance: instance_id.to_string(),
        runtime,
        base: Some(manifest.base.clone()),
        frameworks: manifest.frameworks.clone(),
        layers: manifest.layers.clone(),
        load_order: agora_game_api::LoadOrder::default(),
        settings: std::collections::BTreeMap::new(),
    }
}

/// List all generic game instances ordered by last launched, then created.
pub fn list(ctx: &Ctx) -> Result<Vec<GameInstanceRecord>, InstanceError> {
    let db_path = ctx.paths.local_state_db();
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let conn = ctx.db().map_err(|e| InstanceError::Other(e.to_string()))?;
    let mut stmt = match conn.prepare(
        "SELECT instances.instance_id, instances.game, instances.name,
                game_instance_bases.base_json, instances.created_at, instances.last_launched_at
           FROM instances
           JOIN game_instance_bases
             ON game_instance_bases.instance_id = instances.instance_id
          ORDER BY COALESCE(instances.last_played_at, instances.last_launched_at) DESC NULLS LAST,
                   instances.created_at DESC",
    ) {
        Ok(stmt) => stmt,
        Err(_) => return Ok(Vec::new()),
    };
    let rows = stmt.query_map([], |row| {
        let instance_id: String = row.get(0)?;
        let game_str: String = row.get(1)?;
        let name: String = row.get(2)?;
        let base_json: String = row.get(3)?;
        let created_at: String = row.get(4)?;
        let last_launched_at: Option<String> = row.get(5)?;
        Ok((
            instance_id,
            game_str,
            name,
            base_json,
            created_at,
            last_launched_at,
        ))
    })?;
    let mut records = Vec::new();
    for row in rows {
        let (instance_id, game_str, name, base_json, created_at, last_launched_at) = row?;
        let base: BaseReference = serde_json::from_str(&base_json)?;
        let game = GameId::new(&game_str)
            .map_err(|e| InstanceError::Other(format!("invalid game id in db: {e}")))?;
        records.push(GameInstanceRecord {
            instance_id,
            game,
            name,
            base,
            created_at,
            last_launched_at,
            build_outcome: None,
        });
    }
    Ok(records)
}

/// Whether an instance ID belongs to a Minecraft instance.
pub fn is_minecraft_instance(ctx: &Ctx, id: &str) -> bool {
    let db_path = ctx.paths.local_state_db();
    if !db_path.exists() {
        return false;
    }
    let Ok(conn) = ctx.db() else {
        return false;
    };
    conn.query_row(
        "SELECT 1 FROM minecraft_instances WHERE instance_id = ?1",
        [id],
        |_| Ok(()),
    )
    .is_ok()
}

pub(crate) fn recorded_store(manifest: &GameInstanceManifest) -> Option<agora_game_api::StoreId> {
    match &manifest.base {
        BaseReference::Pinned { runtime, .. } => Some(runtime.store.clone()),
        BaseReference::Unpinned { .. } => manifest
            .runtime_identity
            .as_ref()
            .map(|runtime| runtime.store.clone()),
    }
}

/// An exact Steam library match takes precedence over marker evidence. Two Steam apps claiming
/// the directory still agree on the store; the hand-off resolves the app separately.
pub fn effective_store(
    ctx: &Ctx,
    game: &GameId,
    recorded: &agora_game_api::StoreId,
    source: &Path,
) -> crate::error::LauncherResult<agora_game_api::StoreId> {
    use crate::game_discovery::steam;
    use agora_game_api::StoreId;
    if *recorded != StoreId::direct() {
        return Ok(recorded.clone());
    }
    let roots = steam::roots::active(&ctx.paths)?;
    if !matches!(steam::adapter::app_at(&roots, source, None), Ok(None)) {
        return Ok(StoreId::steam());
    }
    Ok(store_from_markers(ctx, game, source).unwrap_or_else(|| recorded.clone()))
}

fn marker_stores<'a>(
    ctx: &'a Ctx,
    game: &GameId,
) -> impl Iterator<Item = &'a agora_game_api::StoreIdentifier> {
    ctx.games
        .game(game)
        .into_iter()
        .flat_map(|definition| &definition.stores)
        .filter(|entry| !entry.install_markers.is_empty())
}

fn store_from_markers(ctx: &Ctx, game: &GameId, source: &Path) -> Option<agora_game_api::StoreId> {
    use agora_game_api::probe::Probe;
    let mut matched = None;
    for entry in marker_stores(ctx, game) {
        let mut all_present = true;
        for marker in &entry.install_markers {
            match ctx.test_seams.probe_path(&source.join(marker.as_str())) {
                Probe::Present(_) => {}
                Probe::Absent => all_present = false,
                Probe::CantTell(_) => return None,
            }
        }
        if all_present {
            if matched.is_some_and(|store| store != &entry.store) {
                return None;
            }
            matched = Some(&entry.store);
        }
    }
    matched.cloned()
}

pub(crate) fn effective_instance_store(
    ctx: &Ctx,
    manifest: &GameInstanceManifest,
) -> Result<Option<agora_game_api::StoreId>, InstanceError> {
    let store = recorded_store(manifest);
    if let Some(recorded) = &store {
        if *recorded == agora_game_api::StoreId::direct() {
            // Keep the recorded identity when the source is unavailable, e.g. an unplugged drive.
            if let Ok((source, _)) = crate::game_wrap::instance_install(ctx, manifest) {
                return effective_store(ctx, &manifest.game, recorded, &source)
                    .map(Some)
                    .map_err(|error| InstanceError::Other(error.to_string()));
            }
        }
    }
    Ok(store)
}

/// A stop or liveness query uses an existing journal's store even if the library was moved or
/// the session predates store resolution. New sessions use the effective store.
pub fn session_store(
    ctx: &Ctx,
    manifest: &GameInstanceManifest,
) -> Result<Option<agora_game_api::StoreId>, InstanceError> {
    if let Some(store) = journal_store(ctx, manifest)? {
        return Ok(Some(store));
    }
    effective_instance_store(ctx, manifest)
}

fn journal_store(
    ctx: &Ctx,
    manifest: &GameInstanceManifest,
) -> Result<Option<StoreId>, InstanceError> {
    if recorded_store(manifest) != Some(StoreId::direct()) {
        return Ok(None);
    }
    let known = [StoreId::direct(), StoreId::steam()];
    let marker_stores = marker_stores(ctx, &manifest.game)
        .map(|entry| &entry.store)
        .filter(|store| !known.contains(store));
    let mut recoverable = None;
    for store in known.iter().chain(marker_stores) {
        if let Some(session) = crate::game_user_files::status(ctx, &manifest.game, store)?
            .filter(|session| session.instance == manifest.instance_id)
        {
            if session.running {
                return Ok(Some(store.clone()));
            }
            recoverable.get_or_insert_with(|| store.clone());
        }
    }
    Ok(recoverable)
}

/// The Proton prefix an instance's game runs in, when it is a Steam game on Linux whose prefix
/// exists. `None` on every other platform, for another store, or for a native Linux game: a
/// caller must then use the normal user folders.
pub fn proton_prefix(ctx: &Ctx, id: &str) -> Option<PathBuf> {
    proton_prefix_checked(ctx, id).ok().flatten()
}

/// [`proton_prefix`], but a prefix that cannot be resolved is an error rather than "no prefix".
pub fn proton_prefix_checked(ctx: &Ctx, id: &str) -> Result<Option<PathBuf>, InstanceError> {
    proton_prefix_with_store(ctx, id, None)
}

/// Use the store already selected for this swap or recorded by its journal, even if the source
/// install's store evidence changed after the session started.
pub(crate) fn proton_prefix_for_store_checked(
    ctx: &Ctx,
    id: &str,
    store: &StoreId,
) -> Result<Option<PathBuf>, InstanceError> {
    proton_prefix_with_store(ctx, id, Some(store))
}

fn proton_prefix_with_store(
    ctx: &Ctx,
    id: &str,
    session_store: Option<&StoreId>,
) -> Result<Option<PathBuf>, InstanceError> {
    if session_store.is_some_and(|store| *store != StoreId::steam()) {
        return Ok(None);
    }
    if let Some(prefix) = ctx.test_seams.proton_prefix() {
        return Ok(Some(prefix));
    }
    if !cfg!(target_os = "linux") {
        return Ok(None);
    }
    // A Steam launch that ran in a prefix the player set in the launch options: that is where the
    // game's files are, and the wrapper locked and mounted the same one. A recorded prefix that
    // can no longer be used is an error, never a fall back to the library's other prefix.
    if let Some(prefix) =
        crate::game_wrap::recorded_steam_prefix(ctx, id).map_err(InstanceError::Other)?
    {
        return Ok(Some(prefix));
    }
    let manifest = match get_manifest(ctx, id) {
        Ok(manifest) => manifest,
        // No instance record is not a Proton-prefix failure; callers that need the instance
        // report it themselves.
        Err(InstanceError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let (location, product, recorded) = match &manifest.base {
        BaseReference::Pinned { id: base_id, .. } => {
            let text = std::fs::read_to_string(ctx.paths.base_manifest_path(base_id)).map_err(|e| {
                InstanceError::Other(format!(
                    "the base record for '{base_id}' could not be read, so the Proton prefix could not be found: {e}"
                ))
            })?;
            let base: crate::game_base::BaseManifest = serde_json::from_str(&text).map_err(|e| {
                InstanceError::Other(format!(
                    "the base record for '{base_id}' could not be read, so the Proton prefix could not be found: {e}"
                ))
            })?;
            let product = base
                .source_product
                .filter(|_| base.source_install.as_str().starts_with("steam:"));
            (base.source_location, product, base.runtime.store)
        }
        BaseReference::Unpinned { install, .. } => {
            let (store, product) = install.as_str().split_once(':').ok_or_else(|| {
                InstanceError::Other(format!(
                    "the install id '{}' does not name a store, so the Proton prefix could not be found",
                    install.as_str()
                ))
            })?;
            let report = crate::game_discovery::discover_with_folders(&ctx.paths);
            let Some(found) = report.install_for_id(&ctx.paths, install) else {
                return Ok(None);
            };
            (
                found.location,
                (store == "steam").then(|| product.to_string()),
                found.store,
            )
        }
    };
    let store = match session_store {
        Some(store) => store.clone(),
        None => match journal_store(ctx, &manifest)? {
            Some(store) => store,
            None => effective_store(ctx, &manifest.game, &recorded, &location)
                .map_err(|error| InstanceError::Other(error.to_string()))?,
        },
    };
    resolve_proton_prefix(ctx, location, product, &store)
}

fn resolve_proton_prefix(
    ctx: &Ctx,
    location: PathBuf,
    product: Option<String>,
    store: &StoreId,
) -> Result<Option<PathBuf>, InstanceError> {
    if *store != StoreId::steam() {
        return Ok(None);
    }
    let (location, product) = match product {
        Some(product) => (location, product),
        None => {
            let roots = crate::game_discovery::steam::roots::active(&ctx.paths)
                .map_err(|error| InstanceError::Other(error.to_string()))?;
            let Some(app) = crate::game_discovery::steam::adapter::app_at(&roots, &location, None)
                .map_err(InstanceError::Other)?
            else {
                return Ok(None);
            };
            (app.location, app.app_id)
        }
    };
    crate::game_discovery::steam::proton_prefix_checked(&location, &product)
        .map_err(InstanceError::Other)
}

/// Resolve the prefix for a new instance before its base and manifest are written.
pub(crate) fn proton_prefix_for_install(
    ctx: &Ctx,
    location: &Path,
    install_id: &str,
    store: &StoreId,
) -> Result<Option<PathBuf>, InstanceError> {
    if *store != StoreId::steam() {
        return Ok(None);
    }
    if let Some(prefix) = ctx.test_seams.proton_prefix() {
        return Ok(Some(prefix));
    }
    if !cfg!(target_os = "linux") {
        return Ok(None);
    }
    let product = install_id.strip_prefix("steam:").map(str::to_owned);
    resolve_proton_prefix(ctx, location.to_path_buf(), product, store)
}

/// Delete a generic game instance, moving its folder to Recently deleted so it can be restored.
/// Refuses Minecraft instances and folders outside `<instances_root>`.
pub fn delete(ctx: &Ctx, id: &str) -> Result<DeleteOutcome, InstanceError> {
    delete_with_options(ctx, id, DeleteOptions::default())
}

/// [`delete`] with the caller's answer for a base record that cannot be read.
pub fn delete_with_options(
    ctx: &Ctx,
    id: &str,
    options: DeleteOptions,
) -> Result<DeleteOutcome, InstanceError> {
    admit(ctx)?;
    // A delete changes the instance's records and folders, so it takes the same lock as every other
    // writer. While it is held nothing can deploy or launch the instance out from under it. A tool
    // run holds it for its whole run, so that case fails fast instead of waiting out the timeout.
    let resource = crate::lock_manager::LockResource::Instance(id.to_string());
    if ctx
        .lock_manager
        .current_operation(&resource)
        .is_some_and(|operation| operation.starts_with("tool-"))
    {
        return Err(InstanceError::Other(format!(
            "a tool is running for instance '{id}'; wait for it to finish, then try again"
        )));
    }
    let _guard = match may_mutate(ctx, id, "delete") {
        MayMutate::Yes(guard) => guard,
        MayMutate::Busy {
            cause: BusyCause::Game,
            ..
        } => return Err(InstanceError::Running(id.to_string())),
        MayMutate::Busy { error, .. } | MayMutate::CantTell { error } => {
            return Err(InstanceError::Other(error.to_string()))
        }
    };

    let conn = ctx.db().map_err(|e| InstanceError::Other(e.to_string()))?;

    // Refuse an id that has Minecraft columns beside it (a Minecraft instance)
    let in_mc = conn
        .query_row(
            "SELECT 1 FROM minecraft_instances WHERE instance_id = ?1",
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if in_mc {
        return Err(InstanceError::MinecraftInstance(id.to_string()));
    }

    // Check if it has a base record (a game instance, not a Minecraft one)
    let base_json: String = match conn.query_row(
        "SELECT base_json FROM game_instance_bases WHERE instance_id = ?1",
        [id],
        |row| row.get(0),
    ) {
        Ok(json) => json,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return Err(InstanceError::NotFound(id.to_string()));
        }
        Err(e) => return Err(e.into()),
    };
    let base_ref: BaseReference = serde_json::from_str(&base_json)?;

    let instance_dir = ctx
        .paths
        .instance_dir(id)
        .map_err(|e| InstanceError::InvalidId(id.to_string(), e.to_string()))?;
    if instance_dir.parent() != Some(&ctx.paths.instances_root()) {
        return Err(InstanceError::InvalidInstanceDir(instance_dir));
    }

    // The instance's deployed folder is Agora's and is rebuilt on demand, but the game may have
    // written into it. Take it down as a launch end does: harvest those changes first, and refuse
    // (changing nothing) when that cannot run. A game still running from it is refused there.
    let mut base_unreadable = false;
    let deployment_folder = match crate::game_deploy::deployment_dir(ctx, id) {
        Ok(deployed) => deployed.and_then(|game| game.parent().map(std::path::Path::to_path_buf)),
        Err(crate::game_deploy::DeployError::UnreadableBaseManifest(_))
            if options.force_unreadable_base =>
        {
            base_unreadable = true;
            None
        }
        Err(error) => return Err(error.into()),
    };
    // A recoverable delete must get the locations lock before harvesting or moving a farm.
    // Harvest can update the instance's files and needs the live path until the rename.
    let locations = options
        .recoverable
        .then(|| trash::try_lock_locations(ctx, "delete"))
        .transpose()?;
    // Without the record the farm cannot be checked or harvested. It is left alone, and named.
    let left_in_place = if base_unreadable {
        match find_instance_deployment_folder(&ctx.paths, id)? {
            Some(folder) => Some(move_orphaned_deployment(&folder, id)?),
            None => None,
        }
    } else {
        None
    };
    if instance_dir.join("instance_manifest.json").exists() && !base_unreadable {
        // The instance is going, so the harvest is the last thing that reads its farm: a folder
        // inside it that points somewhere else stops the deletion rather than being followed.
        crate::game_deploy::undeploy_locked(
            ctx,
            &_guard,
            crate::game_deploy::RedirectedFolders::Refuse,
        )?;
    }
    // What is left is the empty folder Agora made for the farm; the instance is going, so it does.
    if let Some(folder) = deployment_folder {
        if folder.is_dir() {
            let _ = std::fs::remove_dir(&folder);
        }
    }

    if options.recoverable {
        // Move the folder into Agora's own holding area before the row goes, so a crash leaves
        // either a restorable entry or a live instance, never a row with no files.
        let row = trash::read_row(&conn, id)?;
        let load_order_rules = trash::read_load_order_rules(&conn, id)?;
        let entry = if instance_dir.exists() {
            let entry = trash::stash_locked(
                &ctx.paths.recently_deleted_games_root(),
                row,
                load_order_rules,
                &instance_dir,
                chrono::DateTime::<chrono::Utc>::from(ctx.clock.now()),
            )?;
            drop(locations);
            if let Err(error) = conn.execute("DELETE FROM instances WHERE instance_id = ?1", [id]) {
                if let Err(rollback) = trash::undo_stash(ctx, &entry, &instance_dir) {
                    eprintln!("could not roll back the move to Recently deleted: {rollback}");
                }
                return Err(error.into());
            }
            Some(entry)
        } else {
            // A row whose folder is already gone has nothing to recover.
            drop(locations);
            conn.execute("DELETE FROM instances WHERE instance_id = ?1", [id])?;
            None
        };
        if let BaseReference::Pinned { id: base_id, .. } = &base_ref {
            let _ = crate::game_tool_copy::remove_deleted_instance_copy(ctx, id, base_id);
        }
        return Ok(DeleteOutcome {
            instance_id: id.to_string(),
            // The base stays while the instance is restorable: suggesting its removal would break
            // a later restore.
            orphaned_base: None,
            left_in_place,
            trash_entry_id: entry.map(|entry| entry.entry_id),
        });
    }

    // The row goes first: a folder left behind by a failed removal is inert,
    // while a row whose folder is gone is a broken instance.
    conn.execute("DELETE FROM instances WHERE instance_id = ?1", [id])?;
    // The instance's kept copy of Data goes with it (MASTER_SPEC §26.9). A folder the copy's marker does
    // not name is left in place, and the deletion still succeeds.
    if let BaseReference::Pinned { id: base_id, .. } = &base_ref {
        let _ = crate::game_tool_copy::remove_deleted_instance_copy(ctx, id, base_id);
    }
    if instance_dir.exists() {
        std::fs::remove_dir_all(&instance_dir)?;
    }

    let orphaned_base = if let BaseReference::Pinned { id: base_id, .. } = base_ref {
        // Only suggest removing the base when we can tell nothing pins it.
        let unused = crate::game_base::instances_pinning_base(&ctx.paths, &base_id)
            .map(|pinning| pinning.is_empty())
            .unwrap_or(false);
        if unused {
            Some(base_id)
        } else {
            None
        }
    } else {
        None
    };

    Ok(DeleteOutcome {
        instance_id: id.to_string(),
        orphaned_base,
        left_in_place,
        trash_entry_id: None,
    })
}

/// Remove an instance and its folder for good, without a Recently deleted entry. For rollbacks of
/// something Agora itself just made; a player's delete is recoverable.
pub fn delete_permanently(ctx: &Ctx, id: &str) -> Result<DeleteOutcome, InstanceError> {
    delete_with_options(
        ctx,
        id,
        DeleteOptions {
            force_unreadable_base: false,
            recoverable: false,
        },
    )
}

/// The deployment folder Agora would have made for `id`, searched across the base roots it knows,
/// when the instance's own record cannot say where its base is.
///
/// A deployment folder is named after a short form of the instance id; one an earlier release made
/// is still named after the whole id until a deploy renames it, so both names are looked for. A
/// folder that says which instance it belongs to is recognized wherever it is.
fn find_instance_deployment_folder(
    paths: &AppPaths,
    id: &str,
) -> Result<Option<PathBuf>, InstanceError> {
    let roots = crate::game_base::known_base_roots(paths)?;
    let expected: Vec<PathBuf> = roots
        .iter()
        .map(|root| crate::game_deploy::deployment_folder(root, id))
        .filter(|folder| folder.is_dir())
        .collect();
    if let Some(folder) = expected.into_iter().next() {
        return Ok(Some(folder));
    }
    for root in roots {
        let deployments = root.join("deployments");
        let Ok(read) = std::fs::read_dir(&deployments) else {
            continue;
        };
        for entry in read.flatten() {
            let folder = entry.path();
            if folder.is_dir()
                && crate::game_deploy::deployment_owner(&folder).as_deref() == Some(id)
            {
                return Ok(Some(folder));
            }
        }
    }
    Ok(None)
}

/// Move a deployment folder Agora cannot prove is the instance's out of the instance-id space, so
/// a later instance created with the same id cannot inherit it. The folder is kept under the base
/// root's `orphaned-deployments`, named with the time it was set aside.
fn move_orphaned_deployment(folder: &Path, id: &str) -> Result<PathBuf, InstanceError> {
    let bases_root = folder
        .parent()
        .and_then(std::path::Path::parent)
        .ok_or_else(|| {
            InstanceError::Other(format!(
                "cannot tell where to keep the deployed folder '{}'",
                folder.display()
            ))
        })?;
    let orphaned = bases_root.join("orphaned-deployments");
    std::fs::create_dir_all(&orphaned)?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let unique = uuid::Uuid::new_v4().simple();
    let destination = orphaned.join(format!("{id}-{stamp}-{unique}"));
    std::fs::rename(folder, &destination).map_err(|error| {
        InstanceError::Other(format!(
            "the deployed folder '{}' could not be moved aside, so the instance was kept: {error}",
            folder.display()
        ))
    })?;
    Ok(destination)
}

/// Update `last_launched_at` timestamp for a game instance.
pub fn record_launch(ctx: &Ctx, id: &str) -> Result<(), InstanceError> {
    let conn = ctx.db().map_err(|e| InstanceError::Other(e.to_string()))?;
    let count = conn.execute(
        "UPDATE instances SET last_launched_at = datetime('now') WHERE instance_id = ?1",
        [id],
    )?;
    if count == 0 {
        return Err(InstanceError::NotFound(id.to_string()));
    }
    Ok(())
}

/// Give a generic game instance a new name, in the list and in its manifest. The id never changes.
pub fn rename(ctx: &Ctx, id: &str, name: &str) -> Result<(), InstanceError> {
    admit(ctx)?;
    let name = name.trim();
    if name.is_empty() {
        return Err(InstanceError::Other("Give the instance a name.".into()));
    }
    // The manifest is rewritten whole, so this takes the same guard every other writer of it
    // takes: a deploy or a delete in flight is waited for rather than overwritten, and a game
    // that is using the instance is refused.
    let _guard = match may_mutate(ctx, id, "rename") {
        MayMutate::Yes(guard) => guard,
        MayMutate::Busy {
            cause: BusyCause::Game,
            ..
        } => return Err(InstanceError::Running(id.to_string())),
        MayMutate::Busy { error, .. } | MayMutate::CantTell { error } => {
            return Err(InstanceError::Other(error.to_string()))
        }
    };
    let conn = ctx.db().map_err(|e| InstanceError::Other(e.to_string()))?;
    // The manifest is updated first: a row renamed over an unreadable manifest would be a
    // half-renamed instance. A failed row update puts the manifest back.
    let mut manifest = get_manifest(ctx, id)?;
    let previous = manifest.name.clone();
    manifest.name = name.to_string();
    crate::game_deploy::write_instance_manifest_atomic(ctx, id, &manifest)?;
    let count = conn.execute(
        "UPDATE instances SET name = ?1 WHERE instance_id = ?2",
        [name, id],
    )?;
    if count == 0 {
        manifest.name = previous;
        let _ = crate::game_deploy::write_instance_manifest_atomic(ctx, id, &manifest);
        return Err(InstanceError::NotFound(id.to_string()));
    }
    Ok(())
}

/// How long the player has spent in an instance, and when it last ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayStats {
    pub total_play_ms: i64,
    pub last_played_at: Option<String>,
}

/// The instance's recorded play time and last session end.
pub fn play_stats(ctx: &Ctx, id: &str) -> Result<PlayStats, InstanceError> {
    let conn = ctx.db().map_err(|e| InstanceError::Other(e.to_string()))?;
    conn.query_row(
        "SELECT total_play_ms, last_played_at FROM instances WHERE instance_id = ?1",
        [id],
        |row| {
            Ok(PlayStats {
                total_play_ms: row.get(0)?,
                last_played_at: row.get(1)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| InstanceError::NotFound(id.to_string()))
}

/// Add one session to an instance's play time, ending now. A session that started in the future
/// (a clock jump) adds nothing rather than a negative total.
pub fn record_play_time(
    ctx: &Ctx,
    id: &str,
    started_at: chrono::DateTime<chrono::Utc>,
) -> Result<PlayStats, InstanceError> {
    let now = chrono::DateTime::<chrono::Utc>::from(ctx.clock.now());
    let elapsed = (now - started_at).num_milliseconds().max(0);
    let conn = ctx.db().map_err(|e| InstanceError::Other(e.to_string()))?;
    let count = conn.execute(
        "UPDATE instances
            SET total_play_ms = total_play_ms + ?1,
                last_played_at = ?2
          WHERE instance_id = ?3",
        rusqlite::params![elapsed, now.format("%Y-%m-%d %H:%M:%S").to_string(), id],
    )?;
    if count == 0 {
        return Err(InstanceError::NotFound(id.to_string()));
    }
    play_stats(ctx, id)
}

/// What a launch does when the virtual file system (rung 1) cannot start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VfsFailure {
    /// Report it as [`InstanceError::VfsUnavailable`], whether or not the rung was chosen, and
    /// launch nothing: the caller asks the user whether to try the next rung.
    #[default]
    Ask,
    /// The user said yes in advance: step down to the next rung and announce it in the launch's
    /// `notice`, even for a rung they chose.
    FallBack,
}

/// What to do with a tool that should run before the launch (MASTER_SPEC §30.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeforeLaunchAnswer {
    /// Run it before the launch.
    Run,
    /// Leave it and launch anyway. The launch log records the choice.
    LaunchAnyway,
}

/// How a caller answers the tools a launch needs (MASTER_SPEC §30.12). Every answer still lets the
/// launch happen: a protection always has an override.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BeforeLaunchChoice {
    /// The non-interactive default: run a `run`-mode tool, and leave an `ask`-mode one unrun
    /// (never run unasked).
    #[default]
    Run,
    /// Launch anyway for every needed tool (the CLI's `--skip-before-launch`).
    Skip,
    /// Do not answer here: return [`InstanceError::BeforeLaunchNeeded`] so the caller can ask.
    Ask,
    /// The player's answer per tool id.
    Answers(std::collections::BTreeMap<String, BeforeLaunchAnswer>),
}

/// Choices for one launch.
#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    /// Launch even if the base fails verification.
    pub launch_anyway: bool,
    /// Skip the game's launch alternatives (a framework's loader, for example) and start the
    /// recipe's own executable.
    pub plain: bool,
    /// Use this deployment rung for this launch only, instead of the instance's own choice.
    pub deployment: Option<DeployMode>,
    /// What to do if the virtual file system cannot start. Asks by default.
    pub on_vfs_failure: VfsFailure,
    /// What to do when a folder inside the instance or its deployed farm points somewhere else.
    /// Refuses the deploy by default; `Skip` leaves those files alone and names them.
    pub redirects: crate::game_deploy::RedirectedFolders,
    /// How the tools a launch needs are answered (MASTER_SPEC §30.12).
    pub before_launch: BeforeLaunchChoice,
}

/// The rung a game definition starts from when nobody has chosen one (MASTER_SPEC §26.5).
///
/// Both `VirtualFileSystem` and `Redirect` default to `DeployMode::Virtual` (there is no
/// Redirect backend yet; until there is, the VFS is the rung that never refuses a write).
fn default_deploy_mode(definition: &GameDefinition) -> DeployMode {
    match definition.deployment {
        DeploymentStrategy::VirtualFileSystem | DeploymentStrategy::Redirect => DeployMode::Virtual,
    }
}

/// The deployment mode whose visible files a launch of this instance would judge, as launch
/// picks it: the instance's own choice or the game's default when it deploys, and the mode the
/// instance would use if it is not deployed at all (the same files, with nothing on top).
pub(crate) fn visible_mode(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
) -> Result<DeployMode, InstanceError> {
    let manifest = get_manifest(ctx, id)?;
    Ok(
        deploys_on_launch(&manifest, definition, manifest.deployment)
            .unwrap_or_else(|| default_deploy_mode(definition)),
    )
}

fn vfs_fallback_notice(reason: &str, next: DeployMode) -> String {
    format!(
        "the virtual file system could not start: {reason}; running from {} instead",
        next.plain_name()
    )
}

/// The rung `FallBack` steps down to, with the notice that says so.
struct StepDown {
    mode: DeployMode,
    notice: String,
}

/// The virtual file system cannot start: with `Ask`, the error to report; with `FallBack`, the
/// rung to run from instead.
fn step_down(id: &str, options: &LaunchOptions, reason: String) -> Result<StepDown, InstanceError> {
    let next = DeployMode::Virtual.next_fallback();
    match (options.on_vfs_failure, next) {
        (VfsFailure::FallBack, Some(mode)) => Ok(StepDown {
            mode,
            notice: vfs_fallback_notice(&reason, mode),
        }),
        _ => Err(InstanceError::VfsUnavailable {
            instance_id: id.to_string(),
            reason,
            next,
        }),
    }
}

/// How an instance with deployed content will be run.
struct Rung {
    mode: DeployMode,
    /// The user chose it (it is not the game's default).
    chosen: bool,
    /// `agora_vfs.dll`, when `mode` is `Virtual`.
    vfs_dll: Option<PathBuf>,
    notice: Option<String>,
}

/// The mode `agora games instance deploy` builds: `requested`, else the instance's own choice,
/// else what a launch would run (the game's default, stepping down to links when the virtual
/// file system's DLL cannot be found).
pub fn deploy_mode_for(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    requested: Option<DeployMode>,
    launcher: &dyn Launcher,
) -> Result<DeployMode, InstanceError> {
    if let Some(mode) = requested.or(get_manifest(ctx, id)?.deployment) {
        return Ok(mode);
    }
    Ok(match default_deploy_mode(definition) {
        DeployMode::Virtual if launcher.locate_vfs_dll().is_err() => DeployMode::Links,
        mode => mode,
    })
}

/// The rung a launch of this pinned instance deploys on, or `None` when it runs from its base with
/// nothing deployed. `chosen` is the launch's own override, else the instance's choice.
///
/// A game that needs the virtual file system runs under it even with nothing deployed on top of
/// its base: on a linked base only the VFS keeps its writes out of the store install. Other games
/// with no content run from their base, unless the user chose a rung.
fn deploys_on_launch(
    manifest: &GameInstanceManifest,
    definition: &GameDefinition,
    chosen: Option<DeployMode>,
) -> Option<DeployMode> {
    let has_deployment_layers = manifest.layers.iter().any(|l| {
        (matches!(l.source, agora_game_api::LayerSource::Content { .. }) && l.enabled)
            || (matches!(l.source, agora_game_api::LayerSource::Generated { .. }) && l.enabled)
            || matches!(l.source, agora_game_api::LayerSource::Writable { .. })
    });
    if has_deployment_layers
        || chosen.is_some()
        || default_deploy_mode(definition) == DeployMode::Virtual
    {
        Some(chosen.unwrap_or_else(|| default_deploy_mode(definition)))
    } else {
        None
    }
}

/// The runtime-file findings a launch of this instance would refuse or carry, computed the way
/// launch computes them, without deploying or starting anything.
///
/// An unpinned instance runs from its install folder with nothing to verify, so it has no
/// findings here, the same as at launch.
pub fn runtime_findings(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
) -> Result<Vec<agora_game_api::RuntimeFileFinding>, InstanceError> {
    Ok(runtime_check(ctx, id, definition)?.findings)
}

/// What one reading of the files the game will see found: the framework rules' findings and passes,
/// and the deployment's over-long paths when the game cannot open them.
struct RuntimeCheck {
    findings: Vec<agora_game_api::RuntimeFileFinding>,
    passes: Vec<agora_game_api::RuntimeFilePass>,
    over_long: Option<crate::deployed_paths::OverLongPaths>,
}

/// The framework findings and passes for a launch of this instance, from one reading of the files
/// the game will see. An unpinned instance has neither.
fn runtime_check(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
) -> Result<RuntimeCheck, InstanceError> {
    let record = get(ctx, id)?.ok_or_else(|| InstanceError::NotFound(id.to_string()))?;
    let BaseReference::Pinned { id: base_id, .. } = record.base else {
        return Ok(RuntimeCheck {
            findings: Vec::new(),
            passes: Vec::new(),
            over_long: None,
        });
    };
    let manifest = get_manifest(ctx, id)?;
    let manifest_path = ctx.paths.base_manifest_path(&base_id);
    if !manifest_path.exists() {
        return Err(InstanceError::BaseNotFound(base_id));
    }
    let content = std::fs::read_to_string(&manifest_path)?;
    let base_manifest: crate::game_base::BaseManifest = serde_json::from_str(&content)?;
    let deployed = deploys_on_launch(&manifest, definition, manifest.deployment);
    let paths: Vec<String> = match deployed {
        Some(mode) => crate::game_deploy::visible_paths(ctx, id, definition, mode)?,
        None => base_manifest.files.iter().map(|f| f.path.clone()).collect(),
    };
    let mut findings =
        crate::game_launch::runtime_findings(definition, &base_manifest.runtime.version, &paths);
    findings.extend(crate::game_frameworks::missing_required_findings(
        ctx,
        definition,
        &paths,
        Some(&crate::game_frameworks::FrameworkRepairSource {
            base_id: &base_id,
            source: &base_manifest.source_location,
        }),
    ));
    // The same measurement the launch makes, so the page and the launch cannot disagree about
    // whether this game can open its own files. An instance that runs from its install folder is
    // not measured: its paths are not the deployment's.
    let over_long = if definition.long_path_aware || deployed.is_none() {
        None
    } else {
        crate::game_deploy::game_folder(ctx, id)?.and_then(|folder| {
            crate::deployed_paths::over_long_paths(&folder, paths.iter().map(String::as_str)).map(
                |mut finding| {
                    // A folder a launch could not rename is what makes these paths long, and the
                    // page says so too rather than sending the player to move the data root.
                    finding.folder_kept_its_old_name =
                        crate::game_deploy::folder_kept_its_old_name(&folder, id);
                    finding
                },
            )
        })
    };
    Ok(RuntimeCheck {
        findings,
        passes: crate::game_launch::runtime_passes(
            definition,
            &base_manifest.runtime.version,
            &paths,
        ),
        over_long,
    })
}

/// A check that ran and passed, in words a page can show. Only checks that actually examined
/// something are here: an empty list means no check applied, never that everything passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassedCheck {
    /// `framework`, `load_order`, `tool` or `base`, the same values as a finding's kind.
    pub kind: &'static str,
    pub title: String,
    pub detail: String,
}

/// The findings `games instance check` and the instance Overview report, from one place so they
/// cannot disagree. An unpinned instance runs from its install folder and has none.
pub struct LaunchChecks {
    pub runtime: Vec<agora_game_api::RuntimeFileFinding>,
    pub load_order: Vec<crate::game_load_order::Finding>,
    pub outputs: Vec<crate::game_tools::OutputFinding>,
    /// Frameworks the instance's catalog mods need and it does not satisfy. A warning, never a
    /// refusal: the user may have installed the mod past exactly this on purpose.
    pub requirements: Vec<crate::catalog_install::RequirementFinding>,
    /// Findings the game's package script reported (MASTER_SPEC §30.12).
    pub diagnostics: Vec<agora_game_api::Diagnostic>,
    /// The checks that ran and passed, for the page to list beside any findings.
    pub passed: Vec<PassedCheck>,
}

/// Which check failed, so each caller keeps the error code it gives that check.
#[derive(Debug, thiserror::Error)]
pub enum LaunchChecksError {
    #[error(transparent)]
    Runtime(#[from] InstanceError),
    #[error(transparent)]
    LoadOrder(#[from] crate::game_load_order::LoadOrderError),
    #[error(transparent)]
    Outputs(#[from] crate::game_tools::ToolError),
}

/// The launch checks of an instance: its framework files, its plugin load order and its tool
/// outputs. A pinned instance's load order and outputs both judge the instance's Links plan, which
/// is planned here once, not once per check and once per generated layer. The framework check's
/// own plan and the Links plan are independent reads, so they are made side by side. The errors
/// keep their order: a framework error is reported before a load-order error.
pub fn launch_checks(
    ctx: &Ctx,
    record: &GameInstanceRecord,
    definition: &GameDefinition,
) -> Result<LaunchChecks, LaunchChecksError> {
    let id = record.instance_id.as_str();
    let pinned = matches!(record.base, BaseReference::Pinned { .. });
    let (runtime, links) = std::thread::scope(|scope| {
        let runtime = scope.spawn(|| runtime_check(ctx, id, definition));
        let links = scope.spawn(|| {
            if pinned {
                crate::game_load_order::plan_for_instance(ctx, id, definition)
            } else {
                Ok(None)
            }
        });
        (join_scoped(runtime), join_scoped(links))
    });
    let RuntimeCheck {
        findings: runtime,
        passes: framework_passes,
        over_long,
    } = runtime?;
    let links = links?;
    // The load order is planned before the hook so a diagnostics hook can see which plugins the
    // game will load. Without it the hook would have to guess "enabled" from the files present.
    let orders = if pinned {
        crate::game_load_order::orders_with_view(ctx, id, definition, links.as_ref())?
    } else {
        Vec::new()
    };
    // A package's script can add findings to the same launch checks the page
    // already shows. A failing hook is reported, never silently dropped.
    let mut diagnostics = diagnostics_for_orders(
        ctx,
        definition,
        hook_context(ctx, record, definition)?,
        &orders,
    );
    add_plugin_mapping_diagnostic(ctx, &get_manifest(ctx, id)?, definition, &mut diagnostics)?;
    if let Some(finding) = &over_long {
        diagnostics.push(finding.diagnostic());
    }
    // The game's own INI rules read the instance's copies, so they apply to a pinned or unpinned
    // instance alike. They are warnings, never a refusal: the player decides.
    diagnostics.extend(crate::game_ini::check_instance_ini(ctx, id, definition));
    if !pinned {
        return Ok(LaunchChecks {
            runtime,
            load_order: Vec::new(),
            outputs: Vec::new(),
            requirements: Vec::new(),
            diagnostics,
            passed: Vec::new(),
        });
    }
    let plugin_count: Option<usize> = if definition.load_orders.is_empty() {
        None
    } else {
        Some(orders.iter().map(|order| order.entries.len()).sum())
    };
    let order_findings: Vec<crate::game_load_order::Finding> = orders
        .iter()
        .flat_map(|order| order.findings.iter().cloned())
        .collect();
    let order_is_clean = order_findings.is_empty();
    // Overlaps and LOOT are checked here, not on a plain list read: the check can afford their
    // run, and the caches they fill are what a plain read shows afterwards. The same function
    // makes the launch's findings, so the two cannot print different lines.
    let load_order =
        crate::game_load_order::instance_findings(ctx, id, definition, &orders, links.as_ref());
    let outputs =
        crate::game_tools::output_findings_with_view(ctx, id, definition, links.as_ref())?;
    let requirements = crate::catalog_install::requirement_findings(ctx, id, definition);
    let mut passed = Vec::new();
    for pass in &framework_passes {
        passed.push(PassedCheck {
            kind: "framework",
            title: pass.rule_name.clone(),
            detail: format!("Found {}, which matches this game version.", pass.expected),
        });
    }
    if let Some(count) = plugin_count {
        if order_is_clean {
            passed.push(PassedCheck {
                kind: "load_order",
                title: "Plugin load order".to_string(),
                detail: format!(
                    "{count} {} in a valid order.",
                    if count == 1 { "plugin" } else { "plugins" }
                ),
            });
        }
    }
    Ok(LaunchChecks {
        runtime,
        load_order,
        outputs,
        requirements,
        diagnostics,
        passed,
    })
}

/// Run the game package's `diagnostics` hook with the instance's load order. `launch_checks` and a
/// launch both call this one function, so the warnings a check prints and a launch prints come from
/// the same place. A failing hook is a reported warning, never a failed check or launch.
pub(crate) fn diagnostics_for_orders(
    ctx: &Ctx,
    definition: &GameDefinition,
    mut context: agora_game_api::GameContext,
    orders: &[crate::game_load_order::LoadOrder],
) -> Vec<agora_game_api::Diagnostic> {
    context.load_order = agora_game_api::LoadOrder {
        entries: orders
            .iter()
            .flat_map(|order| order.entries.iter())
            .map(|entry| agora_game_api::LoadOrderEntry {
                id: entry.name.clone(),
                enabled: entry.active,
                locked: entry.locked,
                present: entry.present,
            })
            .collect(),
        rules: Vec::new(),
    };
    let Some(package) = ctx.games.package_for(&definition.id).cloned() else {
        return Vec::new();
    };
    match crate::game_registry::block_on_hook(package.diagnostics(context)) {
        Ok(diagnostics) => diagnostics,
        Err(error) => vec![agora_game_api::Diagnostic {
            code: "ERR_GAME_HOOK_FAILED".to_string(),
            message: format!(
                "the game's plugin could not run its diagnostics: {}",
                error.message
            ),
            severity: agora_game_api::DiagnosticSeverity::Warning,
            repairs: Vec::new(),
        }],
    }
}

/// The result of a scoped thread. A panic in the thread is raised again here, not turned into a
/// value.
fn join_scoped<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    handle
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Answer the tools a launch needs (MASTER_SPEC §30.12): run them through the normal tool pipeline,
/// or record that the player chose to launch anyway. A failed run is reported, not swallowed, and
/// the caller may launch anyway with a later answer.
fn answer_before_launch(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    options: &LaunchOptions,
    launcher: &dyn Launcher,
) -> Result<(), InstanceError> {
    let declares_before_launch = ctx
        .games
        .package_for(&definition.id)
        .is_some_and(|package| {
            package
                .definition()
                .tools
                .iter()
                .any(|tool| tool.game == definition.id && tool.before_launch.is_some())
        });
    if !declares_before_launch {
        return Ok(());
    }
    let facts = crate::game_conditions::InstanceFacts::for_instance(ctx, id, definition);
    let mut notes = Vec::new();
    let needs = crate::game_tools::before_launch_needs(ctx, id, definition, &facts, &mut notes)
        .map_err(|e| InstanceError::Other(e.to_string()))?;
    write_launch_notes(ctx, id, &notes)?;
    if needs.is_empty() {
        return Ok(());
    }
    if matches!(options.before_launch, BeforeLaunchChoice::Ask) {
        return Err(InstanceError::BeforeLaunchNeeded {
            instance_id: id.to_string(),
            tools: needs,
        });
    }
    for need in &needs {
        let answer = match &options.before_launch {
            BeforeLaunchChoice::Skip => BeforeLaunchAnswer::LaunchAnyway,
            BeforeLaunchChoice::Run => {
                if need.mode == agora_game_api::BeforeLaunchMode::Run {
                    BeforeLaunchAnswer::Run
                } else {
                    BeforeLaunchAnswer::LaunchAnyway
                }
            }
            BeforeLaunchChoice::Answers(answers) => {
                answers.get(&need.tool).copied().unwrap_or_else(|| {
                    if need.mode == agora_game_api::BeforeLaunchMode::Run {
                        BeforeLaunchAnswer::Run
                    } else {
                        BeforeLaunchAnswer::LaunchAnyway
                    }
                })
            }
            BeforeLaunchChoice::Ask => unreachable!("handled above"),
        };
        match answer {
            BeforeLaunchAnswer::LaunchAnyway => append_launch_log(
                ctx,
                id,
                &format!(
                    "Before launch: {} was not run ({}); the player chose to launch anyway.",
                    need.name, need.reason
                ),
            )?,
            BeforeLaunchAnswer::Run => {
                let tool_id = agora_game_api::ToolId::new(need.tool.clone())
                    .map_err(|e| InstanceError::Other(e.to_string()))?;
                let cancel = crate::event_sink::CancellationToken::new();
                match crate::game_tools::run(
                    ctx,
                    id,
                    definition,
                    &tool_id,
                    crate::game_tools::CaptureMode::Auto,
                    false,
                    launcher,
                    &cancel,
                ) {
                    Ok(outcome) if outcome.promoted => {
                        append_launch_log(ctx, id, &format!("Before launch: ran {}.", need.name))?
                    }
                    Ok(outcome) => {
                        return Err(InstanceError::BeforeLaunchFailed {
                            tool: need.tool.clone(),
                            name: need.name.clone(),
                            message: format!(
                                "its run was discarded (exit code {})",
                                outcome
                                    .exit_code
                                    .map(|code| code.to_string())
                                    .unwrap_or_else(|| "unknown".into())
                            ),
                        })
                    }
                    Err(error) => {
                        return Err(InstanceError::BeforeLaunchFailed {
                            tool: need.tool.clone(),
                            name: need.name.clone(),
                            message: error.to_string(),
                        })
                    }
                }
            }
        }
    }
    Ok(())
}

/// Prepare launch for a generic game instance.
pub fn prepare_launch(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    launch_anyway: bool,
) -> Result<PreparedLaunch, InstanceError> {
    prepare_launch_with_discovery(ctx, id, definition, launch_anyway, &|| {
        crate::game_discovery::discover_with_folders(&ctx.paths)
    })
}

/// Prepare launch with a custom discovery function (used for testing unpinned launches).
pub fn prepare_launch_with_discovery(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    launch_anyway: bool,
    discover_fn: &dyn Fn() -> DiscoveryReport,
) -> Result<PreparedLaunch, InstanceError> {
    prepare_launch_with(
        ctx,
        id,
        definition,
        LaunchOptions {
            launch_anyway,
            plain: false,
            deployment: None,
            on_vfs_failure: VfsFailure::default(),
            redirects: crate::game_deploy::RedirectedFolders::Refuse,
            before_launch: BeforeLaunchChoice::default(),
        },
        discover_fn,
        &SystemLauncher,
    )
}

/// Prepare launch, choosing the deployment rung (MASTER_SPEC §26.5).
///
/// The rung is the launch's override, else the instance's own choice, else the game
/// definition's default. If the virtual file system cannot start, `options.on_vfs_failure`
/// decides: `Ask` returns [`InstanceError::VfsUnavailable`] with the next rung, `FallBack` steps
/// down to it and says so in the result's `notice`.
pub fn prepare_launch_with(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    options: LaunchOptions,
    discover_fn: &dyn Fn() -> DiscoveryReport,
    launcher: &dyn Launcher,
) -> Result<PreparedLaunch, InstanceError> {
    admit(ctx)?;
    let record = get(ctx, id)?.ok_or_else(|| InstanceError::NotFound(id.to_string()))?;
    let manifest = get_manifest(ctx, id)?;
    // A game that ships no launch recipe can ask its package's script for one.
    // The recipe is checked against the instance's view before anything runs.
    let mut definition_owned = definition.clone();
    if definition_owned.launch.is_none() {
        if let Some(package) = ctx.games.package_for(&definition_owned.id).cloned() {
            let context = hook_context(ctx, &record, &definition_owned)?;
            match crate::game_registry::block_on_hook(package.prepare_launch(context)) {
                Ok(Some(recipe)) => {
                    definition_owned.launch = Some(recipe);
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(InstanceError::Other(format!(
                        "the game's plugin could not prepare a launch: {}",
                        error.message
                    )))
                }
            }
        }
    }
    let definition = &definition_owned;

    if matches!(record.base, BaseReference::Pinned { .. }) {
        // A `view` load order is synced before the tools run, so a deploy tool sees the player's
        // list even on the first launch after a mod arrived.
        crate::game_deploy::sync_view_orders(ctx, id, definition, options.redirects)?;
        answer_before_launch(ctx, id, definition, &options, launcher)?;
    }
    let mut prepared = match record.base {
        BaseReference::Pinned { id: base_id, .. } => {
            let chosen = options.deployment.or(manifest.deployment);

            if let Some(wanted) = deploys_on_launch(&manifest, definition, chosen) {
                let rung = match wanted {
                    DeployMode::Virtual => match launcher.locate_vfs_dll() {
                        Ok(dll) => Rung {
                            mode: wanted,
                            chosen: chosen.is_some(),
                            vfs_dll: Some(dll),
                            notice: None,
                        },
                        Err(reason) => {
                            let next = step_down(id, &options, reason)?;
                            Rung {
                                mode: next.mode,
                                chosen: chosen.is_some(),
                                vfs_dll: None,
                                notice: Some(next.notice),
                            }
                        }
                    },
                    mode => Rung {
                        mode,
                        chosen: chosen.is_some(),
                        vfs_dll: None,
                        notice: None,
                    },
                };
                prepare_deployed(ctx, id, definition, &options, &base_id, rung)
            } else {
                let manifest_path = ctx.paths.base_manifest_path(&base_id);
                if !manifest_path.exists() {
                    return Err(InstanceError::BaseNotFound(base_id));
                }
                let content = std::fs::read_to_string(&manifest_path)?;
                let base_manifest: crate::game_base::BaseManifest = serde_json::from_str(&content)?;
                if let Some(recipe) = &definition.launch {
                    crate::game_script::validate_launch_recipe(
                        recipe,
                        &crate::game_script::RecipeRoots {
                            runtime: &base_manifest.location,
                            install: Some(&base_manifest.source_location),
                            base: Some(&base_manifest.location),
                        },
                    )
                    .map_err(InstanceError::Other)?;
                }
                // Layers removed since the last deploy take their plugin lines with them.
                let store = effective_store(
                    ctx,
                    &definition.id,
                    &base_manifest.runtime.store,
                    &base_manifest.source_location,
                )
                .map_err(|error| InstanceError::Other(error.to_string()))?;
                let sync = crate::game_plugins::sync_without_content(ctx, id, definition, &store)?;
                let Some(recipe) = &definition.launch else {
                    return Err(LaunchError::NoRecipe.into());
                };
                let mut notes = Vec::new();
                let mut prepared = if crate::game_launch::needs_instance_facts(
                    definition,
                    recipe,
                    options.plain,
                ) {
                    let facts =
                        crate::game_conditions::InstanceFacts::for_instance(ctx, id, definition);
                    crate::game_launch::prepare_base_launch_with_facts(
                        &base_manifest,
                        definition,
                        options.launch_anyway,
                        options.plain,
                        &facts,
                        &mut notes,
                    )?
                } else {
                    crate::game_launch::prepare_base_launch_with(
                        &base_manifest,
                        definition,
                        options.launch_anyway,
                        options.plain,
                    )?
                };
                let base_paths: Vec<&str> = base_manifest
                    .files
                    .iter()
                    .map(|f| f.path.as_str())
                    .collect();
                prepared.runtime_findings.extend(
                    crate::game_frameworks::missing_required_findings(
                        ctx,
                        definition,
                        &base_paths,
                        Some(&crate::game_frameworks::FrameworkRepairSource {
                            base_id: &base_id,
                            source: &base_manifest.source_location,
                        }),
                    ),
                );
                if let Some(sync) = sync {
                    prepared.diagnostics.extend(
                        sync.warnings
                            .into_iter()
                            .map(crate::game_plugins::sync_diagnostic),
                    );
                }
                write_launch_notes(ctx, id, &notes)?;
                Ok(prepared)
            }
        }
        BaseReference::Unpinned { install, .. } => {
            let has_content = manifest
                .layers
                .iter()
                .any(|l| matches!(l.source, agora_game_api::LayerSource::Content { .. }));
            if has_content {
                return Err(
                    crate::game_deploy::DeployError::UnpinnedInstance(id.to_string()).into(),
                );
            }
            let report = discover_fn();
            let matching = report.install_for_id(&ctx.paths, &install);
            let Some(discovered) = matching else {
                return Err(InstanceError::InstallNotFound(install.to_string()));
            };
            if !discovered.location.is_dir() {
                return Err(InstanceError::InstallDirMissing(
                    discovered.location.clone(),
                ));
            }
            let roots = LaunchRoots {
                runtime: discovered.location.clone(),
                install: Some(discovered.location.clone()),
                base: None,
            };
            if let Some(recipe) = &definition.launch {
                crate::game_script::validate_launch_recipe(
                    recipe,
                    &crate::game_script::RecipeRoots {
                        runtime: &roots.runtime,
                        install: roots.install.as_deref(),
                        base: roots.base.as_deref(),
                    },
                )
                .map_err(InstanceError::Other)?;
            }
            let Some(recipe) = &definition.launch else {
                return Err(LaunchError::NoRecipe.into());
            };
            let mut notes = Vec::new();
            let (mut resolved, alternative) =
                if crate::game_launch::needs_instance_facts(definition, recipe, options.plain) {
                    let facts =
                        crate::game_conditions::InstanceFacts::for_instance(ctx, id, definition);
                    let (mut resolved, recipe_notes) =
                        crate::game_launch::resolve_recipe_with_facts(recipe, &roots, &facts)?;
                    notes.extend(recipe_notes);
                    let alternative = if options.plain {
                        None
                    } else {
                        crate::game_launch::apply_launch_alternative_with_facts(
                            definition,
                            &roots,
                            &mut resolved,
                            &facts,
                            &mut notes,
                        )?
                    };
                    (resolved, alternative)
                } else {
                    let mut resolved = crate::game_launch::resolve_recipe(recipe, &roots)?;
                    let alternative = if options.plain {
                        None
                    } else {
                        crate::game_launch::apply_launch_alternative(
                            definition,
                            &roots,
                            &mut resolved,
                        )?
                    };
                    (resolved, alternative)
                };
            write_launch_notes(ctx, id, &notes)?;
            if discovered.store.as_str() == "steam" {
                let product = definition
                    .stores
                    .iter()
                    .find(|s| s.store == discovered.store)
                    .map(|s| s.product.as_str())
                    .unwrap_or(discovered.product.as_str());
                resolved
                    .env
                    .insert("SteamAppId".to_string(), std::ffi::OsString::from(product));
                resolved
                    .env
                    .insert("SteamGameId".to_string(), std::ffi::OsString::from(product));
            }
            Ok(PreparedLaunch::undeployed(
                resolved,
                Vec::new(),
                alternative,
            ))
        }
    }?;
    add_plugin_mapping_diagnostic(ctx, &manifest, definition, &mut prepared.diagnostics)?;
    // The game's own INI rules read the instance's copies, so they apply to a pinned or unpinned
    // instance alike. A launch already carries the game package's diagnostics over its load order;
    // the INI warnings join them from the same function the check runs.
    prepared
        .diagnostics
        .extend(crate::game_ini::check_instance_ini(ctx, id, definition));
    Ok(prepared)
}

fn add_plugin_mapping_diagnostic(
    ctx: &Ctx,
    manifest: &GameInstanceManifest,
    definition: &GameDefinition,
    diagnostics: &mut Vec<agora_game_api::Diagnostic>,
) -> Result<(), InstanceError> {
    if let Some(message) = plugin_mapping_warning(ctx, manifest, definition)? {
        if !diagnostics.iter().any(|finding| finding.message == message) {
            diagnostics.push(crate::game_plugins::sync_diagnostic(message));
        }
    }
    Ok(())
}

pub(crate) fn plugin_mapping_warning(
    ctx: &Ctx,
    manifest: &GameInstanceManifest,
    definition: &GameDefinition,
) -> Result<Option<String>, InstanceError> {
    if definition.load_orders.is_empty() {
        return Ok(None);
    }
    let store = effective_instance_store(ctx, manifest)?;
    Ok(store.and_then(|store| crate::game_plugins::missing_plugin_mapping(definition, &store)))
}

/// Deploy a pinned instance on `rung` and resolve its launch from the deployed folder.
fn prepare_deployed(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    options: &LaunchOptions,
    base_id: &str,
    rung: Rung,
) -> Result<PreparedLaunch, InstanceError> {
    let manifest_path = ctx.paths.base_manifest_path(base_id);
    if !manifest_path.exists() {
        return Err(InstanceError::BaseNotFound(base_id.to_string()));
    }
    let content = std::fs::read_to_string(&manifest_path)?;
    let base_manifest: crate::game_base::BaseManifest = serde_json::from_str(&content)?;

    // The launch plans the deployment once. The runtime-file check reads that plan before anything
    // is built, so a refused launch leaves nothing newly built, and the build uses the same plan.
    let mut findings = Vec::new();
    let mut over_long: Option<crate::deployed_paths::OverLongPaths> = None;
    let instance_dir = ctx
        .paths
        .instance_dir(id)
        .map_err(|error| InstanceError::InvalidId(id.to_string(), error.to_string()))?;
    let (outcome, deployed) = crate::game_deploy::deploy_checked(
        ctx,
        id,
        definition,
        rung.mode,
        options.redirects,
        |plan, kept_old_name| {
            let visible = crate::game_deploy::visible_paths_of(ctx, id, plan, options.redirects)?;
            let mut runtime = crate::game_launch::runtime_findings(
                definition,
                &base_manifest.runtime.version,
                &visible,
            );
            runtime.extend(crate::game_frameworks::missing_required_findings(
                ctx,
                definition,
                &visible,
                Some(&crate::game_frameworks::FrameworkRepairSource {
                    base_id,
                    source: &base_manifest.source_location,
                }),
            ));
            findings = crate::game_launch::refuse_runtime_mismatch(runtime, options.launch_anyway)?;
            // A game that cannot open a long path is measured before anything is built, so a
            // refused launch leaves the deployment as it was. What the check found stays in the
            // instance folder for the crash answer after a failed run.
            over_long = if definition.long_path_aware {
                None
            } else {
                crate::game_deploy::game_folder(ctx, id)?.and_then(|folder| {
                    crate::deployed_paths::over_long_paths(
                        &folder,
                        visible.iter().map(String::as_str),
                    )
                })
            };
            // A folder that could not be renamed is why these paths are long, so the message the
            // player sees (and the crash answer after a failed run) says to free the folder.
            if let Some(finding) = over_long.as_mut() {
                finding.folder_kept_its_old_name = kept_old_name;
            }
            crate::deployed_paths::write_record(&instance_dir, over_long.as_ref()).map_err(
                |error| {
                    InstanceError::Other(format!(
                        "what the path check found could not be kept: {error}"
                    ))
                },
            )?;
            crate::game_launch::refuse_long_paths(over_long.clone(), options.launch_anyway)?;
            Ok::<(), InstanceError>(())
        },
    )??;

    // The load order reads the Links view of the deployment (the deployed plan itself when it is
    // linked) when the game declares the Creation Engine rules: the only load-order check that
    // plans. Otherwise it needs no plan, and neither do the generated outputs.
    let links_plan;
    let needs_links_view = crate::game_load_order::any_needs_plan(definition);
    let links: Option<&crate::game_deploy::DeploymentPlan> = if !needs_links_view {
        None
    } else if rung.mode == crate::game_deploy::DeployMode::Links {
        Some(&deployed)
    } else {
        links_plan =
            crate::game_deploy::plan(ctx, id, definition, crate::game_deploy::DeployMode::Links)?;
        Some(&links_plan)
    };
    // The deploy has synced the plugin list, so this is the order the game will read. Nothing has
    // been swapped in yet: a refused launch leaves the user's files as they were.
    let orders =
        crate::game_load_order::orders_with_view(ctx, id, definition, links).map_err(|error| {
            InstanceError::Other(format!("cannot check the plugin load order: {error}"))
        })?;
    // The same findings `games instance check` prints, from the same function: each list's own
    // problems, the overlaps pass and LOOT's checks.
    let load_order_findings = crate::game_launch::refuse_load_order(
        crate::game_load_order::instance_findings(ctx, id, definition, &orders, links),
        options.launch_anyway,
    )?;
    // Stale or unknown tool output is a warning: the launch goes on (MASTER_SPEC §26.9).
    let generated_findings =
        crate::game_tools::output_findings_with_view(ctx, id, definition, links)
            .map_err(|e| InstanceError::Other(e.to_string()))?;
    // The same warnings `games instance check` prints, from the same two sources: the game
    // package's diagnostics hook over this launch's order, and the mods' unmet requirements.
    let manifest_for_checks = get_manifest(ctx, id)?;
    let mut diagnostics = diagnostics_for_orders(
        ctx,
        definition,
        hook_context_from_manifest(id, &manifest_for_checks, definition),
        &orders,
    );
    if let Some(sync) = outcome.plugins() {
        diagnostics.extend(
            sync.warnings
                .iter()
                .cloned()
                .map(crate::game_plugins::sync_diagnostic),
        );
    }
    // A deployment the player chose to launch anyway still says what the check found, beside the
    // other launch warnings. The finding is an error, which is what the check told the player.
    if let Some(finding) = &over_long {
        diagnostics.push(finding.diagnostic());
    }
    // What the deploy had to say about the folder itself (an old name it kept, an older copy it
    // left alone) belongs in the launch result too, not only where a deploy was asked for.
    if let Some(note) = outcome.note_diagnostic() {
        diagnostics.push(note);
    }
    let requirements = crate::catalog_install::requirement_findings(ctx, id, definition);

    let game_dir = crate::game_deploy::deployment_dir(ctx, id)?
        .ok_or_else(|| InstanceError::Other("deployed game directory not found".into()))?;

    let ver = crate::game_base::verify_base(
        &base_manifest,
        crate::game_base::VerifyDepth::Quick,
        &|p| definition.is_declared_write(p),
        &|p| definition.is_excluded(p),
    );
    if !ver.problems.is_empty() && !options.launch_anyway {
        return Err(crate::game_launch::LaunchError::BaseDamaged {
            problems: ver.problems,
        }
        .into());
    }
    let warnings = ver.problems;

    let roots = LaunchRoots {
        runtime: game_dir.clone(),
        install: Some(base_manifest.source_location.clone()),
        base: Some(base_manifest.location.clone()),
    };
    if let Some(recipe) = &definition.launch {
        crate::game_script::validate_launch_recipe(
            recipe,
            &crate::game_script::RecipeRoots {
                runtime: &roots.runtime,
                install: roots.install.as_deref(),
                base: roots.base.as_deref(),
            },
        )
        .map_err(InstanceError::Other)?;
    }
    let Some(recipe) = &definition.launch else {
        return Err(LaunchError::NoRecipe.into());
    };
    let mut notes = Vec::new();
    let (mut resolved, alternative) =
        if crate::game_launch::needs_instance_facts(definition, recipe, options.plain) {
            let facts = crate::game_conditions::InstanceFacts::for_instance(ctx, id, definition);
            let (mut resolved, recipe_notes) =
                crate::game_launch::resolve_recipe_with_facts(recipe, &roots, &facts)?;
            notes.extend(recipe_notes);
            let alternative = if options.plain {
                None
            } else {
                crate::game_launch::apply_launch_alternative_with_facts(
                    definition,
                    &roots,
                    &mut resolved,
                    &facts,
                    &mut notes,
                )?
            };
            (resolved, alternative)
        } else {
            let mut resolved = crate::game_launch::resolve_recipe(recipe, &roots)?;
            let alternative = if options.plain {
                None
            } else {
                crate::game_launch::apply_launch_alternative(definition, &roots, &mut resolved)?
            };
            (resolved, alternative)
        };
    write_launch_notes(ctx, id, &notes)?;
    if base_manifest.runtime.store.as_str() == "steam" {
        let product = base_manifest.source_product.as_deref().or_else(|| {
            definition
                .stores
                .iter()
                .find(|s| s.store == base_manifest.runtime.store)
                .map(|s| s.product.as_str())
        });
        if let Some(prod) = product {
            resolved
                .env
                .insert("SteamAppId".to_string(), std::ffi::OsString::from(prod));
            resolved
                .env
                .insert("SteamGameId".to_string(), std::ffi::OsString::from(prod));
        }
    }

    // Under the VFS the farm is mounted over itself and the writable layer is the upper layer.
    let vfs = match rung.vfs_dll {
        Some(dll) => {
            let instance_dir = ctx
                .paths
                .instance_dir(id)
                .map_err(|e| InstanceError::Other(e.to_string()))?;
            Some(crate::game_launch::VfsLaunch {
                dll_x86: Some(crate::game_launch::locate_dll_x86(&dll)),
                dll,
                mount: game_dir.clone(),
                upper: instance_dir.join("writable"),
                lowers: vec![game_dir],
                // A game launch shows no alias: its view is the instance's own folder.
                aliases: Vec::new(),
                config_path: instance_dir.join("vfs").join("config.json"),
                log: instance_dir.join("logs").join("vfs.log"),
            })
        }
        None => None,
    };

    Ok(PreparedLaunch {
        resolved,
        warnings,
        deploy_outcome: Some(outcome),
        deployment: Some(rung.mode),
        deployment_chosen: rung.chosen,
        vfs,
        notice: rung.notice,
        alternative,
        runtime_findings: findings,
        load_order_findings,
        generated_findings,
        diagnostics,
        requirements,
    })
}

/// Start a prepared launch. When it runs under the virtual file system and that cannot start,
/// `options.on_vfs_failure` decides: `Ask` returns [`InstanceError::VfsUnavailable`] (nothing is
/// running; the caller restores whatever it swapped in and may ask the user), `FallBack` deploys
/// the next rung and launches from it, and the returned launch says so.
#[allow(clippy::too_many_arguments)]
pub fn spawn_prepared(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    prepared: PreparedLaunch,
    options: LaunchOptions,
    launcher: &dyn Launcher,
    user_files: Option<(&StoreId, &str)>,
) -> Result<(crate::game_launch::LaunchedGame, PreparedLaunch), InstanceError> {
    let spawn = |prepared: &PreparedLaunch| {
        use crate::instance_runtime::{clear_failed_start, publish_running, publish_starting};

        let lock = ctx
            .lock_manager
            .acquire(
                crate::lock_manager::LockResource::Instance(id.to_string()),
                "spawn-game",
            )
            .map_err(|error| InstanceError::Other(error.to_string()))?;
        let generation = publish_starting(&ctx.paths, id)
            .map_err(|error| InstanceError::Other(error.to_string()))?;
        if let Some((store, launch_id)) = user_files {
            if let Err(error) = crate::game_user_files::mark_spawning_for_launch(
                ctx,
                &definition.id,
                store,
                launch_id,
            ) {
                clear_failed_start(&ctx.paths, id, &generation, &lock)
                    .map_err(|cleanup| InstanceError::Other(format!("{error}; {cleanup}")))?;
                return Err(error.into());
            }
        }
        match launcher.launch(prepared) {
            Ok(launched) => {
                // If this update fails, the Starting lease still prevents unsafe operations.
                let _ = publish_running(&ctx.paths, id, &generation, launched.identity.clone());
                if let Some((store, _)) = user_files {
                    crate::game_user_files::record_launched_process(
                        ctx,
                        id,
                        &definition.id,
                        store,
                        &launched,
                    );
                }
                Ok(launched)
            }
            Err(error @ LaunchError::ProcessCapture(_)) => Err(error.into()),
            Err(error) => {
                clear_failed_start(&ctx.paths, id, &generation, &lock)
                    .map_err(|cleanup| InstanceError::Other(format!("{error}; {cleanup}")))?;
                Err(error.into())
            }
        }
    };
    match spawn(&prepared) {
        Ok(launched) => Ok((launched, prepared)),
        Err(InstanceError::LaunchError(LaunchError::VfsUnavailable { reason })) => {
            let next = step_down(id, &options, reason.clone())?;
            let record = get(ctx, id)?.ok_or_else(|| InstanceError::NotFound(id.to_string()))?;
            let BaseReference::Pinned { id: base_id, .. } = record.base else {
                return Err(LaunchError::VfsUnavailable { reason }.into());
            };
            if let Some((store, launch_id)) = user_files {
                crate::game_user_files::finish_starting_launch(
                    ctx,
                    &definition.id,
                    store,
                    launch_id,
                )?;
            }
            let fallback = prepare_deployed(
                ctx,
                id,
                definition,
                &options,
                &base_id,
                Rung {
                    mode: next.mode,
                    chosen: false,
                    vfs_dll: None,
                    notice: Some(next.notice),
                },
            )?;
            let launched = spawn(&fallback)?;
            Ok((launched, fallback))
        }
        Err(e) => Err(e),
    }
}

/// A spawned game process with its prepared launch and swap context.
pub struct LaunchedInstance {
    pub launched: crate::game_launch::LaunchedGame,
    pub prepared: PreparedLaunch,
    pub store: StoreId,
    pub running_from: PathBuf,
    /// The session ledger row this launch opened (`session_ledger`), when one could be written.
    /// Pass it to [`session::watch_session`] so the end of the session is recorded against it.
    pub session_id: Option<String>,
}

/// Launch a generic game instance: deploy -> swap_in -> spawn.
/// If spawning fails, restores user files immediately.
pub fn launch(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    launch_anyway: bool,
) -> Result<LaunchedInstance, InstanceError> {
    launch_with_discovery(ctx, id, definition, launch_anyway, &|| {
        crate::game_discovery::discover_with_folders(&ctx.paths)
    })
}

/// Launch with a custom discovery function.
pub fn launch_with_discovery(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    launch_anyway: bool,
    discover_fn: &dyn Fn() -> DiscoveryReport,
) -> Result<LaunchedInstance, InstanceError> {
    launch_with(
        ctx,
        id,
        definition,
        LaunchOptions {
            launch_anyway,
            plain: false,
            deployment: None,
            on_vfs_failure: VfsFailure::default(),
            redirects: crate::game_deploy::RedirectedFolders::Refuse,
            before_launch: BeforeLaunchChoice::default(),
        },
        discover_fn,
        &SystemLauncher,
    )
}

/// Launch with explicit options, discovery and launcher.
///
/// Callers with no user to ask refuse a launch alongside a running instance of the same game.
/// Callers with the player's answer use [`launch_with_answer`].
pub fn launch_with(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    options: LaunchOptions,
    discover_fn: &dyn Fn() -> DiscoveryReport,
    launcher: &dyn Launcher,
) -> Result<LaunchedInstance, InstanceError> {
    launch_with_answer(ctx, id, definition, options, false, discover_fn, launcher)
}

/// Refuse when another instance of `definition`'s game has a live session, unless `alongside` is
/// the user's explicit answer.
///
/// Instances of one game share its save folder and its per-user files, so two copies at once can
/// overwrite the other's. Every launch route asks this before it starts anything: Agora's own
/// launch, the Steam hand-off, and the wrapper when it picks an instance. A session whose liveness
/// cannot be told refuses too, since nothing proves it is over.
pub fn check_no_other_instance_running(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    alongside: bool,
) -> Result<(), InstanceError> {
    if alongside {
        return Ok(());
    }
    match crate::instance_runtime::another_live_instance(ctx, id, &definition.id)
        .map_err(InstanceError::Other)?
    {
        Some((instance_id, name)) => Err(InstanceError::AnotherInstanceRunning {
            game: definition.name.clone(),
            instance: name,
            instance_id,
        }),
        None => Ok(()),
    }
}

/// [`launch_with`] with the user's answer to "another instance of this game is running".
#[allow(clippy::too_many_arguments)]
pub fn launch_with_answer(
    ctx: &Ctx,
    id: &str,
    definition: &GameDefinition,
    options: LaunchOptions,
    alongside: bool,
    discover_fn: &dyn Fn() -> DiscoveryReport,
    launcher: &dyn Launcher,
) -> Result<LaunchedInstance, InstanceError> {
    admit(ctx)?;
    let record = get(ctx, id)?.ok_or_else(|| InstanceError::NotFound(id.to_string()))?;
    check_no_other_instance_running(ctx, id, definition, alongside)?;

    // An interrupted tool swap is put back before the launch deploys or swaps anything (MASTER_SPEC §26.9).
    crate::game_tool_swap::recover_game(ctx, definition)
        .map_err(|e| InstanceError::Other(e.to_string()))?;

    // 1. Prepare launch (which performs deployment if needed)
    let prepared =
        prepare_launch_with(ctx, id, definition, options.clone(), discover_fn, launcher)?;

    // The recovery point the session may promote: taken after deployment has
    // settled the instance's state, before anything runs.
    let launch_point =
        crate::game_snapshot::prepare_launch(ctx, id, definition).map_err(InstanceError::Other)?;

    // 2. Determine store and running_from
    let (store, running_from) = match &record.base {
        BaseReference::Pinned { id: base_id, .. } => {
            let manifest_path = ctx.paths.base_manifest_path(base_id);
            if !manifest_path.exists() {
                return Err(InstanceError::BaseNotFound(base_id.clone()));
            }
            let text = std::fs::read_to_string(&manifest_path)?;
            let base_manifest: crate::game_base::BaseManifest = serde_json::from_str(&text)?;
            let store = effective_store(
                ctx,
                &definition.id,
                &base_manifest.runtime.store,
                &base_manifest.source_location,
            )
            .map_err(|error| InstanceError::Other(error.to_string()))?;
            let running_from = if prepared.deploy_outcome.is_some() {
                crate::game_deploy::deployment_dir(ctx, id)?
                    .unwrap_or_else(|| base_manifest.location.clone())
            } else {
                base_manifest.location.clone()
            };
            (store, running_from)
        }
        BaseReference::Unpinned { install, .. } => {
            let report = discover_fn();
            let matching = report.install_for_id(&ctx.paths, install);
            let Some(discovered) = matching else {
                return Err(InstanceError::InstallNotFound(install.to_string()));
            };
            let store =
                effective_store(ctx, &definition.id, &discovered.store, &discovered.location)
                    .map_err(|error| InstanceError::Other(error.to_string()))?;
            (store, discovered.location.clone())
        }
    };

    // 3. Swap in user files
    let _admission = crate::instance_runtime::lock_game_activity(ctx, &definition.id, "launch")
        .map_err(|error| InstanceError::Other(error.to_string()))?;
    check_no_other_instance_running(ctx, id, definition, alongside)?;
    let (swapped, watcher_notice) =
        crate::game_user_files::swap_in_for_launch(ctx, id, definition, &store, &running_from)?;
    let undo_user_files = || {
        let _ = crate::game_user_files::finish_starting_launch(
            ctx,
            &definition.id,
            &store,
            &swapped.launch_id,
        )
        .and_then(|()| crate::game_user_files::restore(ctx, definition, &store));
    };

    // Persist a spawn intent before starting the child: a durable runtime Starting lease (covering
    // games with no user-file mappings too) and, when user files were swapped, the journal's
    // `spawning` mark. If persisting either fails, undo the swap and refuse to launch.
    let lease_generation = match crate::instance_runtime::publish_starting(&ctx.paths, id) {
        Ok(generation) => generation,
        Err(error) => {
            undo_user_files();
            return Err(InstanceError::Other(error.to_string()));
        }
    };
    if swapped.swapped_files > 0 {
        if let Err(error) = crate::game_user_files::mark_spawning_for_launch(
            ctx,
            &definition.id,
            &store,
            &swapped.launch_id,
        ) {
            let _ = crate::instance_runtime::clear(&ctx.paths, id, Some(&lease_generation));
            undo_user_files();
            return Err(error.into());
        }
    }

    // 4. Spawn game process. VFS fallback re-deploys through `prepare_deployed`, which takes
    //    `InstanceGuard::for_mutation`, so clear the unspawned Starting intent first and re-publish
    //    a fresh one before launching the fallback rung.
    let (launched, mut prepared, lease_generation) = {
        let mut current_prepared = prepared;
        let mut current_gen = lease_generation;
        loop {
            match launcher.launch(&current_prepared) {
                Ok(launched) => break (launched, current_prepared, current_gen),
                Err(crate::game_launch::LaunchError::VfsUnavailable { reason }) => {
                    let next = match step_down(id, &options, reason.clone()) {
                        Ok(next) => next,
                        Err(e) => {
                            let _ =
                                crate::instance_runtime::clear(&ctx.paths, id, Some(&current_gen));
                            undo_user_files();
                            return Err(e);
                        }
                    };
                    let BaseReference::Pinned { id: base_id, .. } = &record.base else {
                        let _ = crate::instance_runtime::clear(&ctx.paths, id, Some(&current_gen));
                        undo_user_files();
                        return Err(
                            crate::game_launch::LaunchError::VfsUnavailable { reason }.into()
                        );
                    };
                    let _ = crate::instance_runtime::clear(&ctx.paths, id, Some(&current_gen));
                    if swapped.swapped_files > 0 {
                        if let Err(error) = crate::game_user_files::finish_starting_launch(
                            ctx,
                            &definition.id,
                            &store,
                            &swapped.launch_id,
                        ) {
                            let _ = crate::game_user_files::restore(ctx, definition, &store);
                            return Err(error.into());
                        }
                    }
                    current_prepared = match prepare_deployed(
                        ctx,
                        id,
                        definition,
                        &options,
                        base_id,
                        Rung {
                            mode: next.mode,
                            chosen: false,
                            vfs_dll: None,
                            notice: Some(next.notice),
                        },
                    ) {
                        Ok(fallback) => fallback,
                        Err(e) => {
                            undo_user_files();
                            return Err(e);
                        }
                    };
                    current_gen = match crate::instance_runtime::publish_starting(&ctx.paths, id) {
                        Ok(gen_id) => gen_id,
                        Err(error) => {
                            undo_user_files();
                            return Err(InstanceError::Other(error.to_string()));
                        }
                    };
                    if swapped.swapped_files > 0 {
                        if let Err(error) = crate::game_user_files::mark_spawning_for_launch(
                            ctx,
                            &definition.id,
                            &store,
                            &swapped.launch_id,
                        ) {
                            let _ =
                                crate::instance_runtime::clear(&ctx.paths, id, Some(&current_gen));
                            undo_user_files();
                            return Err(error.into());
                        }
                    }
                }
                // The game was started, but which process it is could not be recorded: it may be running
                // on the swapped files right now. They are not put back under it: the journal says a
                // launch was spawning and the runtime lease stays indeterminate, so recovery needs a hand,
                // and the error says what to check.
                Err(crate::game_launch::LaunchError::ProcessCapture(detail)) => {
                    let _ = crate::instance_runtime::publish_running_unverified(
                        &ctx.paths,
                        id,
                        &current_gen,
                    );
                    let kept = crate::game_user_files::keep_unverified_launch(
                        ctx,
                        &definition.id,
                        &store,
                        &swapped.launch_id,
                    );
                    let restore = crate::game_user_files::restore_instruction_forced(
                        definition.id.as_str(),
                        store.as_str(),
                    );
                    return Err(InstanceError::Other(match kept {
                        Ok(false) => format!(
                            "the game was started, but Agora could not record its process ({detail}), \
                             so it may still be running. Its launch state was kept as starting. Once the \
                             game has closed, clear the launch state with `agora instance clear-launch {id}` \
                             and try again."
                        ),
                        Ok(true) => format!(
                            "the game was started, but Agora could not record its process ({detail}), \
                             so it may still be running. The player's files stay swapped in and their \
                             journal says a launch was spawning. Once the game has closed, run \
                             `agora instance clear-launch {id}` and `{restore}` to put them back."
                        ),
                        Err(error) => format!(
                            "the game was started, but Agora could not record its process ({detail}), \
                             so it may still be running, and the journal could not say so ({error}). \
                             The player's files stay swapped in. Once the game has closed, run \
                             `agora instance clear-launch {id}` and `{restore}` to put them back."
                        ),
                    }));
                }
                Err(e) => {
                    let _ = crate::instance_runtime::clear(&ctx.paths, id, Some(&current_gen));
                    // "If spawning fails, restore immediately." This launch swapped the files in and may
                    // give up its own start; another launch's restore would have to refuse. A restore that
                    // also fails is reported rather than swallowed: the journal stays, and the next launch
                    // or a restore finishes it.
                    let put_back = crate::game_user_files::finish_starting_launch(
                        ctx,
                        &definition.id,
                        &store,
                        &swapped.launch_id,
                    )
                    .and_then(|()| crate::game_user_files::restore(ctx, definition, &store));
                    let err: InstanceError = e.into();
                    return Err(match put_back {
                        Ok(_) | Err(crate::game_user_files::UserFilesError::NoSession { .. }) => {
                            err
                        }
                        Err(restore_error) => InstanceError::Other(format!(
                            "{err}; putting the player's files back also failed: {restore_error}. The journal was kept, and the next launch will finish restoring it."
                        )),
                    });
                }
            }
        }
    };

    // 5. Record spawned process identity in the runtime lease and user-files journal.
    //    If either write fails, the Starting / spawning intent stays on disk so it is never Idle.
    let _ = crate::instance_runtime::publish_running(
        &ctx.paths,
        id,
        &lease_generation,
        launched.identity.clone(),
    );
    if swapped.swapped_files > 0 {
        crate::game_user_files::record_launched_process(ctx, id, &definition.id, &store, &launched);
    }
    prepared.add_notice(watcher_notice);

    // 6. Record launch
    let _ = record_launch(ctx, id);

    // 7. Open the session ledger row: what this launch ran with. Best effort by construction;
    //    a launch is never blocked or failed by its own bookkeeping.
    let session_id =
        crate::session_ledger::record_launch(ctx, id, definition, &store, Some(&launched.identity));
    if let Err(error) =
        crate::game_snapshot::record_launch_point(ctx, id, session_id.as_deref(), &launch_point)
    {
        eprintln!("[lkg] could not record the launch recovery point for '{id}': {error}");
    }

    Ok(LaunchedInstance {
        launched,
        prepared,
        store,
        running_from,
        session_id,
    })
}

/// List all instances across all games, including Minecraft.
/// Every game's instances, and a warning for each source that could not be
/// read, so an unreadable table never looks like "no instances".
pub fn list_all(ctx: &Ctx) -> (Vec<InstanceSummary>, Vec<String>) {
    let mut summaries = Vec::new();
    let mut warnings = Vec::new();

    // 1. Generic game instances
    let records = list(ctx).unwrap_or_else(|e| {
        warnings.push(format!("cannot read game instances: {e}"));
        Vec::new()
    });
    {
        for rec in records {
            let (pinned, runtime) = match &rec.base {
                BaseReference::Pinned { runtime, .. } => {
                    (Some(true), format!("{} {}", runtime.store, runtime.version))
                }
                BaseReference::Unpinned { install, .. } => {
                    let rt = ctx
                        .paths
                        .instance_dir(&rec.instance_id)
                        .ok()
                        .map(|d| d.join("instance_manifest.json"))
                        .and_then(|p| std::fs::read_to_string(p).ok())
                        .and_then(|c| serde_json::from_str::<GameInstanceManifest>(&c).ok())
                        .and_then(|m| m.runtime_identity)
                        .map(|rt| format!("{} {}", rt.store, rt.version))
                        .unwrap_or_else(|| install.to_string());
                    (Some(false), rt)
                }
            };
            summaries.push(InstanceSummary {
                instance_id: rec.instance_id,
                game: rec.game,
                name: rec.name,
                runtime,
                pinned,
                last_launched_at: rec.last_launched_at,
            });
        }
    }

    // 2. Package-provided instances (e.g. Minecraft) behind registered backends.
    match ctx.games.instance_backend() {
        Ok(backend) => {
            let (rows, mut backend_warnings) = backend.list_reported(ctx);
            warnings.append(&mut backend_warnings);
            for row in rows {
                // A combined backend can also list generic instances added above. Keep the
                // richer generic summary and do not count any instance twice.
                if summaries
                    .iter()
                    .any(|summary| summary.instance_id == row.instance_id)
                {
                    continue;
                }
                let runtime = if row.loader.is_empty() {
                    row.minecraft_version
                } else {
                    format!("{} {}", row.minecraft_version, row.loader)
                };
                summaries.push(InstanceSummary {
                    instance_id: row.instance_id,
                    game: GameId::minecraft(),
                    name: row.name,
                    runtime,
                    pinned: None,
                    last_launched_at: row.last_launched_at,
                });
            }
        }
        Err(error) => warnings.push(format!("cannot read instance backends: {error}")),
    }

    summaries.sort_by(|a, b| {
        b.last_launched_at
            .cmp(&a.last_launched_at)
            .then_with(|| a.game.as_str().cmp(b.game.as_str()))
            .then_with(|| a.name.cmp(&b.name))
    });

    (summaries, warnings)
}

#[cfg(test)]
mod proton_tests {
    use super::*;

    #[test]
    fn proton_prefix_lookup_does_not_borrow_a_steam_apps_prefix_for_gog() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::ctx::CoreContext::for_testing(tmp.path().join("data"));
        let root = tmp.path().join("Steam");
        let steamapps = root.join("steamapps");
        let install = steamapps.join("common/Game");
        let prefix = steamapps.join("compatdata/4242/pfx");
        std::fs::create_dir_all(&install).unwrap();
        std::fs::create_dir_all(&prefix).unwrap();
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(
            steamapps.join("libraryfolders.vdf"),
            r#""libraryfolders" {}"#,
        )
        .unwrap();
        std::fs::write(
            steamapps.join("appmanifest_4242.acf"),
            r#""AppState" { "appid" "4242" "name" "Game" "StateFlags" "4" "installdir" "Game" }"#,
        )
        .unwrap();
        crate::game_discovery::steam::roots::connect(&ctx.paths, &root).unwrap();
        let game = GameId::new("test-game").unwrap();

        let gog = effective_store(&ctx, &game, &StoreId::gog(), &install).unwrap();
        assert_eq!(
            resolve_proton_prefix(&ctx, install.clone(), None, &gog).unwrap(),
            None
        );
        let steam = effective_store(&ctx, &game, &StoreId::direct(), &install).unwrap();
        assert_eq!(steam, StoreId::steam());
        let found = resolve_proton_prefix(&ctx, install, None, &steam)
            .unwrap()
            .unwrap();
        assert!(crate::game_user_files::paths_eq_exact(
            &found.canonicalize().unwrap(),
            &prefix.canonicalize().unwrap()
        ));
    }
}
