//! Game content deployment for instances (MASTER_SPEC §26.5).
//!
//! Deploys base files and mod content into a physical game runtime directory
//! using hardlinks or copies, harvests writes into the instance's writable layer,
//! and tracks deployed file state.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use agora_game_api::{
    fold_path_case, join_under, BaseReference, CompiledGlob, Diagnostic, DiagnosticSeverity,
    GameDefinition, GameError, Layer, LayerId, LayerSource, LayerStack, LoadOrderDestination,
    RelPath, Suggestion, ToolId, DEFAULT_COPY_PATTERNS,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::content_store::place::copy_owned;
use crate::content_store::protect;
use crate::ctx::Ctx;
use crate::game_base::{get_modified_unix_ms, BaseManifest};
use crate::game_discovery::volume::VolumeDetector;
use crate::instance_runtime::InstanceGuard;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployMode {
    /// Hardlinks into the game folder (rung 2): safe for content, writes land in the folder.
    Links,
    /// Real copies (rung 3).
    Copies,
    /// The same link farm as `Links`, run under `agora_vfs.dll` (rung 1) on Windows: every write
    /// lands in the instance's writable layer, which the VFS shows on top, so the farm holds
    /// neither the writable layer nor private copies of declared-write files. On Linux this rung
    /// is the overlay view in [`crate::linux_view`]: the same farm is the lower layer and the
    /// instance's writable layer is the upper one, mounted in a private user and mount namespace.
    Virtual,
}

impl DeployMode {
    pub fn as_str(self) -> &'static str {
        match self {
            DeployMode::Links => "links",
            DeployMode::Copies => "copies",
            DeployMode::Virtual => "virtual",
        }
    }

    /// The rung below this one, which a failed launch can offer (MASTER_SPEC §26.5): the virtual
    /// file system steps down to linked files, links to copies. Copies have none, and direct
    /// install (rung 4) is never offered as a fallback.
    pub fn next_fallback(self) -> Option<DeployMode> {
        match self {
            DeployMode::Virtual => Some(DeployMode::Links),
            DeployMode::Links => Some(DeployMode::Copies),
            DeployMode::Copies => None,
        }
    }

    /// What the mode is called to a person: "linked files", not "links".
    pub fn plain_name(self) -> &'static str {
        match self {
            DeployMode::Virtual => "the virtual file system",
            DeployMode::Links => "linked files",
            DeployMode::Copies => "copied files",
        }
    }

    /// Parse a user-facing mode name (`virtual`, `links`, `copies`).
    pub fn parse(s: &str) -> Option<DeployMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "virtual" => Some(DeployMode::Virtual),
            "links" => Some(DeployMode::Links),
            "copies" => Some(DeployMode::Copies),
            _ => None,
        }
    }
}

impl std::fmt::Display for DeployMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The folder in the writable layer holding the VFS's whiteout markers (`.agvfs-wh\<path>.wh`).
const WHITEOUT_DIR: &str = ".agvfs-wh";
const WHITEOUT_SUFFIX: &str = ".wh";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentPlan {
    pub files: Vec<PlannedFile>,
    pub overrides: Vec<Override>,
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedFile {
    pub path: RelPath,
    pub source: FileSource,
    pub placement: Placement,
    pub size: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_config_copy: bool,
    /// The layer whose file this is: the winner among the layers that hold the path.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub layer_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FileSource {
    Base {
        path: PathBuf,
        linked_to_store: bool,
    },
    Content {
        item_id: String,
        sha256: String,
    },
    Writable {
        path: PathBuf,
    },
    /// A file in the instance's own overrides layer (`<instance>/overrides`), which is applied after
    /// every other layer so the user's copy wins.
    Override {
        path: PathBuf,
    },
    /// A file in a generated layer: the output of one tool run, kept in that generation's folder
    /// (MASTER_SPEC §26.9).
    Generated {
        tool: String,
        generation: String,
        path: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Link,
    Copy,
}

/// What a deploy, an undeploy and a launch do when a folder on the way to a file they must touch is
/// a link that redirects a name: a symbolic link, a junction or a mount point.
///
/// [`RedirectedFolders::Refuse`] is the default and the safe answer: the operation stops, naming the
/// link. [`RedirectedFolders::Skip`] is the owner's override: that file — and everything below the
/// link — is left alone and named in the report, and the rest of the operation carries on. The link
/// is never followed and what it points at is never touched, which is what makes skipping harmless:
/// the write, delete or copy that would have landed there simply does not happen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedirectedFolders {
    #[default]
    Refuse,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Override {
    pub path: RelPath,
    pub winner: String,
    pub hidden: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
// `Built` carries a whole harvest report and `UpToDate` carries none; boxing one variant would put
// a pointer in the JSON path the CLI and desktop read for no gain.
#[allow(clippy::large_enum_variant)]
pub enum DeployOutcome {
    UpToDate {
        /// What changed in the plugin list; `None` when the game keeps none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugins: Option<crate::game_plugins::PluginSyncReport>,
        /// Why the deployment folder still has its old, longer name, when a rename could not be
        /// made. `None` for the ordinary case.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Built {
        linked: usize,
        copied: usize,
        copied_bytes: u64,
        #[serde(default)]
        config_copied: usize,
        /// Recorded files an in-place update kept as they were (0 for a full build).
        #[serde(default)]
        kept: usize,
        /// Files an in-place update took out of the farm, replaced ones included (0 for a full build).
        #[serde(default)]
        removed: usize,
        harvest: Option<HarvestReport>,
        /// The deployment folder's own entries left alone because a folder on the way to them is a
        /// link, with [`RedirectedFolders::Skip`] chosen (see [`HarvestReport`]).
        #[serde(default)]
        skipped_farm_entries: Vec<String>,
        /// What changed in the plugin list; `None` when the game keeps none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugins: Option<crate::game_plugins::PluginSyncReport>,
        /// Why the deployment folder still has its old, longer name, when a rename could not be
        /// made. `None` for the ordinary case.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

impl DeployOutcome {
    /// What this deploy changed in the instance's plugin list, if the game keeps one.
    pub fn plugins(&self) -> Option<&crate::game_plugins::PluginSyncReport> {
        match self {
            DeployOutcome::UpToDate { plugins, .. } | DeployOutcome::Built { plugins, .. } => {
                plugins.as_ref()
            }
        }
    }

    /// What to tell the user about the deployment folder, when it kept its old name.
    pub fn note(&self) -> Option<&str> {
        match self {
            DeployOutcome::UpToDate { note, .. } | DeployOutcome::Built { note, .. } => {
                note.as_deref()
            }
        }
    }

    /// The same note as a launch warning, so a launch says it beside its other warnings and on
    /// every adapter: printing it only where a deploy is asked for left launches silent about it.
    /// A warning, not an error: the game still runs from the folder it kept.
    pub fn note_diagnostic(&self) -> Option<Diagnostic> {
        Some(Diagnostic {
            code: FOLDER_NOTE_CODE.to_string(),
            message: self.note()?.to_string(),
            severity: DiagnosticSeverity::Warning,
            repairs: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarvestReport {
    pub copied_to_writable: Vec<RelPath>,
    pub base_files_changed: Vec<BaseFileChanged>,
    pub whiteouts_added: Vec<RelPath>,
    pub writable_files_removed: Vec<RelPath>,
    /// Files in the game folder left alone because a folder on the way to them is a link, with
    /// [`RedirectedFolders::Skip`] chosen. Nothing was read, written or deleted through the link.
    #[serde(default)]
    pub skipped_redirected: Vec<RelPath>,
    /// The deployment folder's own entries (its record, its markers, the game folder) left alone for
    /// the same reason, as paths from the deployment folder. The link and everything below it stays.
    #[serde(default)]
    pub skipped_farm_entries: Vec<String>,
}

impl HarvestReport {
    pub fn is_empty(&self) -> bool {
        self.copied_to_writable.is_empty()
            && self.base_files_changed.is_empty()
            && self.whiteouts_added.is_empty()
            && self.writable_files_removed.is_empty()
            && self.skipped_redirected.is_empty()
            && self.skipped_farm_entries.is_empty()
    }

    /// Note a file in the game folder left alone, because a folder on the way to it is a link.
    fn skip_file(&mut self, path: &RelPath) {
        self.skipped_redirected.push(path.clone());
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseFileChanged {
    pub path: RelPath,
    pub linked_to_store: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployedFileRecord {
    pub path: RelPath,
    pub source: FileSource,
    pub placement: Placement,
    pub size: u64,
    pub modified_unix_ms: i64,
    /// A replacement of a hard link can preserve both the length and the modification time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_identity: Option<crate::game_base::FileIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentRecord {
    pub instance_id: String,
    pub base_id: String,
    pub mode: DeployMode,
    pub fingerprint: String,
    pub files: Vec<DeployedFileRecord>,
    pub deployed_at_unix_ms: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum DeployError {
    #[error("instance '{0}' not found")]
    InstanceNotFound(String),
    #[error("cannot deploy unpinned instance '{0}': installing directly into the game folder is not supported yet")]
    UnpinnedInstance(String),
    #[error("base '{0}' not found")]
    BaseNotFound(String),
    #[error("base manifest is unreadable: {0}")]
    UnreadableBaseManifest(String),
    #[error("content item '{0}' not found in content store")]
    ContentNotFound(String),
    #[error("content item '{0}' is already present in instance")]
    ContentAlreadyPresent(String),
    #[error("id error: {0}")]
    Id(#[from] agora_game_api::IdError),
    #[error("layer error: {0}")]
    Layer(#[from] agora_game_api::LayerError),
    #[error("conflict: file '{file_path}' in layer '{file_layer}' conflicts with folder path '{folder_path}' in layer '{folder_layer}'")]
    FileFolderConflict {
        file_path: String,
        file_layer: String,
        folder_path: String,
        folder_layer: String,
    },
    /// A generated layer's folder is not on disk. Deployed without it, the game would silently lose
    /// the tool's output, so it is an error instead of an empty layer (MASTER_SPEC §26.9). The
    /// tool's id is carried for the frontend: the CLI names its `tools run` command, the desktop
    /// offers the Tools tab.
    #[error("the output of tool '{tool}' (generation {generation}) is missing from {}, so the game would start without it", path.display())]
    GeneratedLayerMissing {
        tool: String,
        generation: String,
        path: PathBuf,
    },
    #[error("cannot deploy while game processes are running from deployment folder (PIDs: {0})")]
    ProcessesRunning(String),
    #[error("invalid deployment directory: {0}")]
    InvalidDeploymentDir(String),
    /// A folder on the way to a file Agora must read, write or delete is a link that redirects a
    /// name, so the operation would land somewhere else. It has its own variant, not `Other`, so a
    /// caller can offer the person the answer that skips it ([`RedirectedFolders::Skip`]).
    #[error("refusing to use '{path}': '{link}' is a link")]
    RedirectedFolder { path: String, link: String },
    #[error("deployment record mismatch or corruption: {0}")]
    CorruptDeployment(String),
    #[error("lock error: {0}")]
    Lock(#[from] crate::error::LauncherError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("content error: {0}")]
    Content(#[from] crate::content_store::ContentError),
    #[error("plugin list: {0}")]
    Plugins(#[from] crate::game_plugins::PluginListError),
    #[error("{0}")]
    Other(String),
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn now_unix_ms() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

/// Whether `path` is a link that redirects a name, from the game contract: a symbolic link, a
/// junction or a mount point. A cloud placeholder or a deduplicated file is an ordinary file, so a
/// library on OneDrive deploys like any other.
fn is_reparse_point_or_symlink(path: &Path) -> bool {
    agora_game_api::redirects_a_name(path)
}

pub(crate) fn write_instance_manifest_atomic(
    ctx: &Ctx,
    instance_id: &str,
    manifest: &crate::game_instance::GameInstanceManifest,
) -> Result<(), DeployError> {
    let instance_dir = ctx
        .paths
        .instance_dir(instance_id)
        .map_err(|e| DeployError::Other(e.to_string()))?;
    let manifest_path = instance_dir.join("instance_manifest.json");
    let tmp_path = instance_dir.join(format!(
        "instance_manifest.json.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));

    let manifest_bytes = serde_json::to_vec_pretty(manifest)?;
    std::fs::write(&tmp_path, manifest_bytes)?;
    std::fs::rename(&tmp_path, &manifest_path)?;
    Ok(())
}

fn validate_deployment_safety(
    deployment_dir: &Path,
    expected_instance_id: &str,
    redirects: RedirectedFolders,
) -> Result<(), DeployError> {
    let Some(game_dir) = deployment_entry(deployment_dir, "game", redirects)? else {
        // The farm folder goes through a link, so this harvest will not touch it: there is nothing
        // to prove before skipping it, and the record cannot be reached either.
        return Ok(());
    };
    if !game_dir.try_exists()? {
        return Ok(());
    }

    // Must be inside a folder named "deployments"
    let is_inside_deployments = deployment_dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|name| name == "deployments")
        .unwrap_or(false);

    if !is_inside_deployments {
        return Err(DeployError::InvalidDeploymentDir(format!(
            "refusing to delete '{}': parent is not a 'deployments' directory",
            game_dir.display()
        )));
    }

    let Some(record_path) = deployment_entry(deployment_dir, "deployment.json", redirects)? else {
        // The record cannot be reached without going through a link, so nothing here can be proved;
        // the harvest will skip this farm's entries rather than trust a record it cannot read.
        return Ok(());
    };
    if !record_path.try_exists()? {
        return Err(DeployError::InvalidDeploymentDir(format!(
            "refusing to delete '{}': 'deployment.json' does not exist beside it",
            game_dir.display()
        )));
    }

    let record_content = std::fs::read_to_string(&record_path)?;
    let record: DeploymentRecord = serde_json::from_str(&record_content)
        .map_err(|e| DeployError::CorruptDeployment(format!("unreadable deployment.json: {e}")))?;

    if record.instance_id != expected_instance_id {
        return Err(DeployError::InvalidDeploymentDir(format!(
            "refusing to delete '{}': deployment.json names instance '{}' but expected '{}'",
            game_dir.display(),
            record.instance_id,
            expected_instance_id
        )));
    }

    Ok(())
}

/// A farm entry is below the trusted bases root. Check the deployment's own ancestors as well
/// as the entry so a moved deployment cannot send teardown through a junction or symlink.
///
/// `None` means a link on the way and [`RedirectedFolders::Skip`]: the entry, and everything below
/// it, is left alone.
fn deployment_entry(
    deployment_dir: &Path,
    name: &str,
    redirects: RedirectedFolders,
) -> Result<Option<PathBuf>, DeployError> {
    let root = deployment_dir
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| DeployError::InvalidDeploymentDir(deployment_dir.display().to_string()))?;
    let path = deployment_dir.join(name);
    if redirects == RedirectedFolders::Skip && redirecting_component(root, &path)?.is_some() {
        return Ok(None);
    }
    refuse_reparse_on_the_way(root, &path)?;
    Ok(Some(path))
}

/// A farm entry a build cannot do without. [`RedirectedFolders::Refuse`] already turned a link into
/// an error, so `None` here cannot happen; it is an error rather than an unwrap so a later change
/// cannot turn it into a silent skip.
fn require(entry: Option<PathBuf>) -> Result<PathBuf, DeployError> {
    entry.ok_or_else(|| {
        DeployError::Other(
            "a deployment folder Agora must write to was skipped, which a deploy cannot do"
                .to_string(),
        )
    })
}

struct StagingGuard<'a> {
    path: &'a Path,
    active: bool,
}

impl<'a> Drop for StagingGuard<'a> {
    fn drop(&mut self) {
        if self.active && self.path.exists() {
            let _ = std::fs::remove_dir_all(self.path);
        }
    }
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

struct LayerFileEntry {
    path: RelPath,
    source: FileSource,
    size: u64,
    modified_unix_ms: i64,
}

struct LayerContribution {
    layer_id: String,
    files: Vec<LayerFileEntry>,
    own_copy: bool,
    /// Paths (lower-cased) this layer deletes from the layers below it. Applied before its own
    /// files are added, so a tool that deletes and rewrites a path keeps the rewritten file.
    whiteouts: Vec<String>,
}

/// The first 16 characters of an item id, never splitting a multibyte character.
fn item_prefix_16(item_id: &str) -> &str {
    item_id
        .char_indices()
        .nth(16)
        .map(|(index, _)| &item_id[..index])
        .unwrap_or(item_id)
}

/// The root a base's deployment folder goes under. The base record is user-writable, so its
/// `location` is only trusted when it is the folder Agora made for this base under a root it
/// knows; the same check removal uses.
fn trusted_bases_root(
    ctx: &Ctx,
    base_manifest: &BaseManifest,
    base_id: &str,
) -> Result<PathBuf, DeployError> {
    let (folder, _resolved) =
        crate::game_base::trusted_base_folder(&ctx.paths, base_manifest, base_id)
            .map_err(|error| DeployError::Other(error.to_string()))?;
    folder
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| DeployError::Other("base location has no parent".into()))
}

pub fn plan(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
) -> Result<DeploymentPlan, DeployError> {
    plan_with_copy(ctx, instance_id, definition, mode, None)
}

/// A plan for a script's `game:read` scope. It leaves `view` load orders out: rendering one runs
/// the package's format hook, whose game scope would plan again.
pub(crate) fn plan_for_reads(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
) -> Result<DeploymentPlan, DeployError> {
    plan_inner(
        ctx,
        instance_id,
        definition,
        mode,
        None,
        None,
        false,
        RedirectedFolders::Refuse,
    )
}

/// [`plan`], with one content layer deployed as if its `own_copy` were on: its files are copies in
/// every mode. A tool's own mod is planned this way for the tool's run only (MASTER_SPEC §26.9).
pub(crate) fn plan_with_copy(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
    copy_layer: Option<&str>,
) -> Result<DeploymentPlan, DeployError> {
    plan_inner(
        ctx,
        instance_id,
        definition,
        mode,
        copy_layer,
        None,
        true,
        RedirectedFolders::Refuse,
    )
}

/// A run's would-be output, planned in place of one tool's current output (MASTER_SPEC §26.9). The
/// manifest is the stack the game would have once the run is promoted, and `folder` is the run's
/// staging folder, which holds the files of the tool's generated layer.
pub(crate) struct WouldBe<'a> {
    pub manifest: crate::game_instance::GameInstanceManifest,
    pub tool: &'a str,
    pub folder: PathBuf,
}

/// The files the game would read if `would_be` were promoted. Planned as links, with the writable
/// layer left out: the game's own writes are not the tool's output.
pub(crate) fn plan_would_be(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    would_be: WouldBe<'_>,
) -> Result<DeploymentPlan, DeployError> {
    plan_inner(
        ctx,
        instance_id,
        definition,
        DeployMode::Links,
        None,
        Some(would_be),
        true,
        RedirectedFolders::Refuse,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_inner(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
    copy_layer: Option<&str>,
    would_be: Option<WouldBe<'_>>,
    render_views: bool,
    redirects: RedirectedFolders,
) -> Result<DeploymentPlan, DeployError> {
    // A measurement for the benchmark and the launch tests, which count the plans one operation
    // makes; the product never reads it. It belongs to the context, so a test counts its own.
    ctx.test_seams.note_plan_call();
    let manifest = match &would_be {
        Some(w) => w.manifest.clone(),
        None => crate::game_instance::get_manifest(ctx, instance_id).map_err(|e| match e {
            crate::game_instance::InstanceError::NotFound(id) => DeployError::InstanceNotFound(id),
            other => DeployError::Other(other.to_string()),
        })?,
    };

    let base_id = match &manifest.base {
        BaseReference::Pinned { id, .. } => id.clone(),
        BaseReference::Unpinned { .. } => {
            return Err(DeployError::UnpinnedInstance(instance_id.to_string()));
        }
    };

    let base_manifest_path = ctx.paths.base_manifest_path(&base_id);
    if !base_manifest_path.exists() {
        return Err(DeployError::BaseNotFound(base_id));
    }
    let base_content = std::fs::read_to_string(&base_manifest_path)
        .map_err(|e| DeployError::UnreadableBaseManifest(e.to_string()))?;
    let base_manifest: BaseManifest = serde_json::from_str(&base_content)
        .map_err(|e| DeployError::UnreadableBaseManifest(e.to_string()))?;

    let bases_root = trusted_bases_root(ctx, &base_manifest, &base_id)?;
    let deployment_dir = deployment_folder(&bases_root, instance_id);
    let game_dir = deployment_dir.join("game");
    let instance_dir = ctx
        .paths
        .instance_dir(instance_id)
        .map_err(|e| DeployError::Other(e.to_string()))?;

    let mut layers = Vec::new();
    let mut warnings = Vec::new();

    // 1. Base layer files
    {
        let mut base_files = Vec::with_capacity(base_manifest.files.len());
        for bf in &base_manifest.files {
            let rel_path = RelPath::new(&bf.path)
                .map_err(|e| DeployError::Other(format!("invalid base file path: {e}")))?;
            let src_path = base_manifest.location.join(&bf.path);
            base_files.push(LayerFileEntry {
                path: rel_path,
                source: FileSource::Base {
                    path: src_path,
                    linked_to_store: bf.linked,
                },
                size: bf.size,
                modified_unix_ms: bf.modified_unix_ms,
            });
        }
        layers.push(LayerContribution {
            layer_id: "base".to_string(),
            files: base_files,
            own_copy: false,
            whiteouts: Vec::new(),
        });
    }

    // The store's item ids, listed once for every content layer below (not once per layer).
    let item_ids = crate::content_store::item_ids(ctx);
    // 2. Enabled content layers in stack order (lowest first)
    for layer in manifest.layers.layers() {
        if !layer.enabled {
            continue;
        }
        if let LayerSource::Content { content: item_id } = &layer.source {
            let item = item_ids
                .as_ref()
                .map_err(|_| ())
                .and_then(|ids| {
                    crate::content_store::get_item_indexed(ctx, ids, item_id).map_err(|_| ())
                })
                .map_err(|()| DeployError::ContentNotFound(item_id.clone()))?;
            let mut content_files = Vec::new();
            let src_path = layer.source_path.as_str().trim_matches('/');
            let src_parts: Vec<&str> = if src_path.is_empty() {
                Vec::new()
            } else {
                src_path.split('/').filter(|s| !s.is_empty()).collect()
            };

            for cf in &item.files {
                let cf_parts: Vec<&str> = cf
                    .path
                    .as_str()
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .collect();
                let stripped_rel = if src_parts.is_empty() {
                    Some(cf.path.as_str().to_string())
                } else if cf_parts.len() > src_parts.len()
                    && src_parts
                        .iter()
                        .zip(cf_parts.iter())
                        .all(|(sp, cp)| fold_path_case(sp) == fold_path_case(cp))
                {
                    Some(cf_parts[src_parts.len()..].join("/"))
                } else {
                    None
                };

                if let Some(rel) = stripped_rel {
                    let full_rel_str = if layer.mount_path.as_str().is_empty() {
                        rel
                    } else {
                        format!(
                            "{}/{}",
                            layer.mount_path.as_str().trim_end_matches('/'),
                            rel.trim_start_matches('/')
                        )
                    };
                    let rel_path = RelPath::new(full_rel_str)
                        .map_err(|e| DeployError::Other(format!("invalid mounted path: {e}")))?;
                    content_files.push(LayerFileEntry {
                        path: rel_path,
                        source: FileSource::Content {
                            item_id: item_id.clone(),
                            sha256: cf.sha256.clone(),
                        },
                        size: cf.size,
                        modified_unix_ms: 0,
                    });
                }
            }

            if content_files.is_empty() {
                warnings.push(format!(
                    "layer '{}': source_path '{}' matches no files",
                    layer.id, layer.source_path
                ));
            } else {
                layers.push(LayerContribution {
                    layer_id: layer.id.as_str().to_string(),
                    files: content_files,
                    own_copy: layer.own_copy || copy_layer == Some(layer.id.as_str()),
                    whiteouts: Vec::new(),
                });
            }
        }
    }

    // 3. Generated layers, in stack order (MASTER_SPEC §26.9): each one is the output of a tool
    // run, kept whole in its generation's folder. A folder that is not on disk is an error.
    for layer in manifest.layers.layers() {
        let LayerSource::Generated {
            tool, generation, ..
        } = &layer.source
        else {
            continue;
        };
        if !layer.enabled {
            continue;
        }
        // A would-be output is read from its staging folder, whose root may hold the VFS's whiteout
        // markers: those are not files of the output.
        let staged = matches!(&would_be, Some(w) if w.tool == tool.as_str());
        let folder = match &would_be {
            Some(w) if staged => w.folder.clone(),
            _ => {
                let folder =
                    crate::game_tools::generation_dir(&instance_dir, tool.as_str(), generation)
                        .map_err(DeployError::Other)?;
                if !folder.is_dir() {
                    return Err(DeployError::GeneratedLayerMissing {
                        tool: tool.to_string(),
                        generation: generation.clone(),
                        path: folder,
                    });
                }
                folder
            }
        };
        let mut generated_files = Vec::new();
        walk_generated_dir(
            &folder,
            Path::new(""),
            tool.as_str(),
            generation,
            staged,
            &mut generated_files,
        )?;
        layers.push(LayerContribution {
            layer_id: layer.id.as_str().to_string(),
            files: generated_files,
            own_copy: layer.own_copy,
            whiteouts: layer
                .whiteouts
                .iter()
                .map(|w| fold_path_case(w.as_str()))
                .collect(),
        });
    }

    // 3b. A `view` load order is a generated layer of the instance (MASTER_SPEC §30.12): core
    // renders it from the instance copy and places it above content and tool output, so a mod's
    // own copy of the same file never wins. It is planned, not added to the manifest, so no tool
    // screen or session record mistakes it for a tool's output.
    for rule in &definition.load_orders {
        if !render_views || rule.destination != LoadOrderDestination::View {
            continue;
        }
        let rendered =
            crate::game_plugins::render_view_load_order(ctx, instance_id, definition, rule)
                .map_err(|e| {
                    DeployError::Other(format!("cannot render load order '{}': {e}", rule.id))
                })?;
        let Some((path, bytes)) = rendered else {
            continue;
        };
        let meta = std::fs::metadata(&path)?;
        let generation = format!("{:x}", Sha256::digest(&bytes))[..16].to_string();
        layers.push(LayerContribution {
            layer_id: format!("view:{}", rule.id),
            files: vec![LayerFileEntry {
                path: rule.file.clone(),
                source: FileSource::Generated {
                    tool: ToolId::new("agora-view-files")
                        .expect("a fixed tool id")
                        .to_string(),
                    generation,
                    path,
                },
                size: meta.len(),
                modified_unix_ms: get_modified_unix_ms(&meta),
            }],
            own_copy: false,
            whiteouts: Vec::new(),
        });
    }

    // 4. The instance's own overrides layer, below the writable layer so a game-written copy of
    // the same file is the newest change and wins in every strategy. A missing folder means no
    // overrides; one that exists but cannot be read is an error, never an empty layer.
    let overrides_dir = instance_dir.join("overrides");
    match std::fs::symlink_metadata(&overrides_dir) {
        Ok(_meta) => {
            if is_reparse_point_or_symlink(&overrides_dir) {
                return Err(DeployError::Other(format!(
                    "refusing to deploy {}: a link that points outside the instance is not allowed \
                     under overrides/",
                    overrides_dir.display()
                )));
            }
            let mut override_files = Vec::new();
            walk_overrides_dir(&overrides_dir, Path::new(""), &mut override_files)?;
            if !override_files.is_empty() {
                layers.push(LayerContribution {
                    layer_id: "overrides".to_string(),
                    files: override_files,
                    own_copy: true,
                    whiteouts: Vec::new(),
                });
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    // 5. Writable layer files. The game's own writes are the newest change, so they are above the
    // overrides layer in every strategy. Under the VFS this layer is the upper layer, not placed in
    // the farm, so the farm (and its fingerprint) does not change when the game writes.
    let writable_dir = if would_be.is_some() {
        None
    } else {
        let root = instance_dir.join("writable");
        if redirects == RedirectedFolders::Skip
            && mode != DeployMode::Virtual
            && redirecting_component(&instance_dir, &root)?.is_some()
        {
            None
        } else {
            refuse_reparse_on_the_way(&instance_dir, &root)?;
            Some(root)
        }
    };
    if let Some(writable_dir) = writable_dir
        .as_deref()
        .filter(|_| mode != DeployMode::Virtual)
    {
        let mut writable_files = Vec::new();
        walk_writable_dir(writable_dir, Path::new(""), &mut writable_files)?;
        if !writable_files.is_empty() {
            layers.push(LayerContribution {
                layer_id: "writable".to_string(),
                files: writable_files,
                own_copy: false,
                whiteouts: Vec::new(),
            });
        }
    }

    // 6. Check for File-versus-Folder conflicts across layers
    // A path that is a file in one layer and a folder in another is an error naming both paths and layers.
    {
        #[derive(Clone)]
        struct FileLayerItem {
            lower_path: String,
            original_path: RelPath,
            layer_id: String,
        }
        let mut all_files = Vec::new();
        for l in &layers {
            for f in &l.files {
                all_files.push(FileLayerItem {
                    lower_path: fold_path_case(f.path.as_str()),
                    original_path: f.path.clone(),
                    layer_id: l.layer_id.clone(),
                });
            }
        }
        // Any file whose path is a folder prefix of another path is a conflict, whatever sorts
        // between them (a sibling such as `x-extra.esp` sorts between `x` and `x/y`).
        let mut files_by_path: HashMap<&str, &FileLayerItem> = HashMap::new();
        for item in &all_files {
            files_by_path
                .entry(item.lower_path.as_str())
                .or_insert(item);
        }
        for cur in &all_files {
            let mut rest = cur.lower_path.as_str();
            while let Some(slash) = rest.find('/') {
                let prefix_end = cur.lower_path.len() - rest.len() + slash;
                let prefix = &cur.lower_path[..prefix_end];
                if let Some(file) = files_by_path.get(prefix) {
                    return Err(DeployError::FileFolderConflict {
                        file_path: file.original_path.to_string(),
                        file_layer: file.layer_id.clone(),
                        folder_path: cur.original_path.to_string(),
                        folder_layer: cur.layer_id.clone(),
                    });
                }
                rest = &rest[slash + 1..];
            }
        }
    }

    // 7. Build winning map and record overrides
    struct Candidate {
        path: RelPath,
        source: FileSource,
        size: u64,
        modified_unix_ms: i64,
        layer_id: String,
        hidden_layers: Vec<String>,
        own_copy: bool,
    }

    let mut candidates: BTreeMap<String, Candidate> = BTreeMap::new();
    for l in layers {
        for marker in &l.whiteouts {
            let prefix = format!("{marker}/");
            candidates.retain(|key, _| !(*key == *marker || key.starts_with(&prefix)));
        }
        for f in l.files {
            let key = fold_path_case(f.path.as_str());
            if let Some(existing) = candidates.get_mut(&key) {
                let mut hidden = existing.hidden_layers.clone();
                hidden.push(existing.layer_id.clone());
                *existing = Candidate {
                    path: f.path,
                    source: f.source,
                    size: f.size,
                    modified_unix_ms: f.modified_unix_ms,
                    layer_id: l.layer_id.clone(),
                    hidden_layers: hidden,
                    own_copy: l.own_copy,
                };
            } else {
                candidates.insert(
                    key,
                    Candidate {
                        path: f.path,
                        source: f.source,
                        size: f.size,
                        modified_unix_ms: f.modified_unix_ms,
                        layer_id: l.layer_id.clone(),
                        hidden_layers: Vec::new(),
                        own_copy: l.own_copy,
                    },
                );
            }
        }
    }

    // 8. Remove whiteouts from writable layer
    for layer in manifest.layers.layers() {
        if matches!(layer.source, LayerSource::Writable { .. }) {
            for wh in &layer.whiteouts {
                let key = fold_path_case(wh.as_str());
                candidates.remove(&key);
            }
        }
    }
    // The VFS records a deletion as a marker in the writable layer; it hides lower files in every
    // mode. A writable file that is still there (the game recreated the path) is not hidden.
    let writable_markers = if let Some(writable_dir) = writable_dir.as_deref() {
        let marker_dir = writable_dir.join(WHITEOUT_DIR);
        let mut markers = if redirects == RedirectedFolders::Skip
            && redirecting_component(&instance_dir, &marker_dir)?.is_some()
        {
            Vec::new()
        } else {
            refuse_reparse_on_the_way(&instance_dir, &marker_dir)?;
            read_whiteout_markers(&marker_dir)?
        };
        // The Linux view's overlay records a deletion the same way the game does: a char-device
        // whiteout (kernel overlayfs) or an empty `.wh.<name>` file (fuse-overlayfs). Both mean
        // the path stays deleted when this instance later deploys with links or copies.
        markers.extend(read_overlay_whiteouts(writable_dir)?);
        markers
    } else {
        Vec::new()
    };
    for marker in writable_markers {
        let prefix = format!("{marker}/");
        candidates.retain(|key, cand| {
            matches!(cand.source, FileSource::Writable { .. })
                || !(*key == marker || key.starts_with(&prefix))
        });
    }

    // 9. Determine placement & compute fingerprint
    let detector = VolumeDetector::new();
    let deploy_vol = detector.get_volume_info(&game_dir);
    let base_vol = detector.get_volume_info(&base_manifest.location);
    let base_links_here =
        crate::game_base::evaluate_link_support(deploy_vol.as_ref(), base_vol.as_ref()).is_ok();
    // Every content object lives under the store's objects folder, so its volume is asked once:
    // asking per file (GetVolumePathNameW walks each path component) cost ~90 s per plan for a
    // 200,000-file MO2 import.
    let store_vol = detector.get_volume_info(&ctx.paths.content_objects_dir());
    let store_links_here =
        crate::game_base::evaluate_link_support(deploy_vol.as_ref(), store_vol.as_ref()).is_ok();

    let mut planned_files = Vec::with_capacity(candidates.len());
    let mut overrides = Vec::new();
    let mut fingerprint_lines = Vec::with_capacity(candidates.len());
    // The generation is part of the farm's identity, so promoting or rolling back a tool's output
    // rebuilds the deployment even where the bytes happen to match.
    for layer in manifest.layers.layers() {
        if let (
            true,
            LayerSource::Generated {
                tool, generation, ..
            },
        ) = (layer.enabled, &layer.source)
        {
            fingerprint_lines.push(format!("generated-layer\t{tool}\t{generation}\n"));
        }
    }

    let rules = PathRules::new(definition);
    for (_key, cand) in candidates {
        // A generated layer's files are copies in every mode, as the writable layer's are. The
        // overrides layer is the user's own file and is always copied, never linked into the farm.
        let generated = matches!(cand.source, FileSource::Generated { .. });
        let overridden = matches!(cand.source, FileSource::Override { .. });
        // One normalization serves both rules. The conditions are pure, so the cheap ones come first.
        let normalized = PathRules::normalized(cand.path.as_str());
        let declared = normalized
            .as_deref()
            .is_some_and(|n| rules.is_declared_normalized(n));
        let is_config_copy = mode == DeployMode::Links
            && !declared
            && !cand.own_copy
            && !generated
            && !overridden
            && !matches!(cand.source, FileSource::Writable { .. })
            && cand.size <= 1024 * 1024
            && normalized
                .as_deref()
                .is_some_and(|n| rules.is_copy_normalized(n));

        let placement = match mode {
            _ if generated || overridden => Placement::Copy,
            DeployMode::Copies => Placement::Copy,
            DeployMode::Virtual => {
                if cand.own_copy || declared {
                    Placement::Copy
                } else {
                    match &cand.source {
                        FileSource::Writable { .. }
                        | FileSource::Override { .. }
                        | FileSource::Generated { .. } => Placement::Copy,
                        FileSource::Base { .. } if base_links_here => Placement::Link,
                        FileSource::Content { .. } if store_links_here => Placement::Link,
                        FileSource::Base { .. } | FileSource::Content { .. } => Placement::Copy,
                    }
                }
            }
            DeployMode::Links => {
                // A declared-write path gets the instance's own copy in every mode.
                // An own_copy layer deploys all its files as copies.
                // Small text files matching copy patterns (<= 1 MiB) are placed as copies too.
                if cand.own_copy || declared || is_config_copy {
                    Placement::Copy
                } else {
                    match &cand.source {
                        FileSource::Writable { .. }
                        | FileSource::Override { .. }
                        | FileSource::Generated { .. } => Placement::Copy,
                        FileSource::Base { .. } if base_links_here => Placement::Link,
                        FileSource::Content { .. } if store_links_here => Placement::Link,
                        FileSource::Base { .. } | FileSource::Content { .. } => Placement::Copy,
                    }
                }
            }
        };

        let source_desc = match &cand.source {
            FileSource::Base {
                path,
                linked_to_store,
            } => format!("base:{}:{}", path.display(), linked_to_store),
            FileSource::Content { item_id, sha256 } => format!("content:{item_id}:{sha256}"),
            FileSource::Writable { path } => format!(
                "writable:{}:{}:{}",
                path.display(),
                cand.size,
                cand.modified_unix_ms
            ),
            FileSource::Override { path } => format!(
                "override:{}:{}:{}",
                path.display(),
                cand.size,
                cand.modified_unix_ms
            ),
            FileSource::Generated {
                tool,
                generation,
                path,
            } => format!("generated:{tool}:{generation}:{}", path.display()),
        };

        let placement_desc = match placement {
            Placement::Link => "link",
            Placement::Copy => "copy",
        };

        fingerprint_lines.push(format!(
            "{}\t{}\t{}\n",
            cand.path.as_str(),
            source_desc,
            placement_desc
        ));

        if !cand.hidden_layers.is_empty() {
            overrides.push(Override {
                path: cand.path.clone(),
                winner: cand.layer_id.clone(),
                hidden: cand.hidden_layers,
            });
        }

        planned_files.push(PlannedFile {
            path: cand.path,
            source: cand.source,
            placement,
            size: cand.size,
            is_config_copy,
            layer_id: cand.layer_id,
        });
    }

    fingerprint_lines.sort();
    let mut hasher = Sha256::new();
    for line in fingerprint_lines {
        hasher.update(line.as_bytes());
    }
    let fingerprint = format!("{:x}", hasher.finalize());

    planned_files.sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
    overrides.sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));

    Ok(DeploymentPlan {
        files: planned_files,
        overrides,
        fingerprint,
        warnings,
    })
}

/// Every file of one generation's folder, as a generated layer's files. A missing folder was
/// checked by the caller; a folder with nothing in it is an empty layer, which is a valid output.
fn walk_generated_dir(
    root: &Path,
    rel: &Path,
    tool: &str,
    generation: &str,
    staged: bool,
    out: &mut Vec<LayerFileEntry>,
) -> Result<(), DeployError> {
    let cur = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    for entry in std::fs::read_dir(&cur)? {
        let entry = entry?;
        let abs_path = entry.path();
        let meta = entry.metadata()?;
        // Asked of the entry itself, not of what `metadata()` followed: a link inside a layer would
        // otherwise deploy the folder it points at.
        if is_reparse_point_or_symlink(&abs_path) {
            continue;
        }
        if staged
            && rel.as_os_str().is_empty()
            && entry.file_name() == crate::game_tools::WHITEOUT_DIR
        {
            continue;
        }
        let child_rel = rel.join(entry.file_name());
        if meta.is_dir() {
            walk_generated_dir(root, &child_rel, tool, generation, staged, out)?;
        } else if meta.is_file() {
            let rel_str = child_rel.to_string_lossy().replace('\\', "/");
            let rel_path = RelPath::new(rel_str).map_err(|e| {
                DeployError::Other(format!("invalid path in generated output: {e}"))
            })?;
            out.push(LayerFileEntry {
                path: rel_path,
                source: FileSource::Generated {
                    tool: tool.to_string(),
                    generation: generation.to_string(),
                    path: abs_path.clone(),
                },
                size: meta.len(),
                modified_unix_ms: get_modified_unix_ms(&meta),
            });
        }
    }
    Ok(())
}

fn walk_writable_dir(
    root: &Path,
    rel: &Path,
    out: &mut Vec<LayerFileEntry>,
) -> Result<(), DeployError> {
    let cur = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let entries = match std::fs::read_dir(&cur) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let abs_path = entry.path();
        let meta = entry.metadata()?;
        // Asked of the entry itself, not of what `metadata()` followed.
        if is_reparse_point_or_symlink(&abs_path) {
            continue;
        }
        let file_name = entry.file_name();
        if rel.as_os_str().is_empty()
            && file_name
                .to_string_lossy()
                .eq_ignore_ascii_case(WHITEOUT_DIR)
        {
            // The VFS's whiteout markers are bookkeeping, never game files.
            continue;
        }
        if is_overlay_whiteout(&meta, &file_name) {
            // An overlay's deletion marker is not a game file; it becomes a deletion below.
            continue;
        }
        let child_rel = rel.join(&file_name);
        if meta.is_dir() {
            walk_writable_dir(root, &child_rel, out)?;
        } else if meta.is_file() {
            let rel_str = child_rel.to_string_lossy().replace('\\', "/");
            let rel_path = RelPath::new(rel_str)
                .map_err(|e| DeployError::Other(format!("invalid path in writable layer: {e}")))?;
            let mtime = get_modified_unix_ms(&meta);
            out.push(LayerFileEntry {
                path: rel_path,
                source: FileSource::Writable {
                    path: abs_path.clone(),
                },
                size: meta.len(),
                modified_unix_ms: mtime,
            });
        }
    }
    Ok(())
}

/// Every file of the instance's overrides folder. A missing folder is handled by the caller; a
/// folder that cannot be read is an error, because dropping its files would silently change the
/// game. Symlinks and junctions are not followed, so nothing outside the instance is deployed.
fn walk_overrides_dir(
    root: &Path,
    rel: &Path,
    out: &mut Vec<LayerFileEntry>,
) -> Result<(), DeployError> {
    let cur = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    for entry in std::fs::read_dir(&cur)? {
        let entry = entry?;
        let abs_path = entry.path();
        let meta = std::fs::symlink_metadata(&abs_path)?;
        if is_reparse_point_or_symlink(&abs_path) {
            return Err(DeployError::Other(format!(
                "refusing to deploy {}: a link that points outside the instance is not allowed \
                 under overrides/",
                abs_path.display()
            )));
        }
        let child_rel = rel.join(entry.file_name());
        if meta.is_dir() {
            walk_overrides_dir(root, &child_rel, out)?;
        } else if meta.is_file() {
            let rel_str = child_rel.to_string_lossy().replace('\\', "/");
            let rel_path = RelPath::new(rel_str)
                .map_err(|e| DeployError::Other(format!("invalid path in overrides layer: {e}")))?;
            // Only INI files are part of the overrides layer; anything else there (a temp file, a
            // stray text file) is not deployed and is not shown to the user.
            if !is_ini_path(rel_path.as_str()) {
                continue;
            }
            out.push(LayerFileEntry {
                path: rel_path,
                source: FileSource::Override {
                    path: abs_path.clone(),
                },
                size: meta.len(),
                modified_unix_ms: get_modified_unix_ms(&meta),
            });
        }
    }
    Ok(())
}

/// A char-device 0:0 (kernel overlayfs) or an empty `.wh.<name>` file (fuse-overlayfs) is how an
/// overlay upper layer records a deletion. Neither is a game file.
fn is_overlay_whiteout(meta: &std::fs::Metadata, name: &std::ffi::OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if meta.file_type().is_char_device() && meta.rdev() == 0 {
            return true;
        }
    }
    is_dot_wh_marker(meta, name)
}

/// The `.wh.` half of [`is_overlay_whiteout`], kept separate so the name rule is testable
/// everywhere (fuse-overlayfs and OCI layering write it on any platform).
fn is_dot_wh_marker(meta: &std::fs::Metadata, name: &std::ffi::OsStr) -> bool {
    meta.is_file()
        && meta.len() == 0
        && name
            .to_string_lossy()
            .strip_prefix(".wh.")
            .is_some_and(|rest| !rest.is_empty())
}

/// The paths (case-folded, `/`-separated) the Linux view's overlay recorded as deleted in
/// `writable_dir`. A char device 0:0 names its own path; a `.wh.<name>` file names its sibling.
fn read_overlay_whiteouts(writable_dir: &Path) -> Result<Vec<String>, DeployError> {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) -> Result<(), DeployError> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if is_reparse_point_or_symlink(&entry.path()) {
                continue;
            }
            let name = entry.file_name();
            let name_string = name.to_string_lossy().to_string();
            if rel.is_empty() && name_string.eq_ignore_ascii_case(WHITEOUT_DIR) {
                continue;
            }
            let child = if rel.is_empty() {
                name_string.clone()
            } else {
                format!("{rel}/{name_string}")
            };
            if meta.is_dir() {
                walk(&entry.path(), &child, out)?;
            } else if is_overlay_whiteout(&meta, &name) {
                let target = name_string
                    .strip_prefix(".wh.")
                    .filter(|rest| !rest.is_empty())
                    .map(|rest| {
                        if rel.is_empty() {
                            rest.to_string()
                        } else {
                            format!("{rel}/{rest}")
                        }
                    })
                    .unwrap_or(child);
                out.push(fold_path_case(&target));
            }
        }
        Ok(())
    }

    let mut out = Vec::new();
    if writable_dir.try_exists()? {
        walk(writable_dir, "", &mut out)?;
    }
    Ok(out)
}

/// The paths (case-folded, `/`-separated) the VFS has recorded as deleted in `writable_dir`.
fn read_whiteout_markers(dir: &Path) -> Result<Vec<String>, DeployError> {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) -> Result<(), DeployError> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if is_reparse_point_or_symlink(&entry.path()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if meta.is_dir() {
                walk(&entry.path(), &child, out)?;
            } else if meta.is_file() {
                if let Some(path) = child.strip_suffix(WHITEOUT_SUFFIX) {
                    if !path.is_empty() {
                        out.push(fold_path_case(path));
                    }
                }
            }
        }
        Ok(())
    }

    let mut out = Vec::new();
    if dir.try_exists()? {
        walk(dir, "", &mut out)?;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Deploy and Undeploy
// ---------------------------------------------------------------------------

/// The file on disk that a planned file's bytes come from: a base file, a content object or a
/// writable-layer file.
pub fn source_path(ctx: &Ctx, source: &FileSource) -> PathBuf {
    match source {
        FileSource::Base { path, .. } => path.clone(),
        FileSource::Content { sha256, .. } => ctx.paths.content_object_path(sha256),
        FileSource::Writable { path } => path.clone(),
        FileSource::Override { path } => path.clone(),
        FileSource::Generated { path, .. } => path.clone(),
    }
}

/// Every path the game will see under `mode`, `/`-separated, sorted and without case-only
/// duplicates: the deployment plan's files, plus the writable layer. The plan leaves the writable
/// layer out under the virtual file system, which shows it on top of the farm, so it is added
/// here. Whiteouts are already applied to the plan, and the writable layer's own files are never
/// hidden by them.
pub fn visible_paths(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
) -> Result<Vec<String>, DeployError> {
    let plan = plan(ctx, instance_id, definition, mode)?;
    visible_paths_of(ctx, instance_id, &plan, RedirectedFolders::Refuse)
}

/// [`visible_paths`] for a plan already made for `instance_id` in the deployment's mode.
pub(crate) fn visible_paths_of(
    ctx: &Ctx,
    instance_id: &str,
    plan: &DeploymentPlan,
    redirects: RedirectedFolders,
) -> Result<Vec<String>, DeployError> {
    let mut paths: Vec<String> = Vec::new();
    let instance_dir = ctx
        .paths
        .instance_dir(instance_id)
        .map_err(|e| DeployError::Other(e.to_string()))?;
    let writable_dir = instance_dir.join("writable");
    if redirects == RedirectedFolders::Refuse
        || redirecting_component(&instance_dir, &writable_dir)?.is_none()
    {
        refuse_reparse_on_the_way(&instance_dir, &writable_dir)?;
        let mut writable_files = Vec::new();
        walk_writable_dir(&writable_dir, Path::new(""), &mut writable_files)?;
        paths.extend(
            writable_files
                .into_iter()
                .map(|file| file.path.as_str().to_string()),
        );
    }
    // The writable layer is the newest change and comes first, so a case-only duplicate keeps it.
    paths.extend(plan.files.iter().map(|file| file.path.as_str().to_string()));
    // One folded key per path (this sorts every path the game sees, so a String per comparison was
    // most of the time in a check).
    paths.sort_by_cached_key(|path| fold_path_case(path));
    paths.dedup_by(|a, b| fold_path_case(a) == fold_path_case(b));
    Ok(paths)
}

/// Whether a game-relative path names an INI file, matched without case.
fn is_ini_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("ini"))
}

/// The first component on the way from `root` to `target` that is a link redirecting a name, if
/// any. `root` itself is not asked about: it is the caller's own choice of folder. A component that
/// does not exist yet cannot point anywhere and ends the walk.
fn redirecting_component(root: &Path, target: &Path) -> Result<Option<PathBuf>, DeployError> {
    let relative = target
        .strip_prefix(root)
        .map_err(|e| DeployError::Other(format!("cannot use '{}': {e}", target.display())))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if agora_game_api::is_a_reparse_point(&meta)
                    && agora_game_api::is_link(&current)
                        .map_err(|e| DeployError::Other(e.to_string()))?
                {
                    return Ok(Some(current));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

/// Refuse a symlink or junction on the way from `root` to `target`, naming it.
fn refuse_reparse_on_the_way(root: &Path, target: &Path) -> Result<(), DeployError> {
    match redirecting_component(root, target)? {
        Some(link) => Err(DeployError::RedirectedFolder {
            path: target.display().to_string(),
            link: link.display().to_string(),
        }),
        None => Ok(()),
    }
}

/// The file on disk whose bytes the game sees at `rel` (a `/`-separated path relative to the game
/// root, matched case-insensitively) under `mode`. The writable layer is on top, so it wins. `None`
/// when no file the game would see has that path.
pub fn visible_file_source(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
    rel: &str,
) -> Result<Option<PathBuf>, DeployError> {
    let instance_dir = ctx
        .paths
        .instance_dir(instance_id)
        .map_err(|e| DeployError::Other(e.to_string()))?;
    let writable = instance_dir.join("writable").join(rel);
    if writable.is_file() {
        return Ok(Some(writable));
    }
    let overrides_root = instance_dir.join("overrides");
    refuse_reparse_on_the_way(&instance_dir, &overrides_root)?;
    let overrides = overrides_root.join(rel);
    refuse_reparse_on_the_way(&instance_dir, &overrides)?;
    if is_ini_path(rel) && overrides.is_file() {
        return Ok(Some(overrides));
    }
    let plan = plan(ctx, instance_id, definition, mode)?;
    Ok(plan
        .files
        .iter()
        .find(|file| fold_path_case(file.path.as_str()) == fold_path_case(rel))
        .map(|file| source_path(ctx, &file.source)))
}

/// The game folder this instance's deployment uses, or would use: `<bases root>/deployments/<leaf>/
/// game`. Unlike [`deployment_dir`] it answers before the folder exists, so a launch can measure the
/// paths a build has not written yet.
pub fn game_folder(ctx: &Ctx, instance_id: &str) -> Result<Option<PathBuf>, DeployError> {
    let manifest = match crate::game_instance::get_manifest(ctx, instance_id) {
        Ok(m) => m,
        Err(crate::game_instance::InstanceError::NotFound(_)) => return Ok(None),
        Err(e) => return Err(DeployError::Other(e.to_string())),
    };
    let base_id = match &manifest.base {
        BaseReference::Pinned { id, .. } => id,
        BaseReference::Unpinned { .. } => return Ok(None),
    };
    let base_manifest_path = ctx.paths.base_manifest_path(base_id);
    if !base_manifest_path.exists() {
        return Ok(None);
    }
    let base_content = std::fs::read_to_string(&base_manifest_path)
        .map_err(|e| DeployError::UnreadableBaseManifest(e.to_string()))?;
    let base_manifest: BaseManifest = serde_json::from_str(&base_content)
        .map_err(|e| DeployError::UnreadableBaseManifest(e.to_string()))?;
    let bases_root = trusted_bases_root(ctx, &base_manifest, base_id)?;
    Ok(Some(
        deployment_folder(&bases_root, instance_id).join("game"),
    ))
}

pub fn deployment_dir(ctx: &Ctx, instance_id: &str) -> Result<Option<PathBuf>, DeployError> {
    let manifest = match crate::game_instance::get_manifest(ctx, instance_id) {
        Ok(m) => m,
        Err(crate::game_instance::InstanceError::NotFound(_)) => return Ok(None),
        Err(e) => return Err(DeployError::Other(e.to_string())),
    };
    let base_id = match &manifest.base {
        BaseReference::Pinned { id, .. } => id,
        BaseReference::Unpinned { .. } => return Ok(None),
    };
    let base_manifest_path = ctx.paths.base_manifest_path(base_id);
    if !base_manifest_path.exists() {
        return Ok(None);
    }
    let base_content = std::fs::read_to_string(&base_manifest_path)
        .map_err(|e| DeployError::UnreadableBaseManifest(e.to_string()))?;
    let base_manifest: BaseManifest = serde_json::from_str(&base_content)
        .map_err(|e| DeployError::UnreadableBaseManifest(e.to_string()))?;
    let bases_root = trusted_bases_root(ctx, &base_manifest, base_id)?;
    let deployment_dir = deployment_folder(&bases_root, instance_id);
    let game_dir = deployment_dir.join("game");
    let record_path = deployment_dir.join("deployment.json");
    if game_dir.exists() && record_path.exists() {
        Ok(Some(game_dir))
    } else {
        Ok(None)
    }
}

fn guard_for(
    ctx: &Ctx,
    instance_id: &str,
    operation: &str,
    allow_while_running: bool,
) -> Result<InstanceGuard, DeployError> {
    if allow_while_running {
        Ok(InstanceGuard::for_mutation_while_running(
            ctx,
            instance_id,
            operation,
        )?)
    } else {
        Ok(InstanceGuard::for_mutation(ctx, instance_id, operation)?)
    }
}

/// Mark the instance's deployment for a rebuild at its next launch, without
/// touching the deployed folder. Removing the record is enough: a deploy that
/// finds no record cannot call the folder up to date.
pub fn mark_for_redeploy(ctx: &Ctx, instance_id: &str) -> Result<(), DeployError> {
    let Some(game_dir) = deployment_dir(ctx, instance_id)? else {
        return Ok(());
    };
    let Some(deployment_dir) = game_dir.parent() else {
        return Ok(());
    };
    match std::fs::remove_file(deployment_dir.join("deployment.json")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DeployError::Other(format!(
            "the deployment record could not be cleared for a rebuild: {error}"
        ))),
    }
}

pub fn deploy(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
) -> Result<DeployOutcome, DeployError> {
    deploy_while_running(
        ctx,
        instance_id,
        definition,
        mode,
        false,
        RedirectedFolders::Refuse,
    )
}

/// [`deploy`], with the user's explicit answers to a running game and to a folder inside the
/// instance that points somewhere else (`RedirectedFolders::Skip` leaves it alone and names it).
pub fn deploy_while_running(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
    allow_while_running: bool,
    redirects: RedirectedFolders,
) -> Result<DeployOutcome, DeployError> {
    let (outcome, _plan) = deploy_checked_while_running::<DeployError>(
        ctx,
        instance_id,
        definition,
        mode,
        allow_while_running,
        redirects,
        |_, _| Ok(()),
    )??;
    Ok(outcome)
}

/// [`deploy`] for a caller that wants to see the plan before anything is built (a launch). The plan
/// is made under the instance's lock, and `before_build` sees it first, so it can refuse the launch
/// with nothing built. It is told whether the folder could not be renamed and so kept its old, longer
/// name, which is what makes a path check's advice different. Returns the outcome and the plan the
/// deployment was built from. The outer `Err` is `before_build`'s refusal; the inner one is the
/// deploy's own error.
pub(crate) fn deploy_checked<E>(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
    redirects: RedirectedFolders,
    before_build: impl FnOnce(&DeploymentPlan, bool) -> Result<(), E>,
) -> Result<Result<(DeployOutcome, DeploymentPlan), DeployError>, E> {
    deploy_checked_while_running(
        ctx,
        instance_id,
        definition,
        mode,
        false,
        redirects,
        before_build,
    )
}

pub(crate) fn deploy_checked_while_running<E>(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
    allow_while_running: bool,
    redirects: RedirectedFolders,
    before_build: impl FnOnce(&DeploymentPlan, bool) -> Result<(), E>,
) -> Result<Result<(DeployOutcome, DeploymentPlan), DeployError>, E> {
    let guard = match guard_for(ctx, instance_id, "deploy", allow_while_running) {
        Ok(guard) => guard,
        Err(error) => return Ok(Err(error)),
    };
    deploy_checked_locked(ctx, &guard, definition, mode, redirects, before_build)
}

pub(crate) fn deploy_checked_locked<E>(
    ctx: &Ctx,
    guard: &InstanceGuard,
    definition: &GameDefinition,
    mode: DeployMode,
    redirects: RedirectedFolders,
    before_build: impl FnOnce(&DeploymentPlan, bool) -> Result<(), E>,
) -> Result<Result<(DeployOutcome, DeploymentPlan), DeployError>, E> {
    let instance_id = guard.instance_id();
    // An interrupted tool swap is put back before anything is deployed (MASTER_SPEC §26.9).
    if let Err(e) = crate::game_tool_swap::recover_game(ctx, definition) {
        return Ok(Err(DeployError::Other(e.to_string())));
    }
    deploy_locked_checked(
        ctx,
        instance_id,
        definition,
        mode,
        None,
        redirects,
        before_build,
    )
}

/// [`deploy`] for a caller that already holds the instance's lock: a tool run holds it for the
/// whole run, and the lock is not re-entrant.
pub(crate) fn deploy_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    definition: &GameDefinition,
    mode: DeployMode,
) -> Result<DeployOutcome, DeployError> {
    deploy_locked_with_copy(ctx, guard.instance_id(), definition, mode, None)
}

/// What [`place_files`] did: the counts, and the record of each file as the folder now holds it.
pub(crate) struct PlacedFiles {
    pub linked: usize,
    pub copied: usize,
    pub copied_bytes: u64,
    pub config_copied: usize,
    pub recorded: Vec<DeployedFileRecord>,
}

/// The executor that writes a plan's files into `root`: a hard link where the plan places a link (a
/// copy when the link fails), a real copy otherwise. Each file is recorded with the placement, size
/// and time it has in `root`. The folders are created first, in one sequential pass; then the files
/// are placed on a bounded pool of threads (MASTER_SPEC §26.5). The record is in plan order, and the
/// first failure in plan order is the one returned. A deployment writes its staging folder with it,
/// and a swap's copy of `Data` writes its copy with it (MASTER_SPEC §26.9), so there is one copy loop.
pub(crate) fn place_files(
    ctx: &Ctx,
    files: &[PlannedFile],
    root: &Path,
) -> Result<PlacedFiles, DeployError> {
    create_planned_dirs(root, files)?;
    let sources: Vec<PathBuf> = files
        .iter()
        .map(|file| source_path(ctx, &file.source))
        .collect();
    let results = run_in_pool(files.len(), placement_threads(files.len()), |index| {
        place_one(
            &sources[index],
            &root.join(files[index].path.as_str()),
            &files[index],
        )
    })?;

    let mut placed = PlacedFiles {
        linked: 0,
        copied: 0,
        copied_bytes: 0,
        config_copied: 0,
        recorded: Vec::with_capacity(results.len()),
    };
    for (file, result) in files.iter().zip(results) {
        if file.is_config_copy {
            placed.config_copied += 1;
        }
        if result.linked {
            placed.linked += 1;
        } else {
            placed.copied += 1;
            placed.copied_bytes += result.size;
        }
        placed.recorded.push(result.record);
    }
    Ok(placed)
}

/// Whether a file in a farm differs from its record (MASTER_SPEC §26.9): a size change is a change;
/// an unchanged time is not; a linked file that moved in time is a change, since a link is the content
/// object itself; a copy whose time moved is compared byte for byte with its source. Link capture and
/// a swap's copy both decide change this way.
pub(crate) fn farm_file_differs(
    ctx: &Ctx,
    file: &FarmFile,
    recorded: &DeployedFileRecord,
) -> Result<bool, DeployError> {
    if file.size != recorded.size {
        return Ok(true);
    }
    if file.modified_unix_ms == recorded.modified_unix_ms {
        return Ok(false);
    }
    if recorded.placement == Placement::Link {
        return Ok(true);
    }
    let source = source_path(ctx, &recorded.source);
    Ok(std::fs::read(&file.abs_path)? != std::fs::read(&source)?)
}

/// [`deploy_locked`], with one content layer deployed as copies (see [`plan_with_copy`]). The
/// deployment's fingerprint records the copies, so a deployment made this way is not mistaken for
/// the ordinary one. The caller discards it when its run is over.
pub(crate) fn deploy_locked_with_copy(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
    copy_layer: Option<&str>,
) -> Result<DeployOutcome, DeployError> {
    let (outcome, _plan) = deploy_locked_checked::<DeployError>(
        ctx,
        instance_id,
        definition,
        mode,
        copy_layer,
        RedirectedFolders::Refuse,
        |_, _| Ok(()),
    )??;
    Ok(outcome)
}

/// The leaf name an instance's deployment folder has under `<bases root>/deployments`: sixteen hex
/// characters of the SHA-256 of its id.
///
/// The folder holds the game's own writes as well as Agora's files, so its name is stable for the
/// instance and derived from the instance id alone. The id is a slug of up to 40 characters plus six
/// hex, and every character of it is added to the full path of every deployed file: on Windows the
/// Creation Engine games stop opening files at 260, which was eight hundred files of one player's
/// setup (see [`crate::deployed_paths`]). Sixteen characters take 31 of the 47 off, and 64 bits need
/// no collision policy: the folder no longer depends on what else happens to be on disk.
pub fn deployment_leaf(instance_id: &str) -> String {
    let digest = Sha256::digest(instance_id.as_bytes());
    format!("{digest:x}")[..16].to_string()
}

/// The folder this instance's deployment is in, or the folder it would get.
///
/// One function decides this, so the deploy, a launch, a tool run, the swap copy and a deletion
/// agree. It answers with the older folder - named after the whole instance id - while that one has
/// not been renamed yet ([`adopt_deployment_folder`]), and with the short name otherwise.
pub fn deployment_folder(bases_root: &Path, instance_id: &str) -> PathBuf {
    deployment_folder_in(&bases_root.join("deployments"), instance_id)
}

fn deployment_folder_in(deployments: &Path, instance_id: &str) -> PathBuf {
    let short = deployments.join(deployment_leaf(instance_id));
    let legacy = deployments.join(instance_id);
    // A folder of each name is a leftover from a version switch; the short one is the one in use.
    if short.exists() {
        return short;
    }
    if legacy.is_dir() {
        return legacy;
    }
    short
}

/// Whether a deployment's game folder still sits under the folder's old, longer name: a rename a
/// launch makes ([`adopt_deployment_folder`]) has not happened yet, so every path in it is longer
/// than it needs to be, and a path check's advice is about freeing the folder, not the data root.
pub fn folder_kept_its_old_name(game_folder: &Path, instance_id: &str) -> bool {
    let leaf = deployment_leaf(instance_id);
    game_folder.parent().and_then(Path::file_name) != Some(OsStr::new(leaf.as_str()))
}

/// Which instance a deployment folder says it belongs to, from its farm marker: the id Agora wrote
/// when it made the folder. `None` when there is no marker, or it cannot be read.
pub(crate) fn deployment_owner(folder: &Path) -> Option<String> {
    let bytes = std::fs::read(folder.join(FARM_FILE)).ok()?;
    let owner = String::from_utf8(bytes).ok()?;
    let owner = owner.trim();
    if owner.is_empty() {
        None
    } else {
        Some(owner.to_string())
    }
}

/// The folder a deploy uses, and what there is to say about it.
struct AdoptedFolder {
    path: PathBuf,
    /// The folder kept its old, longer name because the rename could not be made.
    kept_old_name: bool,
    /// What to tell the user about the folder, if anything.
    note: Option<String>,
}

/// Decide the folder a deploy uses, renaming one an earlier release made under the instance's lock.
///
/// The folder is renamed, never rebuilt: the game and the tools write into it, so its files are the
/// player's. A rename that cannot be made (a file in use) keeps the old folder in use for this run
/// and says so, rather than leaving half a deployment. Two folders at once are a leftover from a
/// version switch: the short one is used, the other is named for the user and left alone.
///
/// A folder whose farm marker names another instance is refused, never renamed or harvested: an
/// instance id can be chosen (`--id`), so a folder named after this instance's id can be someone
/// else's. Call it with the instance's lock held, before anything reads the folder.
fn adopt_deployment_folder(
    ctx: &Ctx,
    deployments: &Path,
    instance_id: &str,
) -> Result<AdoptedFolder, DeployError> {
    let short = deployments.join(deployment_leaf(instance_id));
    let legacy = deployments.join(instance_id);
    if short.exists() {
        let note = legacy.is_dir().then(|| {
            format!(
                "An older copy of the game's folder from an earlier version of Agora is still at \
                 '{}'. It is not used any more; delete it once you have checked it.",
                legacy.display()
            )
        });
        return Ok(AdoptedFolder {
            path: short,
            kept_old_name: false,
            note,
        });
    }
    if !legacy.is_dir() {
        return Ok(AdoptedFolder {
            path: short,
            kept_old_name: false,
            note: None,
        });
    }
    if let Some(owner) = deployment_owner(&legacy) {
        if owner != instance_id {
            return Err(DeployError::Other(format!(
                "the deployed folder '{}' belongs to another game instance, so it was neither \
                 renamed nor used. If that copy is no longer needed, delete it and deploy again.",
                legacy.display()
            )));
        }
    }
    let renamed = if ctx.test_seams.rename_fault_fires(&legacy) {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    } else {
        std::fs::rename(&legacy, &short)
    };
    match renamed {
        Ok(()) => Ok(AdoptedFolder {
            path: short,
            kept_old_name: false,
            note: None,
        }),
        Err(error) => Ok(AdoptedFolder {
            path: legacy,
            kept_old_name: true,
            note: Some(format!(
                "The game's folder still has its old, longer name, because it could not be renamed: \
                 {error}. Long files may fail to open until it is. Close anything using the folder, \
                 then launch again: Agora shortens its name then."
            )),
        }),
    }
}

/// Where a deployment goes: the instance, its base, and the folders the deployment uses.
struct DeployTarget {
    manifest: crate::game_instance::GameInstanceManifest,
    base_id: String,
    base_manifest: BaseManifest,
    deployment_dir: PathBuf,
    game_dir: PathBuf,
    /// The folder kept its old, longer name because it could not be renamed.
    kept_old_name: bool,
    /// What to tell the user about the folder, if anything.
    note: Option<String>,
}

fn deploy_target(ctx: &Ctx, instance_id: &str) -> Result<DeployTarget, DeployError> {
    let manifest = crate::game_instance::get_manifest(ctx, instance_id).map_err(|e| match e {
        crate::game_instance::InstanceError::NotFound(id) => DeployError::InstanceNotFound(id),
        other => DeployError::Other(other.to_string()),
    })?;

    let base_id = match &manifest.base {
        BaseReference::Pinned { id, .. } => id.clone(),
        BaseReference::Unpinned { .. } => {
            return Err(DeployError::UnpinnedInstance(instance_id.to_string()));
        }
    };

    let base_manifest_path = ctx.paths.base_manifest_path(&base_id);
    if !base_manifest_path.exists() {
        return Err(DeployError::BaseNotFound(base_id));
    }
    let base_content = std::fs::read_to_string(&base_manifest_path)
        .map_err(|e| DeployError::UnreadableBaseManifest(e.to_string()))?;
    let base_manifest: BaseManifest = serde_json::from_str(&base_content)
        .map_err(|e| DeployError::UnreadableBaseManifest(e.to_string()))?;

    let bases_root = trusted_bases_root(ctx, &base_manifest, &base_id)?;
    // A deployment folder made by an earlier release is renamed before anything reads it, so this
    // run uses one folder and never two. A rename that cannot be made keeps the old name.
    let adopted = adopt_deployment_folder(ctx, &bases_root.join("deployments"), instance_id)?;
    // A folder whose own marker names another instance is never harvested or built into, whatever
    // its name: the id it was found under can have been chosen by that instance's owner.
    if let Some(owner) = deployment_owner(&adopted.path) {
        if owner != instance_id {
            return Err(DeployError::Other(format!(
                "the deployed folder '{}' belongs to another game instance, so this instance was \
                 not deployed into it",
                adopted.path.display()
            )));
        }
    }
    let game_dir = adopted.path.join("game");
    Ok(DeployTarget {
        manifest,
        base_id,
        base_manifest,
        deployment_dir: adopted.path,
        game_dir,
        kept_old_name: adopted.kept_old_name,
        note: adopted.note,
    })
}

/// The deploy, with the lock held. The plan is made once here, `before_build` sees it before the
/// farm is checked or built, and the deployment is built from that same plan (unless harvesting
/// changed the instance, in which case the plan is made again, as it always was).
fn deploy_locked_checked<E>(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
    copy_layer: Option<&str>,
    redirects: RedirectedFolders,
    before_build: impl FnOnce(&DeploymentPlan, bool) -> Result<(), E>,
) -> Result<Result<(DeployOutcome, DeploymentPlan), DeployError>, E> {
    let target = match deploy_target(ctx, instance_id) {
        Ok(target) => target,
        Err(e) => return Ok(Err(e)),
    };

    let game_present = deployment_entry(&target.deployment_dir, "game", RedirectedFolders::Refuse)
        .and_then(require)
        .and_then(|path| Ok(path.try_exists()?));
    let game_present = match game_present {
        Ok(present) => present,
        Err(error) => return Ok(Err(error)),
    };
    if game_present {
        let running = crate::game_launch::processes_running_from(&target.game_dir);
        // A process Agora could not identify may be running from the farm: refused the same way.
        if running.may_be_running() {
            return Ok(Err(DeployError::ProcessesRunning(running.describe())));
        }
    }

    // A `view` list is written before the plan so the plan can carry its rendered file.
    if let Err(e) = sync_view_orders_locked(ctx, instance_id, definition, &target, redirects) {
        return Ok(Err(e));
    }

    let plan = match plan_inner(
        ctx,
        instance_id,
        definition,
        mode,
        copy_layer,
        None,
        true,
        redirects,
    ) {
        Ok(plan) => plan,
        Err(e) => return Ok(Err(e)),
    };
    before_build(&plan, target.kept_old_name)?;
    Ok(build_deployment(
        ctx,
        instance_id,
        definition,
        mode,
        copy_layer,
        target,
        plan,
        redirects,
    ))
}

/// Build the deployment from `plan`, or keep the one in place when it is up to date. Runs under the
/// instance lock.
#[allow(clippy::too_many_arguments)]
fn build_deployment(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    mode: DeployMode,
    copy_layer: Option<&str>,
    target: DeployTarget,
    plan: DeploymentPlan,
    redirects: RedirectedFolders,
) -> Result<(DeployOutcome, DeploymentPlan), DeployError> {
    let DeployTarget {
        manifest,
        base_id,
        base_manifest,
        deployment_dir,
        note,
        ..
    } = target;
    // A build always refuses a redirected farm entry, whatever the caller chose: it has nowhere to
    // write the folder, the record and the markers, and a deployment that quietly left them out
    // would show the game no files at all. The override covers the harvest and the teardown, which
    // is where a link can be skipped without losing the deployment.
    let game_dir = require(deployment_entry(
        &deployment_dir,
        "game",
        RedirectedFolders::Refuse,
    )?)?;
    let record_path = require(deployment_entry(
        &deployment_dir,
        "deployment.json",
        RedirectedFolders::Refuse,
    )?)?;
    let updating = require(deployment_entry(
        &deployment_dir,
        UPDATING_FILE,
        RedirectedFolders::Refuse,
    )?)?;
    let removing = require(deployment_entry(
        &deployment_dir,
        REMOVING_FILE,
        RedirectedFolders::Refuse,
    )?)?;
    let farm = require(deployment_entry(
        &deployment_dir,
        FARM_FILE,
        RedirectedFolders::Refuse,
    )?)?;
    let mut current_plan = plan;

    // Check if current deployment is up to date. A marker left by an update that stopped partway
    // makes it not up to date (MASTER_SPEC §26.5).
    if record_path.try_exists()? && game_dir.try_exists()? && !updating.try_exists()? {
        if let Ok(content) = std::fs::read_to_string(&record_path) {
            if let Ok(record) = serde_json::from_str::<DeploymentRecord>(&content) {
                if record.fingerprint == current_plan.fingerprint
                    && record.mode == mode
                    && record.instance_id == instance_id
                {
                    let own_copy_items: std::collections::HashSet<&str> = manifest
                        .layers
                        .layers()
                        .iter()
                        .filter(|l| l.enabled && l.own_copy)
                        .filter_map(|l| match &l.source {
                            LayerSource::Content { content } => Some(content.as_str()),
                            _ => None,
                        })
                        .collect();
                    if farm_matches_record(
                        &game_dir,
                        &record,
                        &PathRules::new(definition),
                        &own_copy_items,
                    ) {
                        let plugins = activate_plugins(
                            ctx,
                            instance_id,
                            definition,
                            &manifest,
                            &base_manifest,
                            &current_plan,
                            links_view(mode, &current_plan),
                        )?;
                        return Ok((DeployOutcome::UpToDate { plugins, note }, current_plan));
                    }
                }
            }
        }
    }

    // Existing deployment is not up to date. A farm whose update stopped partway (the marker is
    // there) is not trusted: it is discarded without a harvest, and built again. A farm being torn
    // down is finished the same way: its missing files are not the game's deletions. Otherwise the
    // farm is harvested first, then updated in place where it can be, and discarded where it cannot.
    let mut skipped_farm_entries: Vec<String> = Vec::new();
    let harvest = if updating.try_exists()? {
        discard_untrusted_farm(&deployment_dir)?;
        None
    } else if removing.try_exists()? {
        // Finish the teardown the marker announced, without harvesting what is left of it.
        skipped_farm_entries.extend(remove_farm_and_record(&deployment_dir, redirects)?);
        None
    } else if record_path.try_exists()? {
        let harvested = harvest_changes(ctx, instance_id, &deployment_dir, &manifest, redirects)?;
        // If anything was harvested into the writable layer, re-compute the plan
        if !harvested.report.is_empty() {
            current_plan = plan_inner(
                ctx,
                instance_id,
                definition,
                mode,
                copy_layer,
                None,
                true,
                redirects,
            )?;
        }
        match plan_in_place(ctx, &game_dir, &harvested, &current_plan, &base_id) {
            Some((kept, remove, place)) => {
                let applied = apply_in_place(
                    ctx,
                    &deployment_dir,
                    InPlaceUpdate {
                        instance_id: instance_id.to_string(),
                        base_id: base_id.clone(),
                        mode,
                        plan: current_plan,
                        harvest: harvested.report,
                        kept,
                        remove,
                        place,
                    },
                )?;
                let plugins = activate_plugins(
                    ctx,
                    instance_id,
                    definition,
                    &manifest,
                    &base_manifest,
                    &applied.plan,
                    links_view(mode, &applied.plan),
                )?;
                let outcome = DeployOutcome::Built {
                    linked: applied.linked,
                    copied: applied.copied,
                    copied_bytes: applied.copied_bytes,
                    config_copied: applied.config_copied,
                    kept: applied.kept,
                    removed: applied.removed,
                    harvest: Some(applied.harvest),
                    plugins,
                    skipped_farm_entries,
                    note,
                };
                return Ok((outcome, applied.plan));
            }
            None => {
                // The farm is taken away as the full rebuild takes it (harvest, then delete).
                skipped_farm_entries.extend(remove_farm_and_record(&deployment_dir, redirects)?);
                Some(harvested.report)
            }
        }
    } else if game_dir.try_exists()? {
        // A farm with no record is the state a stop between the rename and the record leaves. If
        // Agora's own marker says it built the folder it is rebuilt; otherwise it is moved aside,
        // never deleted, so no deploy is stuck behind it.
        if farm.try_exists()? {
            discard_untrusted_farm(&deployment_dir)?;
        } else {
            move_unproven_farm_aside(&deployment_dir)?;
        }
        None
    } else {
        None
    };

    // Build the new deployment
    std::fs::create_dir_all(&deployment_dir)?;
    if !farm.try_exists()? {
        std::fs::write(farm, instance_id.as_bytes())?;
    }
    let unique = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
    let staging_dir = deployment_dir.join(format!("game.partial-{unique}"));
    std::fs::create_dir_all(&staging_dir)?;
    protect::grant_delete_child(&staging_dir)?;

    let mut guard = StagingGuard {
        path: &staging_dir,
        active: true,
    };

    let placed = place_files(ctx, &current_plan.files, &staging_dir)?;
    let linked_count = placed.linked;
    let copied_count = placed.copied;
    let copied_bytes = placed.copied_bytes;
    let config_copied_count = placed.config_copied;
    let recorded_files = placed.recorded;

    // Rename staging folder to game folder
    std::fs::rename(&staging_dir, &game_dir)?;
    guard.active = false;

    // Write deployment.json atomically
    let record = DeploymentRecord {
        instance_id: instance_id.to_string(),
        base_id,
        mode,
        fingerprint: current_plan.fingerprint.clone(),
        files: recorded_files,
        deployed_at_unix_ms: now_unix_ms(),
    };
    let tmp_record_path = deployment_dir.join(format!("deployment.json.tmp-{unique}"));
    let record_bytes = serde_json::to_vec(&record)?;
    std::fs::write(&tmp_record_path, record_bytes)?;
    std::fs::rename(&tmp_record_path, &record_path)?;

    // The deployment is in place; now the game's plugin list has to name its plugins.
    let plugins = activate_plugins(
        ctx,
        instance_id,
        definition,
        &manifest,
        &base_manifest,
        &current_plan,
        links_view(mode, &current_plan),
    )?;

    Ok((
        DeployOutcome::Built {
            linked: linked_count,
            copied: copied_count,
            copied_bytes,
            config_copied: config_copied_count,
            kept: 0,
            removed: 0,
            harvest,
            plugins,
            skipped_farm_entries,
            note,
        },
        current_plan,
    ))
}

/// The plan of this deployment when it is linked, which is the Links view the load order reads.
/// `None` for another mode: the caller plans the Links view itself.
fn links_view(mode: DeployMode, plan: &DeploymentPlan) -> Option<&DeploymentPlan> {
    (mode == DeployMode::Links).then_some(plan)
}

/// The most threads that place a deployment's files at once (MASTER_SPEC §26.5). Linking and copying
/// are disk-bound, so past a few threads more do not help.
const PLACEMENT_THREADS_MAX: usize = 8;

/// The planned files' folders, each created once, parents before children. This sequential pass
/// comes before the parallel placement, so no two threads create the same folder.
fn create_planned_dirs(staging: &Path, files: &[PlannedFile]) -> Result<(), DeployError> {
    let dirs: BTreeSet<PathBuf> = files
        .iter()
        .filter_map(|file| {
            staging
                .join(file.path.as_str())
                .parent()
                .map(Path::to_path_buf)
        })
        .collect();
    for dir in &dirs {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// One planned file as it was placed.
#[derive(Debug)]
struct PlacedFile {
    record: DeployedFileRecord,
    /// True when it was placed as a hard link; false when it was copied.
    linked: bool,
    /// The planned size, which is what a copy adds to the deployment's copied bytes.
    size: u64,
}

fn placement_threads(files: usize) -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(PLACEMENT_THREADS_MAX)
        .min(files)
        .max(1)
}

/// Place one file: a hard link when the plan says so and the link can be made, else a copy. The
/// record gets the placed file's size and time from the file itself.
fn place_one(source: &Path, dest: &Path, file: &PlannedFile) -> Result<PlacedFile, DeployError> {
    let (linked, placement) = match file.placement {
        Placement::Link => match std::fs::hard_link(source, dest) {
            Ok(()) => (true, Placement::Link),
            // A link that cannot be made is a copy, and the record says so.
            Err(_) => {
                copy_owned(source, dest)?;
                (false, Placement::Copy)
            }
        },
        Placement::Copy => {
            copy_owned(source, dest)?;
            (false, Placement::Copy)
        }
    };
    let meta = std::fs::metadata(dest)?;
    Ok(PlacedFile {
        record: DeployedFileRecord {
            path: file.path.clone(),
            source: file.source.clone(),
            placement,
            size: meta.len(),
            modified_unix_ms: get_modified_unix_ms(&meta),
            linked_identity: if linked {
                crate::game_base::get_file_identity(dest)
            } else {
                None
            },
        },
        linked,
        size: file.size,
    })
}

/// Run `job(0)` to `job(count - 1)` on `threads` threads, and return the results in index order.
/// Indices are handed out in order, and a failure stops new work from starting; the jobs already
/// started finish. Every index before a failed one has been handed out, so the first error in index
/// order is the error a sequential run would have stopped at.
fn run_in_pool<T, F>(count: usize, threads: usize, job: F) -> Result<Vec<T>, DeployError>
where
    T: Send,
    F: Fn(usize) -> Result<T, DeployError> + Sync,
{
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let finished: Vec<Vec<(usize, Result<T, DeployError>)>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.max(1))
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        if failed.load(Ordering::Acquire) {
                            break;
                        }
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= count {
                            break;
                        }
                        let result = job(index);
                        if result.is_err() {
                            failed.store(true, Ordering::Release);
                        }
                        done.push((index, result));
                    }
                    done
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| match worker.join() {
                Ok(done) => done,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    });
    let mut results: Vec<(usize, Result<T, DeployError>)> =
        finished.into_iter().flatten().collect();
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

/// The size of every entry under `root`, keyed by its `/`-separated path relative to `root`, from
/// one listing: a directory's listing carries each entry's size, so no file is opened. Reparse points
/// are left out, and a folder that cannot be listed is skipped. A path missing from the map must be
/// looked up on its own, so an answer never depends on what the listing left out.
fn farm_sizes(root: &Path) -> std::collections::HashMap<String, u64> {
    let mut sizes = std::collections::HashMap::new();
    let mut folders = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, rel)) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if is_reparse_point_or_symlink(&entry.path()) {
                continue;
            }
            let key = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if meta.is_dir() {
                folders.push((entry.path(), key.clone()));
            }
            sizes.insert(key, meta.len());
        }
    }
    sizes
}

/// Whether the game folder still holds every file the record names, at the size it was deployed
/// with. A file the game is expected to rewrite (a declared write, a small config copy, or a file of
/// an own-copy layer) is not checked. A file the listing does not have is looked up on its own, so
/// the answer is the one a per-file lookup gives.
fn farm_matches_record(
    game_dir: &Path,
    record: &DeploymentRecord,
    rules: &PathRules,
    own_copy_items: &std::collections::HashSet<&str>,
) -> bool {
    let sizes = farm_sizes(game_dir);
    record.files.iter().all(|f| {
        let path = f.path.as_str();
        let is_own_copy = matches!(
            &f.source,
            FileSource::Content { item_id, .. } if own_copy_items.contains(item_id.as_str())
        );
        if f.placement == Placement::Copy
            && (rules.is_declared_write(path)
                || (f.size <= 1024 * 1024 && rules.is_copy_pattern(path))
                || is_own_copy)
        {
            return true;
        }
        let len = match sizes.get(path) {
            Some(&len) => Ok(len),
            None => std::fs::metadata(game_dir.join(path)).map(|m| m.len()),
        };
        matches!(len, Ok(len) if len == f.size)
    })
}

/// The game definition's path patterns, compiled once per plan or check. Gives the answers of
/// [`GameDefinition::is_copy_pattern`] and [`GameDefinition::is_declared_write`], which parse the
/// patterns again on every call.
struct PathRules {
    copy: Vec<CompiledGlob>,
    declared: Vec<CompiledGlob>,
}

impl PathRules {
    fn new(definition: &GameDefinition) -> Self {
        let copy = DEFAULT_COPY_PATTERNS
            .iter()
            .copied()
            .chain(definition.copy_patterns.iter().map(String::as_str))
            .map(|pattern| CompiledGlob::new(&fold_path_case(pattern)))
            .collect();
        let declared = definition
            .declared_writes
            .iter()
            .map(|pattern| CompiledGlob::new(&fold_path_case(pattern)))
            .collect();
        Self { copy, declared }
    }

    /// The path as the definition's matchers see it: a valid relative path, lower-cased.
    fn normalized(path: &str) -> Option<String> {
        RelPath::new(path)
            .ok()
            .map(|rel| fold_path_case(rel.as_str()))
    }

    /// [`Self::is_copy_pattern`] for a path already run through [`Self::normalized`].
    fn is_copy_normalized(&self, normalized: &str) -> bool {
        self.copy.iter().any(|glob| glob.matches(normalized))
    }

    /// [`Self::is_declared_write`] for a path already run through [`Self::normalized`].
    fn is_declared_normalized(&self, normalized: &str) -> bool {
        self.declared.iter().any(|glob| glob.matches(normalized))
    }

    fn is_copy_pattern(&self, path: &str) -> bool {
        Self::normalized(path)
            .is_some_and(|normalized| self.copy.iter().any(|glob| glob.matches(&normalized)))
    }

    fn is_declared_write(&self, path: &str) -> bool {
        Self::normalized(path)
            .is_some_and(|normalized| self.declared.iter().any(|glob| glob.matches(&normalized)))
    }
}

/// Bring every `view` load order up to date before a launch plans anything. The caller holds the
/// instance lock. `instance` lists are left to `activate_plugins`, which needs the deployment plan.
fn sync_view_orders_locked(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    target: &DeployTarget,
    redirects: RedirectedFolders,
) -> Result<(), DeployError> {
    if !definition
        .load_orders
        .iter()
        .any(|rule| rule.destination == LoadOrderDestination::View)
    {
        return Ok(());
    }
    // A plan without the freshly synced view files still names every content file, which is all
    // `desired_plugins` reads.
    let plan = plan_inner(
        ctx,
        instance_id,
        definition,
        DeployMode::Links,
        None,
        None,
        true,
        redirects,
    )?;
    sync_view_orders_from(ctx, instance_id, definition, target, &plan)
}

fn sync_view_orders_from(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    target: &DeployTarget,
    plan: &DeploymentPlan,
) -> Result<(), DeployError> {
    let content_layer_items: Vec<String> = target
        .manifest
        .layers
        .layers()
        .iter()
        .filter_map(|layer| match &layer.source {
            LayerSource::Content { content } => Some(content.clone()),
            _ => None,
        })
        .collect();
    let base_paths: Vec<&str> = target
        .base_manifest
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    let store = crate::game_instance::effective_store(
        ctx,
        &definition.id,
        &target.base_manifest.runtime.store,
        &target.base_manifest.source_location,
    )
    .map_err(|error| DeployError::Other(error.to_string()))?;
    for rule in &definition.load_orders {
        if rule.destination != LoadOrderDestination::View {
            continue;
        }
        let desired = crate::game_plugins::desired_plugins(
            rule,
            &content_layer_items,
            plan,
            base_paths.iter().copied(),
        );
        crate::game_plugins::sync_locked_in_with_view(
            ctx,
            instance_id,
            definition,
            Some(&rule.id),
            &store,
            &desired,
            Some(plan),
        )
        .map_err(|e| DeployError::Other(format!("cannot sync load order '{}': {e}", rule.id)))?;
    }
    Ok(())
}

/// [`sync_view_orders_locked`] for a caller without the lock: a launch preparation.
pub(crate) fn sync_view_orders(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    redirects: RedirectedFolders,
) -> Result<(), DeployError> {
    let _guard = guard_for(ctx, instance_id, "view-load-order", false)?;
    if !definition
        .load_orders
        .iter()
        .any(|rule| rule.destination == LoadOrderDestination::View)
    {
        return Ok(());
    }
    let target = deploy_target(ctx, instance_id)?;
    sync_view_orders_locked(ctx, instance_id, definition, &target, redirects)
}

/// Name the plugins the content layers deploy in the instance's plugin list (when the game
/// declares one), before the list is swapped in for a launch. Runs under the instance lock.
fn activate_plugins(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    manifest: &crate::game_instance::GameInstanceManifest,
    base_manifest: &BaseManifest,
    plan: &DeploymentPlan,
    links: Option<&DeploymentPlan>,
) -> Result<Option<crate::game_plugins::PluginSyncReport>, DeployError> {
    if definition.load_orders.is_empty() {
        return Ok(None);
    }
    let content_layer_items: Vec<String> = manifest
        .layers
        .layers()
        .iter()
        .filter_map(|l| match &l.source {
            LayerSource::Content { content } => Some(content.clone()),
            _ => None,
        })
        .collect();
    let base_paths: Vec<&str> = base_manifest
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    let mut all = crate::game_plugins::PluginSyncReport::default();
    let store = crate::game_instance::effective_store(
        ctx,
        &definition.id,
        &base_manifest.runtime.store,
        &base_manifest.source_location,
    )
    .map_err(|error| DeployError::Other(error.to_string()))?;
    for rule in &definition.load_orders {
        let desired = crate::game_plugins::desired_plugins(
            rule,
            &content_layer_items,
            plan,
            base_paths.iter().copied(),
        );
        if let Some(report) = crate::game_plugins::sync_locked_in_with_view(
            ctx,
            instance_id,
            definition,
            Some(&rule.id),
            &store,
            &desired,
            links,
        )? {
            all.added.extend(report.added);
            all.removed.extend(report.removed);
            all.warnings.extend(report.warnings);
        }
    }
    Ok(Some(all))
}

pub fn undeploy(ctx: &Ctx, instance_id: &str) -> Result<HarvestReport, DeployError> {
    undeploy_while_running(ctx, instance_id, false, RedirectedFolders::Refuse)
}

/// [`undeploy`], with the user's explicit answer to a running game.
pub fn undeploy_while_running(
    ctx: &Ctx,
    instance_id: &str,
    allow_while_running: bool,
    redirects: RedirectedFolders,
) -> Result<HarvestReport, DeployError> {
    let guard = guard_for(ctx, instance_id, "undeploy", allow_while_running)?;
    undeploy_locked(ctx, &guard, redirects)
}

/// [`undeploy`] with the instance's guard already held.
pub(crate) fn undeploy_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    redirects: RedirectedFolders,
) -> Result<HarvestReport, DeployError> {
    let instance_id = guard.instance_id();
    let manifest = crate::game_instance::get_manifest(ctx, instance_id).map_err(|e| match e {
        crate::game_instance::InstanceError::NotFound(id) => DeployError::InstanceNotFound(id),
        other => DeployError::Other(other.to_string()),
    })?;

    let base_id = match &manifest.base {
        BaseReference::Pinned { id, .. } => id,
        BaseReference::Unpinned { .. } => return Ok(HarvestReport::default()),
    };

    let base_manifest_path = ctx.paths.base_manifest_path(base_id);
    if !base_manifest_path.exists() {
        return Ok(HarvestReport::default());
    }
    let base_content = std::fs::read_to_string(&base_manifest_path)
        .map_err(|e| DeployError::UnreadableBaseManifest(e.to_string()))?;
    let base_manifest: BaseManifest = serde_json::from_str(&base_content)
        .map_err(|e| DeployError::UnreadableBaseManifest(e.to_string()))?;

    let bases_root = trusted_bases_root(ctx, &base_manifest, base_id)?;
    let deployment_dir = deployment_folder(&bases_root, instance_id);

    // An entry Agora cannot reach without going through a link is named and left alone when the
    // caller chose to skip: nothing below it is harvested, deleted, or even asked about. Each of
    // these decides the whole operation, so the report says which entry stopped it.
    let skipped = |name: &str| HarvestReport {
        skipped_farm_entries: vec![name.to_string()],
        ..HarvestReport::default()
    };
    let Some(game_dir) = deployment_entry(&deployment_dir, "game", redirects)? else {
        return Ok(skipped("game"));
    };
    let Some(record_path) = deployment_entry(&deployment_dir, "deployment.json", redirects)? else {
        return Ok(skipped("deployment.json"));
    };
    let Some(removing) = deployment_entry(&deployment_dir, REMOVING_FILE, redirects)? else {
        // Whether a teardown was in progress cannot be told, so nothing is harvested or deleted.
        return Ok(skipped(REMOVING_FILE));
    };

    if game_dir.try_exists()? {
        let running = crate::game_launch::processes_running_from(&game_dir);
        if running.may_be_running() {
            return Err(DeployError::ProcessesRunning(running.describe()));
        }
    }

    if removing.try_exists()? {
        // A teardown stopped part way. Finish it; what is missing from the half-removed farm is
        // not the game's deletions.
        let mut report = HarvestReport::default();
        report
            .skipped_farm_entries
            .extend(remove_farm_and_record(&deployment_dir, redirects)?);
        return Ok(report);
    }

    if record_path.try_exists()? {
        harvest_internal(ctx, instance_id, &deployment_dir, &manifest, redirects)
    } else {
        Ok(HarvestReport::default())
    }
}

/// A file in a deployed game folder, as it is on disk now.
pub(crate) struct FarmFile {
    pub rel_path: RelPath,
    pub size: u64,
    pub modified_unix_ms: i64,
    pub abs_path: PathBuf,
}

/// One difference between a deployed game folder and its record (MASTER_SPEC §26.9).
pub(crate) enum FarmChange<'a> {
    /// The record names the file, and the comparison says it changed.
    Changed {
        recorded: &'a DeployedFileRecord,
        file: FarmFile,
    },
    /// The folder holds a file the record does not name.
    Added(FarmFile),
}

/// How a deployed game folder differs from its record. Harvest and a tool run that captures from
/// links both compare through [`compare_farm`], so they cannot disagree about what changed.
pub(crate) struct FarmDiff<'a> {
    /// Changed and added files, in case-folded path order.
    pub changes: Vec<FarmChange<'a>>,
    /// Recorded files the folder no longer has, in the record's order.
    pub missing: Vec<&'a DeployedFileRecord>,
}

/// Compare the game folder under `game_dir` with `record`. `differs` says whether a file the record
/// names has changed: harvest compares size and time, a tool run that captures from links compares
/// bytes where the file was copied.
pub(crate) fn compare_farm<'a>(
    game_dir: &Path,
    record: &'a DeploymentRecord,
    differs: &mut dyn FnMut(&FarmFile, &DeployedFileRecord) -> Result<bool, DeployError>,
) -> Result<FarmDiff<'a>, DeployError> {
    let mut current: BTreeMap<String, FarmFile> = BTreeMap::new();
    walk_farm(game_dir, Path::new(""), &mut current)?;

    let mut record_map: BTreeMap<String, &'a DeployedFileRecord> = BTreeMap::new();
    for f in &record.files {
        record_map.insert(fold_path_case(f.path.as_str()), f);
    }

    let missing = record
        .files
        .iter()
        .filter(|f| !current.contains_key(&fold_path_case(f.path.as_str())))
        .collect();

    let mut changes = Vec::new();
    for (lower_path, file) in current {
        match record_map.get(&lower_path) {
            Some(recorded) => {
                if differs(&file, recorded)? {
                    changes.push(FarmChange::Changed { recorded, file });
                }
            }
            None => changes.push(FarmChange::Added(file)),
        }
    }
    Ok(FarmDiff { changes, missing })
}

/// Every file under `root`, keyed by case-folded path. Links and other reparse points are skipped.
fn walk_farm(
    root: &Path,
    rel: &Path,
    out: &mut BTreeMap<String, FarmFile>,
) -> Result<(), DeployError> {
    let cur = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    for entry in std::fs::read_dir(&cur)? {
        let entry = entry?;
        let abs_path = entry.path();
        let meta = entry.metadata()?;
        // Asked of the entry itself, not of what `metadata()` followed.
        if is_reparse_point_or_symlink(&abs_path) {
            continue;
        }
        let child_rel = rel.join(entry.file_name());
        if meta.is_dir() {
            walk_farm(root, &child_rel, out)?;
        } else if meta.is_file() {
            let rel_str = child_rel.to_string_lossy().replace('\\', "/");
            let rel_path = RelPath::new(rel_str)
                .map_err(|e| DeployError::Other(format!("invalid game file path: {e}")))?;
            let mtime = get_modified_unix_ms(&meta);
            out.insert(
                fold_path_case(rel_path.as_str()),
                FarmFile {
                    rel_path,
                    size: meta.len(),
                    modified_unix_ms: mtime,
                    abs_path,
                },
            );
        }
    }
    Ok(())
}

/// The fingerprint of the deployment an instance's game runs from, read from its record without
/// planning again. `None` when the instance is not deployed or the record cannot be read: the
/// launch manifest says nothing rather than guessing.
pub fn deployed_fingerprint(ctx: &Ctx, instance_id: &str) -> Option<String> {
    let game_dir = deployment_dir(ctx, instance_id).ok()??;
    read_deployment_record(game_dir.parent()?)
        .ok()
        .map(|record| record.fingerprint)
}

/// The record of what a deployment put in its game folder.
pub(crate) fn read_deployment_record(
    deployment_dir: &Path,
) -> Result<DeploymentRecord, DeployError> {
    let record_content = std::fs::read_to_string(deployment_dir.join("deployment.json"))?;
    serde_json::from_str(&record_content)
        .map_err(|e| DeployError::CorruptDeployment(format!("unreadable deployment.json: {e}")))
}

/// Take a deployment away without harvesting it: its game folder and record go, and nothing is
/// copied into the writable layer. For a tool run that has captured its writes already, whose
/// farm must not become the game's own (MASTER_SPEC §26.9).
pub(crate) fn discard_deployment(
    deployment_dir: &Path,
    instance_id: &str,
) -> Result<(), DeployError> {
    // A tool run's farm is thrown away inside Agora's own flow: nothing there has a user answer
    // attached, so every entry is reached strictly and a link stops it.
    let strict = RedirectedFolders::Refuse;
    validate_deployment_safety(deployment_dir, instance_id, strict)?;
    let game_dir = require(deployment_entry(deployment_dir, "game", strict)?)?;
    let record_path = require(deployment_entry(deployment_dir, "deployment.json", strict)?)?;
    if game_dir.try_exists()? {
        std::fs::remove_dir_all(game_dir)?;
    }
    remove_file_if_present(&record_path)?;
    Ok(())
}

fn writable_entry(
    instance_dir: &Path,
    relative: &str,
    redirects: RedirectedFolders,
) -> Result<Option<PathBuf>, DeployError> {
    let path = RelPath::strict(format!("writable/{relative}"))
        .map_err(|e| DeployError::Other(e.to_string()))?;
    match join_under(instance_dir, &path) {
        Ok(joined) => Ok(Some(joined)),
        Err(agora_game_api::PathError::LinkOnTheWay { .. })
            if redirects == RedirectedFolders::Skip =>
        {
            Ok(None)
        }
        Err(agora_game_api::PathError::LinkOnTheWay { path, link }) => {
            Err(DeployError::RedirectedFolder { path, link })
        }
        Err(e) => Err(DeployError::Other(e.to_string())),
    }
}

fn remove_file_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Copy a changed or new game file into the writable layer, and clear any deletion marker for it.
///
/// A file whose way into the writable layer goes through a link is left alone and named when
/// [`RedirectedFolders::Skip`] was chosen: the copy and the marker go together, so writing the file
/// while a marker Agora cannot remove still hid it would lose the bytes from the game's view.
fn copy_to_writable(
    instance_dir: &Path,
    file: &FarmFile,
    report: &mut HarvestReport,
    redirects: RedirectedFolders,
) -> Result<(), DeployError> {
    let rel = file.rel_path.as_str();
    let marker = format!("{WHITEOUT_DIR}/{rel}{WHITEOUT_SUFFIX}");
    let Some(dest) = writable_entry(instance_dir, rel, redirects)? else {
        report.skip_file(&file.rel_path);
        return Ok(());
    };
    let Some(marker) = writable_entry(instance_dir, &marker, redirects)? else {
        report.skip_file(&file.rel_path);
        return Ok(());
    };
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Asked again now the folders exist: what the walk could not see before is checked too.
    let Some(dest) = writable_entry(instance_dir, rel, redirects)? else {
        report.skip_file(&file.rel_path);
        return Ok(());
    };
    copy_owned(&file.abs_path, &dest)?;
    remove_file_if_present(&marker)?;
    report.copied_to_writable.push(file.rel_path.clone());
    Ok(())
}

/// What harvesting a farm found (see [`harvest_changes`]).
struct HarvestedFarm {
    report: HarvestReport,
    /// The record the farm was compared with.
    record: DeploymentRecord,
    /// Lower-cased paths of the recorded files that are changed or missing on disk, whether or not
    /// the harvest copied or whited them out.
    differing: HashSet<String>,
    /// The files the farm has that the record does not name. The harvest copied each one to the
    /// writable layer.
    unrecorded: Vec<RelPath>,
}

/// The harvest of a deployed farm: its changes are copied into the writable layer and its
/// deletions whited out, exactly as a full rebuild always did. The farm and its record are left
/// where they are, for the caller to delete or update in place (MASTER_SPEC §26.5).
///
/// A file whose way into the writable layer, or whose farm entry on the way, is a link is left
/// alone and named when [`RedirectedFolders::Skip`] was chosen; nothing is read, written or deleted
/// through the link.
fn harvest_changes(
    ctx: &Ctx,
    instance_id: &str,
    deployment_dir: &Path,
    manifest: &crate::game_instance::GameInstanceManifest,
    redirects: RedirectedFolders,
) -> Result<HarvestedFarm, DeployError> {
    // Guard safety checks
    validate_deployment_safety(deployment_dir, instance_id, redirects)?;
    let record = read_deployment_record(deployment_dir)?;

    let instance_dir = ctx
        .paths
        .instance_dir(instance_id)
        .map_err(|e| DeployError::Other(e.to_string()))?;
    let mut report = HarvestReport::default();
    let mut new_whiteouts = Vec::new();
    let mut differing = HashSet::new();
    let mut unrecorded = Vec::new();

    // A farm folder Agora cannot reach without going through a link is not compared at all: what it
    // points at is not this farm's, and reading it as changes would copy another folder's files in.
    let Some(game_dir) = deployment_entry(deployment_dir, "game", redirects)? else {
        report.skipped_farm_entries.push("game".to_string());
        differing = record
            .files
            .iter()
            .map(|f| fold_path_case(f.path.as_str()))
            .collect();
        return Ok(HarvestedFarm {
            report,
            record,
            differing,
            unrecorded,
        });
    };

    // A missing game folder is a deployment to build again, not a user who deleted every file:
    // reading it as deletions would white out the whole instance and delete its writable files.
    if !game_dir.try_exists()? {
        differing = record
            .files
            .iter()
            .map(|f| fold_path_case(f.path.as_str()))
            .collect();
        return Ok(HarvestedFarm {
            report,
            record,
            differing,
            unrecorded,
        });
    }

    // 1. Files the game folder changed or added: copied to the writable layer. A recorded file is
    // changed when its size, time or hard-link identity differs. A changed base file is also
    // named in the report.
    let diff = compare_farm(&game_dir, &record, &mut |file, recorded| {
        if file.size != recorded.size || file.modified_unix_ms != recorded.modified_unix_ms {
            return Ok(true);
        }
        if let Some(identity) = recorded.linked_identity {
            return Ok(crate::game_base::get_file_identity(&file.abs_path) != Some(identity));
        }
        // Older records have no identity. The content source still names its original bytes.
        if let (Placement::Link, FileSource::Content { sha256, .. }) =
            (recorded.placement, &recorded.source)
        {
            return Ok(crate::helpers::hash_file_sha256(&file.abs_path)? != *sha256);
        }
        Ok(false)
    })?;
    for change in diff.changes {
        match change {
            FarmChange::Changed { recorded, file } => {
                differing.insert(path_key(recorded.path.as_str()));
                copy_to_writable(&instance_dir, &file, &mut report, redirects)?;
                if let (
                    Placement::Link,
                    FileSource::Base {
                        linked_to_store, ..
                    },
                ) = (recorded.placement, &recorded.source)
                {
                    report.base_files_changed.push(BaseFileChanged {
                        path: file.rel_path.clone(),
                        linked_to_store: *linked_to_store,
                    });
                }
            }
            FarmChange::Added(file) => {
                unrecorded.push(file.rel_path.clone());
                copy_to_writable(&instance_dir, &file, &mut report, redirects)?;
            }
        }
    }

    // 2. Recorded files the game folder no longer has
    for rec_file in diff.missing {
        differing.insert(path_key(rec_file.path.as_str()));
        match rec_file.source {
            FileSource::Writable { .. } => {
                match writable_entry(&instance_dir, rec_file.path.as_str(), redirects)? {
                    Some(dest) => {
                        remove_file_if_present(&dest)?;
                        report.writable_files_removed.push(rec_file.path.clone());
                    }
                    None => report.skip_file(&rec_file.path),
                }
            }
            _ => {
                new_whiteouts.push(rec_file.path.clone());
                report.whiteouts_added.push(rec_file.path.clone());
            }
        }
    }

    // 3. Update writable layer in instance manifest if needed
    let has_writable_layer = manifest
        .layers
        .layers()
        .iter()
        .any(|l| matches!(l.source, LayerSource::Writable { .. }));

    if !report.copied_to_writable.is_empty() || !new_whiteouts.is_empty() || has_writable_layer {
        let mut layers_vec = manifest.layers.layers().to_vec();
        let existing_writable_idx = layers_vec
            .iter()
            .position(|l| matches!(l.source, LayerSource::Writable { .. }));

        if let Some(idx) = existing_writable_idx {
            let mut current_whiteouts = layers_vec[idx].whiteouts.clone();
            for nw in new_whiteouts {
                let nw_lower = fold_path_case(nw.as_str());
                if !current_whiteouts
                    .iter()
                    .any(|w| fold_path_case(w.as_str()) == nw_lower)
                {
                    current_whiteouts.push(nw);
                }
            }
            // If any copied_to_writable path was previously whited out, un-whiteout it
            for cw in &report.copied_to_writable {
                let cw_lower = fold_path_case(cw.as_str());
                current_whiteouts.retain(|w| fold_path_case(w.as_str()) != cw_lower);
            }
            layers_vec[idx].whiteouts = current_whiteouts;
        } else {
            let writable_layer = Layer {
                id: LayerId::new("writable").map_err(DeployError::Id)?,
                enabled: true,
                mount_path: RelPath::default(),
                source_path: RelPath::default(),
                source: LayerSource::Writable {
                    path: RelPath::new("writable")
                        .map_err(|e| DeployError::Other(format!("invalid rel path: {e}")))?,
                },
                whiteouts: new_whiteouts,
                own_copy: false,
            };
            let insert_pos = layers_vec
                .iter()
                .position(|l| l.source.rank() > 4)
                .unwrap_or(layers_vec.len());
            layers_vec.insert(insert_pos, writable_layer);
        }

        let mut updated_manifest = manifest.clone();
        updated_manifest.layers = LayerStack::new(layers_vec)?;
        write_instance_manifest_atomic(ctx, instance_id, &updated_manifest)?;
    }

    Ok(HarvestedFarm {
        report,
        record,
        differing,
        unrecorded,
    })
}

/// The whole harvest: [`harvest_changes`], then the farm and its record are deleted.
fn harvest_internal(
    ctx: &Ctx,
    instance_id: &str,
    deployment_dir: &Path,
    manifest: &crate::game_instance::GameInstanceManifest,
    redirects: RedirectedFolders,
) -> Result<HarvestReport, DeployError> {
    let harvested = harvest_changes(ctx, instance_id, deployment_dir, manifest, redirects)?;
    let mut report = harvested.report;
    report
        .skipped_farm_entries
        .extend(remove_farm_and_record(deployment_dir, redirects)?);
    Ok(report)
}

/// Delete a deployment's game folder and its record. The teardown is marked before anything goes,
/// so a stop part way is finished as a teardown; a folder Agora cannot prove it built is refused.
///
/// Returns the entries it left alone because a folder on the way to them is a link, when
/// [`RedirectedFolders::Skip`] was chosen: those, and everything below them, stay where they are.
fn remove_farm_and_record(
    deployment_dir: &Path,
    redirects: RedirectedFolders,
) -> Result<Vec<String>, DeployError> {
    let game_dir = deployment_entry(deployment_dir, "game", redirects)?;
    let record_path = deployment_entry(deployment_dir, "deployment.json", redirects)?;
    let marker = deployment_entry(deployment_dir, REMOVING_FILE, redirects)?;
    let farm = deployment_entry(deployment_dir, FARM_FILE, redirects)?;
    let mut skipped = Vec::new();
    for (name, entry) in [
        ("game", &game_dir),
        ("deployment.json", &record_path),
        (REMOVING_FILE, &marker),
        (FARM_FILE, &farm),
    ] {
        if entry.is_none() {
            skipped.push(name.to_string());
        }
    }

    let record_present = match &record_path {
        Some(path) => path.try_exists()?,
        None => false,
    };
    let marker_present = match &marker {
        Some(path) => path.try_exists()?,
        None => false,
    };
    let game_present = match &game_dir {
        Some(path) => path.try_exists()?,
        None => false,
    };
    if game_present && !record_present && !marker_present {
        return Err(DeployError::InvalidDeploymentDir(format!(
            "refusing to delete '{}': no deployment record or teardown marker beside it",
            game_dir
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        )));
    }
    if record_present {
        // A marker Agora cannot reach is not a marker it may rename the record onto: the record
        // stays, and the next deploy finds the farm as the record describes it.
        if let (Some(record), Some(marker)) = (&record_path, &marker) {
            if marker_present {
                std::fs::remove_file(record)?;
            } else {
                std::fs::rename(record, marker)?;
            }
        }
    }
    if game_present {
        if let Some(game_dir) = &game_dir {
            std::fs::remove_dir_all(game_dir)?;
        }
    }
    for leftover in [&marker, &farm].into_iter().flatten() {
        remove_file_if_present(leftover)?;
    }
    Ok(skipped)
}

// ---------------------------------------------------------------------------
// In-place updates (MASTER_SPEC §26.5)
// ---------------------------------------------------------------------------
//
// A deployment whose plan changed is updated in place where it can be: the recorded files the
// new plan still has, unchanged, stay; the others are removed and placed again. Before the first
// change to the farm the record is renamed to `deployment.json.updating`, and the new record is
// written, and the marker removed, only after the last one. A marker left behind (a crash, or an
// error part way) means the farm is not trusted: the next deploy discards it and builds it again.

/// The code of a launch warning about the deployment folder's own name, so an adapter can tell it
/// from another warning without matching on the message.
pub const FOLDER_NOTE_CODE: &str = "DEPLOYED_FOLDER_NOTE";

/// The record, set aside while its farm is updated in place.
const UPDATING_FILE: &str = "deployment.json.updating";
/// Written before a farm is torn down, so a stop part way is finished as a teardown and never
/// read as the game having deleted files.
const REMOVING_FILE: &str = "deployment.json.removing";
/// Marks a folder as a farm Agora built. A farm without its record can be rebuilt from it.
const FARM_FILE: &str = "deployment.json.farm";

/// The updating marker of a deployment folder.
fn updating_marker(deployment_dir: &Path) -> PathBuf {
    deployment_dir.join(UPDATING_FILE)
}

/// A path as the record and the plan compare it: case-folded, as the farm's own paths are keyed.
fn path_key(path: &str) -> String {
    fold_path_case(path)
}

/// One in-place update's claim on the context's armed test stop, and the record of whether it
/// stopped this update.
///
/// The stop is claimed from the context by the update that runs, so it cannot be spent by another
/// update sharing the context: two instances updated at once on clones of one context each get
/// their own, and an update that fails for its own reasons does not discard its farm because some
/// other update was stopped.
struct InPlaceStop {
    /// Changes still to make before the armed stop fires; `None` when nothing is armed for this
    /// update, which is always the case in production.
    changes_left: Option<usize>,
    /// Whether this update stopped at the seam.
    stopped: bool,
}

impl InPlaceStop {
    /// Claim the context's armed stop for this update. One atomic load when nothing is armed.
    fn claim(ctx: &Ctx) -> Self {
        Self {
            changes_left: ctx.test_seams.claim_update_fault(),
            stopped: false,
        }
    }

    /// Stop the update here if it claims a stop at this change.
    fn fault_point(&mut self, ctx: &Ctx) -> Result<(), DeployError> {
        match self.changes_left {
            Some(0) => {
                self.changes_left = None;
                self.stopped = true;
                ctx.test_seams.note_update_stop();
                Err(DeployError::Other(
                    "injected stop during an in-place update".into(),
                ))
            }
            Some(remaining) => {
                self.changes_left = Some(remaining - 1);
                Ok(())
            }
            None => Ok(()),
        }
    }
}

/// The changes an in-place update makes to a farm: the recorded files it keeps (by path key), the
/// farm paths it removes, and the planned files it places.
type InPlaceChanges = (
    HashMap<String, DeployedFileRecord>,
    Vec<RelPath>,
    Vec<PlannedFile>,
);

/// What an in-place update is to do, worked out before the farm is changed.
struct InPlaceUpdate {
    instance_id: String,
    base_id: String,
    mode: DeployMode,
    plan: DeploymentPlan,
    harvest: HarvestReport,
    kept: HashMap<String, DeployedFileRecord>,
    remove: Vec<RelPath>,
    place: Vec<PlannedFile>,
}

/// What an in-place update did.
struct InPlaceApplied {
    plan: DeploymentPlan,
    harvest: HarvestReport,
    linked: usize,
    copied: usize,
    copied_bytes: u64,
    config_copied: usize,
    kept: usize,
    removed: usize,
}

/// Whether a record's path is a plain relative path: no empty, `.` or `..` parts, no root or drive.
fn is_plain_path(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

/// Whether a folder of a farm is a folder, and not a link to one: the folder itself, or nothing
/// there yet. Removing or placing through a link would act outside the farm.
fn folder_is_plain(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.is_dir() && !is_reparse_point_or_symlink(path),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Whether every folder on the way to `rel` (the folders above the file itself) is plain. `cache`
/// remembers each folder's answer, since a plan shares most of its folders.
fn folders_on_path_are_plain(
    game_dir: &Path,
    rel: &str,
    cache: &mut HashMap<String, bool>,
) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let mut folder = String::new();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        if !folder.is_empty() {
            folder.push('/');
        }
        folder.push_str(part);
        let plain = *cache
            .entry(folder.clone())
            .or_insert_with(|| folder_is_plain(&game_dir.join(&folder)));
        if !plain {
            return false;
        }
    }
    true
}

/// Work out the in-place update of a farm from its harvest and the plan it must now match. `None`
/// when the farm must be built again instead: another base, a record that does not name plain
/// paths, a missing game folder, or a folder on the way to a changed file that is not a folder.
fn plan_in_place(
    ctx: &Ctx,
    game_dir: &Path,
    harvested: &HarvestedFarm,
    plan: &DeploymentPlan,
    base_id: &str,
) -> Option<InPlaceChanges> {
    if harvested.record.base_id != base_id || !game_dir.is_dir() {
        return None;
    }
    let mut recorded: HashMap<String, &DeployedFileRecord> = HashMap::new();
    for rec in &harvested.record.files {
        let path = rec.path.as_str();
        if !is_plain_path(path) || recorded.insert(path_key(path), rec).is_some() {
            return None;
        }
    }
    let mut planned: HashMap<String, &PlannedFile> = HashMap::new();
    for file in &plan.files {
        if planned.insert(path_key(file.path.as_str()), file).is_some() {
            return None;
        }
    }

    // A recorded file is kept when the plan has it the same way (source, placement and size), and
    // the harvest found it as the record has it. The writable layer is always placed again: the game
    // and the instance's own tools both write there, and the record cannot tell what changed.
    let mut kept = HashMap::new();
    let mut remove = Vec::new();
    let mut link_limit = HashMap::new();
    for (key, &rec) in &recorded {
        let same_in_plan = planned.get(key).is_some_and(|file| {
            fold_path_case(file.path.as_str()) == fold_path_case(rec.path.as_str())
                && file.source == rec.source
                && (file.placement == rec.placement
                    || (file.placement == Placement::Link
                        && rec.placement == Placement::Copy
                        && at_link_limit(&mut link_limit, ctx, &file.source)))
                && file.size == rec.size
                && !matches!(
                    file.source,
                    FileSource::Writable { .. } | FileSource::Override { .. }
                )
        });
        if same_in_plan && !harvested.differing.contains(key) {
            kept.insert(key.clone(), rec.clone());
        } else {
            remove.push(rec.path.clone());
        }
    }
    // A file the farm has that the record does not name was harvested just now; it leaves the farm.
    remove.extend(harvested.unrecorded.iter().cloned());
    remove.sort();

    let place: Vec<PlannedFile> = plan
        .files
        .iter()
        .filter(|file| !kept.contains_key(&path_key(file.path.as_str())))
        .cloned()
        .collect();

    // Removing a folder, or writing into one, must not go through a link out of the farm.
    for rel in &remove {
        let path = game_dir.join(rel.as_str());
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
            return None;
        }
    }
    let mut folders = HashMap::new();
    let all_plain = remove
        .iter()
        .map(RelPath::as_str)
        .chain(place.iter().map(|file| file.path.as_str()))
        .all(|rel| folders_on_path_are_plain(game_dir, rel, &mut folders));
    if !all_plain {
        return None;
    }
    Some((kept, remove, place))
}

/// Whether the file a planned link points at already has as many links as the file system allows.
/// Then a deployment holds a copy of the same bytes where it planned a link, and an update in place
/// keeps that copy: NTFS allows 1,023 links to one file, and identical bytes share one content object,
/// so a mod with thousands of identical files (terrain `.btt` stubs) gets copies past the limit. On
/// the user's instance 15,533 such copies were placed again on every deploy. A copy kept for any other
/// reason, such as an own-copy setting since turned off, is replaced by the link a rebuild would make.
/// Answered once per source.
fn at_link_limit(cache: &mut HashMap<String, bool>, ctx: &Ctx, source: &FileSource) -> bool {
    let path = source_path(ctx, source);
    let key = path.to_string_lossy().into_owned();
    *cache
        .entry(key)
        .or_insert_with(|| crate::content_store::place::at_link_limit(&path))
}

/// Remove one file of a farm. A file that is already gone is not an error: the record may name a
/// file the game deleted, which the harvest has whited out.
///
/// A link to a protected content object can be deleted only through its folder's
/// `FILE_DELETE_CHILD` grant, which a farm's root receives when it is built and its folders inherit.
/// Granting it again on every update would cost a walk of the whole farm (Windows propagates the
/// inheritable entry to every file: ~24 s for 198k files), so it is granted only when a removal is
/// refused, and the removal is tried once more.
fn remove_farm_file(game_dir: &Path, rel: &RelPath) -> Result<(), DeployError> {
    let path = game_dir.join(rel.as_str());
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            protect::grant_delete_child(game_dir)?;
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// Remove the folders that removing `removed` left empty, from the file's folder upward. A folder
/// that still holds something stops the climb, and so does the farm's root.
fn remove_emptied_folders(game_dir: &Path, removed: &[RelPath]) {
    for rel in removed {
        let mut folder = Path::new(rel.as_str()).parent();
        while let Some(rel_folder) = folder {
            if rel_folder.as_os_str().is_empty()
                || std::fs::remove_dir(game_dir.join(rel_folder)).is_err()
            {
                break;
            }
            folder = rel_folder.parent();
        }
    }
}

/// Carry out an in-place update: remove, place, then write the new record and remove the marker.
/// Runs under the instance lock, with the harvest already done. An error part way takes the
/// half-updated farm away, as a failed full build always left no farm behind; a stop (a crash, or
/// the test seam's) leaves the marker for the next deploy to discard.
fn apply_in_place(
    ctx: &Ctx,
    deployment_dir: &Path,
    update: InPlaceUpdate,
) -> Result<InPlaceApplied, DeployError> {
    let record_path = deployment_dir.join("deployment.json");
    let marker = updating_marker(deployment_dir);

    // The record is set aside before the first change. From here, a stop leaves the marker behind.
    std::fs::rename(&record_path, &marker)?;

    // This update's own claim on the context's armed test stop: an update that was not stopped
    // discards its half-done farm even when another update sharing the context was.
    let mut stop = InPlaceStop::claim(ctx);
    match apply_marked(ctx, deployment_dir, update, &mut stop) {
        Ok(applied) => Ok(applied),
        Err(err) => {
            if !stop.stopped {
                // Best effort: if this fails the marker is still there, and the next deploy discards it.
                let _ = discard_untrusted_farm(deployment_dir);
            }
            Err(err)
        }
    }
}

/// The changes of an in-place update, once the record is set aside: remove, place, and write the
/// new record and remove the marker.
fn apply_marked(
    ctx: &Ctx,
    deployment_dir: &Path,
    update: InPlaceUpdate,
    stop: &mut InPlaceStop,
) -> Result<InPlaceApplied, DeployError> {
    let game_dir = deployment_dir.join("game");
    let record_path = deployment_dir.join("deployment.json");
    let marker = updating_marker(deployment_dir);
    let InPlaceUpdate {
        instance_id,
        base_id,
        mode,
        plan,
        harvest,
        mut kept,
        remove,
        place,
    } = update;

    for rel in &remove {
        stop.fault_point(ctx)?;
        remove_farm_file(&game_dir, rel)?;
    }
    stop.fault_point(ctx)?;
    let placed = place_files(ctx, &place, &game_dir)?;
    remove_emptied_folders(&game_dir, &remove);

    let kept_count = kept.len();
    let PlacedFiles {
        linked,
        copied,
        copied_bytes,
        config_copied,
        recorded,
    } = placed;
    let mut placed_by_key: HashMap<String, DeployedFileRecord> = recorded
        .into_iter()
        .map(|rec| (path_key(rec.path.as_str()), rec))
        .collect();
    // The new record lists the files in plan order, as a full build does.
    let mut files = Vec::with_capacity(plan.files.len());
    for file in &plan.files {
        let key = path_key(file.path.as_str());
        let rec = kept
            .remove(&key)
            .or_else(|| placed_by_key.remove(&key))
            .ok_or_else(|| {
                DeployError::Other(format!(
                    "in-place update left '{}' without a record",
                    file.path
                ))
            })?;
        files.push(rec);
    }

    let record = DeploymentRecord {
        instance_id,
        base_id,
        mode,
        fingerprint: plan.fingerprint.clone(),
        files,
        deployed_at_unix_ms: now_unix_ms(),
    };
    let unique = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
    let tmp_record_path = deployment_dir.join(format!("deployment.json.tmp-{unique}"));
    std::fs::write(&tmp_record_path, serde_json::to_vec(&record)?)?;
    std::fs::rename(&tmp_record_path, &record_path)?;
    std::fs::remove_file(&marker)?;

    Ok(InPlaceApplied {
        plan,
        harvest,
        linked,
        copied,
        copied_bytes,
        config_copied,
        kept: kept_count,
        removed: remove.len(),
    })
}

/// Discard a farm whose update stopped partway, or whose record is missing. Nothing is harvested
/// from it: its state is not known. The markers go last, so a stop during the discard leaves the
/// next deploy to discard again.
fn discard_untrusted_farm(deployment_dir: &Path) -> Result<(), DeployError> {
    // Reached only after a build's own entry checks, which refuse a redirected folder: a build
    // cannot skip the folder it is about to write.
    let strict = RedirectedFolders::Refuse;
    let record_path = require(deployment_entry(deployment_dir, "deployment.json", strict)?)?;
    remove_file_if_present(&record_path)?;
    let game_dir = require(deployment_entry(deployment_dir, "game", strict)?)?;
    if game_dir.try_exists()? {
        std::fs::remove_dir_all(&game_dir)?;
    }
    for marker in [UPDATING_FILE, REMOVING_FILE, FARM_FILE] {
        remove_file_if_present(&require(deployment_entry(deployment_dir, marker, strict)?)?)?;
    }
    Ok(())
}

/// Move a farm folder Agora cannot prove it built out of the way, instead of deleting it. The
/// folder is kept beside the deployment, named so a person can find it.
fn move_unproven_farm_aside(deployment_dir: &Path) -> Result<PathBuf, DeployError> {
    let game_dir = require(deployment_entry(
        deployment_dir,
        "game",
        RedirectedFolders::Refuse,
    )?)?;
    let unique = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
    let aside = deployment_dir.join(format!("game.unproven-{unique}"));
    std::fs::rename(&game_dir, &aside)?;
    Ok(aside)
}

// ---------------------------------------------------------------------------
// Content Layer Management
// ---------------------------------------------------------------------------

pub fn add_content(
    ctx: &Ctx,
    instance_id: &str,
    item_id_or_prefix: &str,
    mount_path: Option<&str>,
    source_path: Option<&str>,
) -> Result<Layer, DeployError> {
    add_content_while_running(
        ctx,
        instance_id,
        item_id_or_prefix,
        mount_path,
        source_path,
        false,
    )
}

/// [`add_content`], with the user's explicit answer to a running game.
pub fn add_content_while_running(
    ctx: &Ctx,
    instance_id: &str,
    item_id_or_prefix: &str,
    mount_path: Option<&str>,
    source_path: Option<&str>,
    allow_while_running: bool,
) -> Result<Layer, DeployError> {
    let guard = guard_for(ctx, instance_id, "content-add", allow_while_running)?;
    add_content_locked(ctx, &guard, item_id_or_prefix, mount_path, source_path)
}

/// [`add_content`] for a caller that already holds the instance guard.
pub fn add_content_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    item_id_or_prefix: &str,
    mount_path: Option<&str>,
    source_path: Option<&str>,
) -> Result<Layer, DeployError> {
    let instance_id = guard.instance_id();
    let item_id = crate::content_store::resolve_item_id(ctx, item_id_or_prefix)?;
    let _item = crate::content_store::get_item(ctx, &item_id)?;

    let mut manifest =
        crate::game_instance::get_manifest(ctx, instance_id).map_err(|e| match e {
            crate::game_instance::InstanceError::NotFound(id) => DeployError::InstanceNotFound(id),
            other => DeployError::Other(other.to_string()),
        })?;

    for l in manifest.layers.layers() {
        if let LayerSource::Content { content } = &l.source {
            if content == &item_id {
                return Err(DeployError::ContentAlreadyPresent(item_id));
            }
        }
    }

    let prefix_16 = item_prefix_16(&item_id);
    let layer_id = LayerId::new(format!("content:{prefix_16}")).map_err(DeployError::Id)?;

    let mount_rel = match mount_path {
        Some(p) if !p.trim().is_empty() => {
            RelPath::new(p).map_err(|e| DeployError::Other(format!("invalid mount path: {e}")))?
        }
        _ => RelPath::default(),
    };

    let source_rel = match source_path {
        Some(p) if !p.trim().is_empty() => {
            RelPath::new(p).map_err(|e| DeployError::Other(format!("invalid source path: {e}")))?
        }
        _ => RelPath::default(),
    };

    let new_layer = Layer {
        id: layer_id,
        enabled: true,
        mount_path: mount_rel,
        source_path: source_rel,
        source: LayerSource::Content {
            content: item_id.clone(),
        },
        whiteouts: Vec::new(),
        own_copy: false,
    };

    let mut layers = manifest.layers.layers().to_vec();
    let insert_pos = layers
        .iter()
        .position(|l| l.source.rank() > 2)
        .unwrap_or(layers.len());
    layers.insert(insert_pos, new_layer.clone());

    // A recovery point before the change, the way an install into a Minecraft
    // instance takes one. The instance lock is already held.
    crate::game_snapshot::snapshot_before_change_locked(ctx, instance_id, "before-content-add")
        .map_err(DeployError::Other)?;

    // The item has to be there when the layer that names it is published: a removal that ran
    // between the read above and this write would have freed the objects the layer needs. So the
    // store lock is taken after the instance guard this caller holds (the documented order, so two
    // writers and a collection cannot deadlock), the item is read again inside that hold, and the
    // manifest is written under it (MASTER_SPEC §32.8).
    let _store = ctx
        .lock_manager
        .acquire(
            crate::lock_manager::LockResource::ContentStore,
            "content-add-layer",
        )
        .map_err(|e| DeployError::Other(e.to_string()))?;
    let _item = crate::content_store::get_item(ctx, &item_id)?;
    manifest.layers = LayerStack::new(layers)?;
    write_instance_manifest_atomic(ctx, instance_id, &manifest)?;
    drop(_store);

    Ok(new_layer)
}

/// Where a content item goes in an instance, by its game's content layout. This is the one placement
/// rule: `games instance content add` and the catalog install both apply it (MASTER_SPEC §26.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacementDecision {
    /// Place the item: under `mount_path` (empty for the game root or the data folder) and from
    /// `source_path` inside the archive (empty for the archive's root).
    Place {
        mount_path: String,
        source_path: String,
        reason: String,
    },
    /// The archive has a FOMOD installer, so it is not placed as it stands.
    Installer {
        reason: String,
        top_level: Vec<String>,
    },
    /// No rule places these files; the caller must say where they go. `note` explains a rule
    /// whose `when` could not be judged, in words for the player.
    Unknown {
        top_level: Vec<String>,
        note: Option<String>,
    },
}

pub fn decide_placement(
    item: &crate::content_store::ContentItem,
    layout: &agora_game_api::ContentLayout,
) -> PlacementDecision {
    decide_placement_with(item, layout, &[], None, None)
}

/// [`decide_placement`] with the game's content rules (first match wins) and the facts their
/// `when` asks about, then the layout, then `classify` (MASTER_SPEC §30.12).
pub fn decide_placement_with(
    item: &crate::content_store::ContentItem,
    layout: &agora_game_api::ContentLayout,
    rules: &[agora_game_api::ContentRule],
    facts: Option<&dyn agora_game_api::ConditionFacts>,
    classify: Option<agora_game_api::PlacementClassify<'_>>,
) -> PlacementDecision {
    let files: Vec<RelPath> = item.files.iter().map(|file| file.path.clone()).collect();
    decide_placement_for_files(&item.name, &files, layout, rules, facts, classify)
}

pub(crate) fn decide_placement_for_files(
    name: &str,
    files: &[RelPath],
    layout: &agora_game_api::ContentLayout,
    rules: &[agora_game_api::ContentRule],
    facts: Option<&dyn agora_game_api::ConditionFacts>,
    classify: Option<agora_game_api::PlacementClassify<'_>>,
) -> PlacementDecision {
    match agora_game_api::suggest_placement_with_rules(files, layout, rules, facts, name, classify)
    {
        agora_game_api::Suggestion::Place {
            source_path,
            mount_path,
            reason,
        } => PlacementDecision::Place {
            mount_path: mount_path.as_str().to_string(),
            source_path: source_path.as_str().to_string(),
            reason,
        },
        agora_game_api::Suggestion::Installer { reason } => {
            let mut top_level: Vec<String> = files
                .iter()
                .filter_map(|file| file.as_str().split('/').next().map(str::to_string))
                .collect();
            top_level.sort();
            top_level.dedup();
            PlacementDecision::Installer { reason, top_level }
        }
        agora_game_api::Suggestion::Unknown { top_level, note } => {
            PlacementDecision::Unknown { top_level, note }
        }
    }
}

/// Runs a package's `classify` hook only when neither a content rule nor the layout placed the
/// item (MASTER_SPEC §30.12). A hook failure is kept so the caller reports it instead of showing
/// the Unknown prompt as though the hook had nothing to say.
pub(crate) struct PlacementClassifier<'a> {
    ctx: &'a Ctx,
    instance_id: &'a str,
    definition: &'a GameDefinition,
    error: std::cell::RefCell<Option<GameError>>,
}

impl<'a> PlacementClassifier<'a> {
    pub(crate) fn new(ctx: &'a Ctx, instance_id: &'a str, definition: &'a GameDefinition) -> Self {
        Self {
            ctx,
            instance_id,
            definition,
            error: std::cell::RefCell::new(None),
        }
    }

    pub(crate) fn run(&self, item_name: &str, files: &[RelPath]) -> Option<Suggestion> {
        let package = self.ctx.games.package_for(&self.definition.id).cloned()?;
        let manifest = match crate::game_instance::get_manifest(self.ctx, self.instance_id) {
            Ok(manifest) => manifest,
            Err(error) => {
                *self.error.borrow_mut() = Some(GameError {
                    code: "ERR_INSTANCE_FAILED".into(),
                    message: error.to_string(),
                });
                return None;
            }
        };
        let context = crate::game_instance::hook_context_from_manifest(
            self.instance_id,
            &manifest,
            self.definition,
        );
        match crate::game_registry::block_on_hook(package.classify(
            context,
            item_name,
            files.to_vec(),
        )) {
            Ok(suggestion) => suggestion,
            Err(error) => {
                *self.error.borrow_mut() = Some(error);
                None
            }
        }
    }

    pub(crate) fn take_error(self) -> Option<GameError> {
        self.error.into_inner()
    }
}

// ---------------------------------------------------------------------------
// Adding a stored item to an instance by the game's content rules
// ---------------------------------------------------------------------------

/// A Thunderstore package that was added the way the game's BepInEx layout describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThunderstoreAdded {
    /// The package's name from its `manifest.json`.
    pub package_name: String,
    pub package_id: String,
    pub version: String,
    pub summary: String,
    /// Dependencies the package names that the instance does not have.
    pub missing_dependencies: Vec<String>,
}

/// What [`add_to_instance`] did.
#[derive(Debug, Clone)]
pub enum AddToInstance {
    /// The item is a layer of the instance now.
    Added {
        /// The item the layer holds: the one asked for, or for a Thunderstore package the item
        /// derived from it.
        item_id: String,
        layer: Box<Layer>,
        /// Why the item went where it did, when the content rules chose (not for a package).
        placement_reason: Option<String>,
        thunderstore: Option<ThunderstoreAdded>,
    },
    /// The archive has a FOMOD installer, so nothing was added: its questions come first.
    NeedsInstaller {
        item_id: String,
        reason: String,
        top_level: Vec<String>,
    },
}

/// Why [`add_to_instance`] did not add the item. The text is for every adapter; an adapter that
/// has its own words for a case matches the variant.
#[derive(Debug, thiserror::Error)]
pub enum AddToInstanceError {
    #[error(transparent)]
    Instance(#[from] crate::game_instance::InstanceError),
    #[error("the game '{0}' is not known")]
    UnknownGame(String),
    #[error("{game_name} has no content rules, so Agora cannot say where this item goes")]
    NoContentLayout { game_id: String, game_name: String },
    /// The store item, or a Thunderstore `manifest.json` in it, cannot be read. A manifest that
    /// cannot be read is an error, not "not a package".
    #[error(transparent)]
    Content(#[from] crate::content_store::ContentError),
    #[error(transparent)]
    Thunderstore(#[from] crate::content_thunderstore::ThunderstoreInstallError),
    #[error(transparent)]
    Deploy(#[from] DeployError),
    /// The package's `classify` hook ran but failed. The placement is unknown, but saying so as
    /// though the hook had answered would hide a broken plugin.
    #[error("the game's classify check could not run: {0}")]
    Classify(String),
    #[error("no rule says where these files go (top-level entries: {}){note}", .top_level.join(", "), note = .note.as_deref().map(|note| format!(". {note}")).unwrap_or_default())]
    PlacementUnknown {
        top_level: Vec<String>,
        note: Option<String>,
    },
}

/// Add a stored item to an instance where the game's content rules put it: the one placement path
/// the CLI (`games instance content add`) and the desktop both call. A Thunderstore package in a
/// game with a BepInEx layout installs as that layout describes; an archive with a FOMOD installer
/// is not added (`NeedsInstaller`); anything else is placed by [`decide_placement`]. A caller that
/// names the place itself calls [`add_content`] instead.
pub fn add_to_instance(
    ctx: &Ctx,
    instance_id: &str,
    item_id: &str,
) -> Result<AddToInstance, AddToInstanceError> {
    add_to_instance_while_running(ctx, instance_id, item_id, false)
}

/// [`add_to_instance`], with the user's explicit answer to a running game.
pub fn add_to_instance_while_running(
    ctx: &Ctx,
    instance_id: &str,
    item_id: &str,
    allow_while_running: bool,
) -> Result<AddToInstance, AddToInstanceError> {
    crate::game_instance::admit(ctx).map_err(AddToInstanceError::Instance)?;
    let guard = guard_for(ctx, instance_id, "content-add", allow_while_running)
        .map_err(AddToInstanceError::Deploy)?;
    add_to_instance_locked(ctx, &guard, item_id)
}

/// [`add_to_instance`] for a caller that already holds the instance guard.
pub fn add_to_instance_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    item_id: &str,
) -> Result<AddToInstance, AddToInstanceError> {
    let instance_id = guard.instance_id();
    let manifest = crate::game_instance::get_manifest(ctx, instance_id)?;
    let game = ctx
        .games
        .game(&manifest.game)
        .ok_or_else(|| AddToInstanceError::UnknownGame(manifest.game.to_string()))?;
    if game.content_layout.is_none() && game.content_rules.is_empty() {
        return Err(AddToInstanceError::NoContentLayout {
            game_id: game.id.to_string(),
            game_name: game.name.clone(),
        });
    }
    let layout = game
        .content_layout
        .clone()
        .unwrap_or_else(agora_game_api::ContentLayout::default);

    if layout.thunderstore_bepinex {
        if let Some(package) = crate::content_thunderstore::parse_manifest(ctx, item_id)? {
            let outcome =
                crate::content_thunderstore::install_thunderstore_locked(ctx, guard, item_id)?;
            return Ok(AddToInstance::Added {
                item_id: outcome.derived_item.item_id.clone(),
                layer: Box::new(outcome.layer),
                placement_reason: None,
                thunderstore: Some(ThunderstoreAdded {
                    package_name: package.name,
                    package_id: outcome.package_id,
                    version: outcome.version,
                    summary: outcome.summary,
                    missing_dependencies: outcome.missing_dependencies,
                }),
            });
        }
    }

    let item = crate::content_store::get_item(ctx, item_id)?;
    let decision = placement_for_instance_item(ctx, instance_id, game, &layout, &item)?;
    match decision {
        PlacementDecision::Place {
            mount_path,
            source_path,
            reason,
        } => {
            let mount = (!mount_path.is_empty()).then_some(mount_path.as_str());
            let source = (!source_path.is_empty()).then_some(source_path.as_str());
            let layer = add_content_locked(ctx, guard, item_id, mount, source)?;
            Ok(AddToInstance::Added {
                item_id: item_id.to_string(),
                layer: Box::new(layer),
                placement_reason: Some(reason),
                thunderstore: None,
            })
        }
        PlacementDecision::Installer { reason, top_level } => Ok(AddToInstance::NeedsInstaller {
            item_id: item_id.to_string(),
            reason,
            top_level,
        }),
        PlacementDecision::Unknown { top_level, note } => {
            Err(AddToInstanceError::PlacementUnknown { top_level, note })
        }
    }
}

pub(crate) fn placement_for_instance_item(
    ctx: &Ctx,
    instance_id: &str,
    game: &GameDefinition,
    layout: &agora_game_api::ContentLayout,
    item: &crate::content_store::ContentItem,
) -> Result<PlacementDecision, AddToInstanceError> {
    let facts = game
        .content_rules
        .iter()
        .any(|rule| rule.when.is_some())
        .then(|| crate::game_conditions::InstanceFacts::for_instance(ctx, instance_id, game));
    let classifier = ctx
        .games
        .package_for(&game.id)
        .map(|_| PlacementClassifier::new(ctx, instance_id, game));
    let decision = {
        let classify = classifier.as_ref().map(|classifier| {
            |item_name: &str, files: &[RelPath]| classifier.run(item_name, files)
        });
        let classify_ref: Option<agora_game_api::PlacementClassify<'_>> = classify
            .as_ref()
            .map(|classify| classify as &dyn Fn(&str, &[RelPath]) -> Option<Suggestion>);
        decide_placement_with(
            item,
            layout,
            &game.content_rules,
            facts
                .as_ref()
                .map(|facts| facts as &dyn agora_game_api::ConditionFacts),
            classify_ref,
        )
    };
    if matches!(decision, PlacementDecision::Unknown { .. }) {
        if let Some(error) = classifier.and_then(PlacementClassifier::take_error) {
            return Err(AddToInstanceError::Classify(error.message));
        }
    }
    Ok(decision)
}

/// Choose (or, with `None`, stop choosing) how an instance is deployed and run. A chosen mode is
/// never replaced by a fallback; `None` leaves the choice to the game definition and the machine.
pub fn set_deployment(
    ctx: &Ctx,
    instance_id: &str,
    mode: Option<DeployMode>,
) -> Result<(), DeployError> {
    set_deployment_while_running(ctx, instance_id, mode, false)
}

/// [`set_deployment`], with the user's explicit answer to a running game.
pub fn set_deployment_while_running(
    ctx: &Ctx,
    instance_id: &str,
    mode: Option<DeployMode>,
    allow_while_running: bool,
) -> Result<(), DeployError> {
    let guard = guard_for(ctx, instance_id, "set-deployment", allow_while_running)?;
    set_deployment_locked(ctx, &guard, mode)
}

/// [`set_deployment`] for a caller that already holds the instance guard.
pub fn set_deployment_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    mode: Option<DeployMode>,
) -> Result<(), DeployError> {
    let instance_id = guard.instance_id();
    let mut manifest =
        crate::game_instance::get_manifest(ctx, instance_id).map_err(|e| match e {
            crate::game_instance::InstanceError::NotFound(id) => DeployError::InstanceNotFound(id),
            other => DeployError::Other(other.to_string()),
        })?;
    manifest.deployment = mode;
    write_instance_manifest_atomic(ctx, instance_id, &manifest)
}

/// The index in `layers` of the content layer `item_id_or_prefix` names: an exact item id, else a
/// prefix exactly one content layer's id starts with. An empty prefix names nothing, and a prefix
/// two layers share is refused rather than resolved to whichever comes first.
fn resolve_content_layer(layers: &[Layer], item_id_or_prefix: &str) -> Result<usize, DeployError> {
    let content_of = |l: &Layer| match &l.source {
        LayerSource::Content { content } => Some(content.clone()),
        _ => None,
    };
    if item_id_or_prefix.is_empty() {
        return Err(DeployError::ContentNotFound(item_id_or_prefix.to_string()));
    }
    if let Some(idx) = layers
        .iter()
        .position(|l| content_of(l).as_deref() == Some(item_id_or_prefix))
    {
        return Ok(idx);
    }
    let matches: Vec<usize> = layers
        .iter()
        .enumerate()
        .filter(|(_, l)| content_of(l).is_some_and(|c| c.starts_with(item_id_or_prefix)))
        .map(|(i, _)| i)
        .collect();
    match matches.as_slice() {
        [idx] => Ok(*idx),
        [] => Err(DeployError::ContentNotFound(item_id_or_prefix.to_string())),
        _ => Err(DeployError::Other(format!(
            "'{item_id_or_prefix}' matches {} content items in this instance; give more of the id",
            matches.len()
        ))),
    }
}

pub fn remove_content(
    ctx: &Ctx,
    instance_id: &str,
    item_id_or_prefix: &str,
) -> Result<(), DeployError> {
    remove_content_while_running(ctx, instance_id, item_id_or_prefix, false)
}

/// [`remove_content`], with the user's explicit answer to a running game.
pub fn remove_content_while_running(
    ctx: &Ctx,
    instance_id: &str,
    item_id_or_prefix: &str,
    allow_while_running: bool,
) -> Result<(), DeployError> {
    let guard = guard_for(ctx, instance_id, "content-remove", allow_while_running)?;
    remove_content_locked(ctx, &guard, item_id_or_prefix)
}

/// [`remove_content`] for a caller that already holds the instance guard.
pub fn remove_content_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    item_id_or_prefix: &str,
) -> Result<(), DeployError> {
    let instance_id = guard.instance_id();
    let mut manifest =
        crate::game_instance::get_manifest(ctx, instance_id).map_err(|e| match e {
            crate::game_instance::InstanceError::NotFound(id) => DeployError::InstanceNotFound(id),
            other => DeployError::Other(other.to_string()),
        })?;

    let mut layers = manifest.layers.layers().to_vec();
    let idx = resolve_content_layer(&layers, item_id_or_prefix)?;

    crate::game_snapshot::snapshot_before_change_locked(ctx, instance_id, "before-content-remove")
        .map_err(DeployError::Other)?;

    layers.remove(idx);
    manifest.layers = LayerStack::new(layers)?;
    write_instance_manifest_atomic(ctx, instance_id, &manifest)?;

    Ok(())
}

pub fn set_content_enabled(
    ctx: &Ctx,
    instance_id: &str,
    item_id_or_prefix: &str,
    enabled: bool,
) -> Result<(), DeployError> {
    set_content_enabled_while_running(ctx, instance_id, item_id_or_prefix, enabled, false)
}

/// [`set_content_enabled`], with the user's explicit answer to a running game.
pub fn set_content_enabled_while_running(
    ctx: &Ctx,
    instance_id: &str,
    item_id_or_prefix: &str,
    enabled: bool,
    allow_while_running: bool,
) -> Result<(), DeployError> {
    let guard = guard_for(ctx, instance_id, "content-enable", allow_while_running)?;
    set_content_enabled_locked(ctx, &guard, item_id_or_prefix, enabled)
}

/// [`set_content_enabled`] for a caller that already holds the instance guard.
pub fn set_content_enabled_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    item_id_or_prefix: &str,
    enabled: bool,
) -> Result<(), DeployError> {
    let instance_id = guard.instance_id();
    let mut manifest =
        crate::game_instance::get_manifest(ctx, instance_id).map_err(|e| match e {
            crate::game_instance::InstanceError::NotFound(id) => DeployError::InstanceNotFound(id),
            other => DeployError::Other(other.to_string()),
        })?;

    let mut layers = manifest.layers.layers().to_vec();
    let idx = resolve_content_layer(&layers, item_id_or_prefix)?;

    layers[idx].enabled = enabled;
    manifest.layers = LayerStack::new(layers)?;
    write_instance_manifest_atomic(ctx, instance_id, &manifest)?;

    Ok(())
}

pub fn set_content_own_copy(
    ctx: &Ctx,
    instance_id: &str,
    item_id_or_prefix: &str,
    own_copy: bool,
) -> Result<(), DeployError> {
    set_content_own_copy_while_running(ctx, instance_id, item_id_or_prefix, own_copy, false)
}

/// [`set_content_own_copy`], with the user's explicit answer to a running game.
pub fn set_content_own_copy_while_running(
    ctx: &Ctx,
    instance_id: &str,
    item_id_or_prefix: &str,
    own_copy: bool,
    allow_while_running: bool,
) -> Result<(), DeployError> {
    let guard = guard_for(ctx, instance_id, "content-own-copy", allow_while_running)?;
    set_content_own_copy_locked(ctx, &guard, item_id_or_prefix, own_copy)
}

/// [`set_content_own_copy`] for a caller that already holds the instance guard.
pub fn set_content_own_copy_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    item_id_or_prefix: &str,
    own_copy: bool,
) -> Result<(), DeployError> {
    let instance_id = guard.instance_id();
    let mut manifest =
        crate::game_instance::get_manifest(ctx, instance_id).map_err(|e| match e {
            crate::game_instance::InstanceError::NotFound(id) => DeployError::InstanceNotFound(id),
            other => DeployError::Other(other.to_string()),
        })?;

    let mut layers = manifest.layers.layers().to_vec();
    let idx = resolve_content_layer(&layers, item_id_or_prefix)?;
    layers[idx].own_copy = own_copy;

    manifest.layers = LayerStack::new(layers)?;
    write_instance_manifest_atomic(ctx, instance_id, &manifest)?;

    Ok(())
}

pub fn move_content(
    ctx: &Ctx,
    instance_id: &str,
    item_id_or_prefix: &str,
    new_index: usize,
) -> Result<(), DeployError> {
    move_content_while_running(ctx, instance_id, item_id_or_prefix, new_index, false)
}

/// [`move_content`], with the user's explicit answer to a running game.
pub fn move_content_while_running(
    ctx: &Ctx,
    instance_id: &str,
    item_id_or_prefix: &str,
    new_index: usize,
    allow_while_running: bool,
) -> Result<(), DeployError> {
    let guard = guard_for(ctx, instance_id, "content-move", allow_while_running)?;
    move_content_locked(ctx, &guard, item_id_or_prefix, new_index)
}

/// [`move_content`] for a caller that already holds the instance guard.
pub fn move_content_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    item_id_or_prefix: &str,
    new_index: usize,
) -> Result<(), DeployError> {
    let instance_id = guard.instance_id();
    let mut manifest =
        crate::game_instance::get_manifest(ctx, instance_id).map_err(|e| match e {
            crate::game_instance::InstanceError::NotFound(id) => DeployError::InstanceNotFound(id),
            other => DeployError::Other(other.to_string()),
        })?;

    let mut layers = manifest.layers.layers().to_vec();

    // Collect indices of content layers
    let content_indices: Vec<usize> = layers
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            if matches!(l.source, LayerSource::Content { .. }) {
                Some(i)
            } else {
                None
            }
        })
        .collect();

    if content_indices.is_empty() {
        return Err(DeployError::ContentNotFound(item_id_or_prefix.to_string()));
    }

    if new_index >= content_indices.len() {
        return Err(DeployError::Other(format!(
            "target position {} is out of bounds (instance has {} content item(s))",
            new_index + 1,
            content_indices.len()
        )));
    }

    let source_idx = resolve_content_layer(&layers, item_id_or_prefix)?;
    let Some(rel_idx) = content_indices.iter().position(|&idx| idx == source_idx) else {
        return Err(DeployError::ContentNotFound(item_id_or_prefix.to_string()));
    };

    let actual_source_idx = content_indices[rel_idx];
    let layer_to_move = layers.remove(actual_source_idx);

    // Recompute content indices after removal
    let updated_content_indices: Vec<usize> = layers
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            if matches!(l.source, LayerSource::Content { .. }) {
                Some(i)
            } else {
                None
            }
        })
        .collect();

    let target_insert_idx = if new_index < updated_content_indices.len() {
        updated_content_indices[new_index]
    } else {
        // Insert after the last content item, or before first layer of rank > 2
        layers
            .iter()
            .position(|l| l.source.rank() > 2)
            .unwrap_or(layers.len())
    };

    layers.insert(target_insert_idx, layer_to_move);
    manifest.layers = LayerStack::new(layers)?;
    write_instance_manifest_atomic(ctx, instance_id, &manifest)?;

    Ok(())
}

#[cfg(test)]
mod placement_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn an_item_prefix_never_splits_a_multibyte_character() {
        assert_eq!(item_prefix_16("abcdefghijklmnop"), "abcdefghijklmnop");
        assert_eq!(item_prefix_16("abcdefghijklmnopq"), "abcdefghijklmnop");
        let multibyte = "ééééééééééééééééé";
        let prefix = item_prefix_16(multibyte);
        assert_eq!(prefix.chars().count(), 16);
        assert_eq!(prefix, &multibyte[..prefix.len()]);
    }

    fn base_file(path: &Path, rel: &str, placement: Placement, size: u64) -> PlannedFile {
        PlannedFile {
            path: RelPath::new(rel).unwrap(),
            source: FileSource::Base {
                path: path.to_path_buf(),
                linked_to_store: false,
            },
            placement,
            size,
            is_config_copy: false,
            layer_id: "base".to_string(),
        }
    }

    /// Every file under `root` with its bytes, keyed by its relative path.
    fn read_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let rel = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.insert(rel, std::fs::read(&path).unwrap());
                }
            }
        }
        out
    }

    #[test]
    fn run_in_pool_returns_results_in_index_order_for_any_thread_count() {
        for threads in [1, 2, 8] {
            let out = run_in_pool(100, threads, |i| Ok(i * 2)).unwrap();
            assert_eq!(out, (0..100).map(|i| i * 2).collect::<Vec<_>>());
        }
        let none: Vec<usize> = run_in_pool(0, 4, |_| unreachable!()).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn run_in_pool_returns_the_first_failure_in_index_order() {
        // A sequential run stops at index 37; a parallel one must report that same failure, not
        // whichever failing job happened to finish first.
        for threads in [1, 4, 8] {
            let err = run_in_pool(200, threads, |i| {
                if i == 37 || i == 90 {
                    Err(DeployError::Other(format!("job {i}")))
                } else {
                    Ok(i)
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), "job 37", "threads = {threads}");
        }
    }

    #[test]
    fn parallel_placement_produces_the_same_farm_and_records_as_sequential() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let mut files = Vec::new();
        for i in 0..60usize {
            let rel = format!("Data/dir{}/file{}.dat", i % 7, i);
            let path = src.join(&rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let body = format!("content {i} ").repeat(i + 1).into_bytes();
            std::fs::write(&path, &body).unwrap();
            let placement = if i % 3 == 0 {
                Placement::Copy
            } else {
                Placement::Link
            };
            files.push(base_file(&path, &rel, placement, body.len() as u64));
        }

        let place_all = |threads: usize, name: &str| -> (Vec<PlacedFile>, PathBuf) {
            let staging = tmp.path().join(name);
            std::fs::create_dir_all(&staging).unwrap();
            create_planned_dirs(&staging, &files).unwrap();
            let placed = run_in_pool(files.len(), threads, |i| {
                let FileSource::Base { path, .. } = &files[i].source else {
                    unreachable!("the test plans base files only");
                };
                place_one(path, &staging.join(files[i].path.as_str()), &files[i])
            })
            .unwrap();
            (placed, staging)
        };

        let (sequential, seq_dir) = place_all(1, "sequential");
        let (parallel, par_dir) = place_all(8, "parallel");
        assert_eq!(sequential.len(), files.len());
        assert_eq!(parallel.len(), files.len());
        for ((seq, par), planned) in sequential.iter().zip(&parallel).zip(&files) {
            // Plan order, the same placement and size. A copy's time is when it was copied, so it is
            // not compared.
            assert_eq!(seq.record.path, planned.path);
            assert_eq!(par.record.path, planned.path);
            assert_eq!(seq.record.placement, par.record.placement);
            assert_eq!(seq.record.size, par.record.size);
            assert_eq!(seq.linked, par.linked);
            assert_eq!(seq.size, par.size);
            // Links are links here: the same placement as planned.
            assert_eq!(seq.record.placement, planned.placement);
        }
        assert_eq!(read_tree(&seq_dir), read_tree(&par_dir));
    }

    #[test]
    fn a_parallel_placement_failure_is_the_sequential_failure() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let mut files = Vec::new();
        for i in 0..40usize {
            let path = src.join(format!("f{i}.dat"));
            // Files 12 and 30 have no source: placing them fails.
            if i != 12 && i != 30 {
                std::fs::write(&path, b"ok").unwrap();
            }
            files.push(base_file(&path, &format!("f{i}.dat"), Placement::Copy, 2));
        }
        for threads in [1, 8] {
            let staging = tmp.path().join(format!("staging-{threads}"));
            std::fs::create_dir_all(&staging).unwrap();
            let err = run_in_pool(files.len(), threads, |i| {
                let FileSource::Base { path, .. } = &files[i].source else {
                    unreachable!();
                };
                place_one(path, &staging.join(files[i].path.as_str()), &files[i])
            })
            .unwrap_err();
            assert!(
                matches!(&err, DeployError::Io(e) if e.kind() == std::io::ErrorKind::NotFound),
                "threads = {threads}: {err:?}"
            );
        }
    }

    #[test]
    fn farm_sizes_lists_every_entry_with_its_metadata_size() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("game");
        for (rel, body) in [
            ("Game.exe", &b"exe"[..]),
            ("Data/a.esp", &b"plugin bytes"[..]),
            ("Data/deep/b.bin", &b""[..]),
            ("Data/deep/er/c.ini", &b"[x]"[..]),
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
        }
        let sizes = farm_sizes(&root);
        for (rel, _) in [
            ("Game.exe", 0),
            ("Data/a.esp", 0),
            ("Data/deep/b.bin", 0),
            ("Data/deep/er/c.ini", 0),
        ] {
            let meta = std::fs::metadata(root.join(rel)).unwrap();
            assert_eq!(sizes.get(rel), Some(&meta.len()), "{rel}");
        }
        // Folders are listed too, as the per-path lookup would find them.
        assert!(sizes.contains_key("Data"));
        assert!(sizes.contains_key("Data/deep/er"));
        assert_eq!(sizes.len(), 7);
        // A path the listing does not have is absent, so the caller looks it up itself.
        assert!(!sizes.contains_key("Data/missing.txt"));
    }

    #[test]
    fn precompiled_path_rules_answer_as_the_definition_does() {
        let definition = GameDefinition {
            long_path_aware: false,
            snapshot: None,
            mo2_game_name: None,
            import_ids: Default::default(),
            session: Default::default(),
            id: agora_game_api::GameId::new("rules-game").unwrap(),
            extends: None,
            name: "Rules Game".into(),
            stores: vec![],
            version_sources: vec![],
            deployment: agora_game_api::DeploymentStrategy::VirtualFileSystem,
            content_rules: vec![],
            framework_ids: vec![],
            tool_ids: vec![],
            launch: None,
            user_files: vec![],
            save_paths: vec![],
            linked_archive_patterns: vec![],
            declared_writes: vec![
                "writeable_base.txt".into(),
                "saves/*".into(),
                "Data/**/Config.ini".into(),
            ],
            excluded_paths: vec![],
            load_orders: Vec::new(),
            runtime_files: Vec::new(),
            save_location: Vec::new(),
            ini_checks: Vec::new(),
            launch_alternatives: Vec::new(),
            content_layout: None,
            copy_patterns: vec!["custom/**".into(), "*.dat".into()],
        };
        let rules = PathRules::new(&definition);
        let paths = [
            "Data/a.ini",
            "Data/a.INI",
            "Data/x/y.json",
            "Data/x/y.txt",
            "writeable_base.txt",
            "Writeable_Base.txt",
            "Data/cfg/a.cfg",
            "saves/x.xml",
            "saves/deep/x.xml",
            "Data/x.yml.bak",
            "a/b/c.toml",
            "custom/keep.bin",
            "custom/deep/keep.bin",
            "top.dat",
            "Data/deep/config.ini",
            "Data/config.ini",
            "../escape.ini",
            "Data/Skyrim.bsa",
        ];
        for path in paths {
            assert_eq!(
                rules.is_copy_pattern(path),
                definition.is_copy_pattern(path),
                "copy pattern: {path}"
            );
            assert_eq!(
                rules.is_declared_write(path),
                definition.is_declared_write(path),
                "declared write: {path}"
            );
        }
    }
}

#[cfg(test)]
mod case_fold_review_tests {
    use super::*;

    #[test]
    fn farm_scan_reports_a_file_whose_name_differs_only_by_dotless_i_as_added() {
        // NTFS on D: keeps `i.esp` and `ı.esp` as two files (checked 2026-10-31). fold_path_case maps
        // both to `I.ESP`, so walk_farm keeps one of them and compare_farm never reports the other
        // as Added: harvest then never copies the user's file into the writable layer.
        let root =
            std::env::temp_dir().join(format!("agora-review-farm-dotless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Data")).unwrap();
        std::fs::write(root.join("Data").join("i.esp"), b"mod").unwrap();
        std::fs::write(root.join("Data").join("ı.esp"), b"user").unwrap();
        assert_eq!(
            std::fs::read_dir(root.join("Data")).unwrap().count(),
            2,
            "this volume must keep the two names apart"
        );

        let record = DeploymentRecord {
            instance_id: "inst".to_string(),
            base_id: "base".to_string(),
            mode: DeployMode::Copies,
            fingerprint: String::new(),
            files: vec![DeployedFileRecord {
                path: RelPath::new("Data/i.esp").unwrap(),
                source: FileSource::Base {
                    path: root.join("Data").join("i.esp"),
                    linked_to_store: false,
                },
                placement: Placement::Copy,
                size: 3,
                modified_unix_ms: 0,
                linked_identity: None,
            }],
            deployed_at_unix_ms: 0,
        };
        let diff = compare_farm(&root, &record, &mut |_, _| Ok(false)).unwrap();
        let _ = std::fs::remove_dir_all(&root);

        let added: Vec<String> = diff
            .changes
            .iter()
            .filter_map(|change| match change {
                FarmChange::Added(file) => Some(file.rel_path.as_str().to_string()),
                FarmChange::Changed { .. } => None,
            })
            .collect();
        assert_eq!(added, vec!["Data/ı.esp".to_string()]);
    }
}
