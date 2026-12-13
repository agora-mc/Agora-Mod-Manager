//! Read-only discovery, planning, and execution for launcher-to-Agora instance imports.
//!
//! ## Public API
//!
//! | Method | Description |
//! |---|---|
//! | [`LauncherImportService::new`] | Create the service from a [`Ctx`]. |
//! | [`LauncherImportService::discover`] | Detect all three launcher types and return an aggregate. |
//! | [`LauncherImportService::plan`] | Build a fingerprinted immutable plan from user selections. |
//! | [`LauncherImportService::execute`] | Execute a plan asynchronously, handling each item independently. |
//!
//! ## Design constraints
//!
//! - Detection is pure adapter-driven and read-only — no network, no source writes.
//! - Planning rejects unsupported / ambiguous loader candidates, collision-resolves
//!   destination IDs, checks provenance by launcher kind + installation key + source
//!   key, and compares the current Agora copy against `instance_import_files` SHA-256
//!   baseline to decide update-vs-copy.
//! - Execution handles each item independently (successes are kept on sibling failure).
//! - All file copies use bounded streaming buffers with concurrent SHA-256 hashing.
//! - Symlinks / reparse points are never followed; known launcher-control files and
//!   `.agora*` internals are excluded from the copy.
//! - Health runs on staging before promotion.
//! - A persistent import job is written before staging and cleaned up after commit.

#[cfg(test)]
use crate::hash::sha256_hex;
use agora_core::db::{
    self, find_instance_import_by_source, InstanceImportFileRecord, InstanceImportJob,
    InstanceImportRecord,
};
use agora_core::error::{LauncherError, LauncherResult};
use agora_core::event_sink::CancellationToken;
use agora_core::{ctx::Ctx, instance_runtime::InstanceGuard};
use agora_game_api::{GameHost, HostLock, ProgressEvent, ProgressPhase};

use crate::health::{self, HealthScore};
use crate::launcher_import::{
    self, CandidateStatus, ImportCandidate, LaunchSettingsPreview, LauncherDiscovery, LauncherKind,
    LoaderTuple,
};
use crate::loader_service::LoaderService;
use crate::pack_inventory::{self, pack_state};
use agora_core::models::{InstalledMod, InstanceManifest, InstanceRow, PackOwnership};
use agora_core::recovery::{path_identity, PathIdentity};
use agora_game_api::LaunchNetworkPolicy as NetworkPolicy;
use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Public types — discovery aggregate
// ---------------------------------------------------------------------------

/// Full discovery result for all three launcher adapters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LauncherImportDiscovery {
    pub prism: LauncherDiscovery,
    pub curseforge: LauncherDiscovery,
    pub modrinth: LauncherDiscovery,
    /// Folder that imported copies are written into. Display only: execution
    /// derives its own paths from the app data root.
    pub instances_root: String,
}

impl LauncherImportDiscovery {
    /// Collect every candidate from every launcher whose status is `Ready`.
    pub fn ready_candidates(&self) -> Vec<&ImportCandidate> {
        let mut out: Vec<&ImportCandidate> = Vec::new();
        for d in [&self.prism, &self.curseforge, &self.modrinth] {
            for c in &d.candidates {
                if matches!(c.status, CandidateStatus::Ready) {
                    out.push(c);
                }
            }
        }
        out
    }

    /// Collect all candidates from every launcher (ready, needs-review, unsupported).
    pub fn all_candidates(&self) -> Vec<&ImportCandidate> {
        let mut out: Vec<&ImportCandidate> = Vec::new();
        for d in [&self.prism, &self.curseforge, &self.modrinth] {
            for c in &d.candidates {
                out.push(c);
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Public types — selection & plan
// ---------------------------------------------------------------------------

/// A user selection referencing one import candidate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportSelection {
    /// The source key that identifies the candidate (from `ImportCandidate.source_key`).
    pub source_key: String,
    /// The launcher kind (Prism, CurseForge, Modrinth).
    pub launcher_kind: LauncherKind,
    /// The launcher installation key that owns this candidate.
    pub installation_key: String,
    /// Optional custom destination display name. When `None`, the source display name is used.
    pub destination_name: Option<String>,
    /// Preserve detected source memory/JVM/Java settings into the Agora instance.
    #[serde(default = "default_true")]
    pub preserve_settings: bool,
}

fn default_true() -> bool {
    true
}

/// Action to take for one planned item.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemAction {
    /// Import a fresh copy (no prior import exists, or Agora copy was modified).
    New,
    /// Update an existing import whose payload still matches the last-import baseline.
    Update,
    /// Source and Agora copy still match the import baseline; no work needed.
    Unchanged,
}

/// Per-item plan within a [`LauncherImportPlan`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerItemPlan {
    /// Stable plan fingerprint component (SHA-256 of serialized plan fields).
    pub fingerprint: String,
    /// The resolved destination Agora instance ID.
    pub destination_id: String,
    /// The resolved destination display name.
    pub destination_name: String,
    pub action: ItemAction,
    /// Source key from the candidate.
    pub source_key: String,
    pub launcher_kind: LauncherKind,
    pub installation_key: String,
    /// Absolute source payload root path.
    pub source_path: String,
    pub loader_tuple: Option<LoaderTuple>,
    pub total_bytes: u64,
    pub total_files: u64,
    /// Whether settings will be preserved.
    pub preserve_settings: bool,
    pub sanitized_settings: LaunchSettingsPreview,
    /// Existing import record (present only when action is Update).
    pub existing_import: Option<InstanceImportRecord>,
    /// Blockers that prevent this item from being executed.
    pub blockers: Vec<String>,
    /// Non-blocking warnings.
    pub warnings: Vec<String>,
}

/// Immutable, fingerprinted batch plan returned by [`LauncherImportService::plan`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LauncherImportPlan {
    /// Fingerprint of the entire batch (SHA-256 of concatenated per-item fingerprints).
    pub batch_fingerprint: String,
    pub items: Vec<PerItemPlan>,
    /// Total bytes to copy / stage across all items.
    pub peak_bytes: u64,
    /// Total file count across all items.
    pub total_files: u64,
    /// Blockers that apply to the entire batch (e.g. disk space, network policy).
    pub batch_blockers: Vec<String>,
}

// ---------------------------------------------------------------------------
// Public types — outcomes
// ---------------------------------------------------------------------------

/// Outcome of a single planned item.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PerItemOutcome {
    Imported {
        instance_id: String,
        warnings: Vec<String>,
    },
    Updated {
        instance_id: String,
        warnings: Vec<String>,
    },
    Skipped {
        reason: String,
    },
    Failed {
        error: String,
        warnings: Vec<String>,
    },
    Cancelled {
        reason: String,
    },
}

/// Batch execution result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LauncherImportBatchResult {
    pub outcomes: Vec<PerItemOutcome>,
}

// ---------------------------------------------------------------------------
// Blockers & helpers for plan construction
// ---------------------------------------------------------------------------

/// Check that a loader tuple is cataloged. If it is vanilla, forge, fabric,
/// quilt, or neoforge and exists in the loader manifests, return Ok.
/// For unsupported exact loader versions we return a blocker for now.
fn check_loader_supported(tuple: &LoaderTuple) -> (Option<LoaderTuple>, Vec<String>, Vec<String>) {
    let mut blockers = Vec::new();
    let warnings: Vec<String> = Vec::new();

    if tuple.loader == "vanilla" {
        return (Some(tuple.clone()), blockers, warnings);
    }

    let entry = crate::loader_manifests::find_entry(
        &tuple.loader,
        &tuple.minecraft_version,
        &tuple.loader_version,
    );

    match entry {
        Some(_) => (Some(tuple.clone()), blockers, warnings),
        None => {
            blockers.push(format!(
                "Unsupported loader version: {} {} for MC {}",
                tuple.loader, tuple.loader_version, tuple.minecraft_version
            ));
            (None, blockers, warnings)
        }
    }
}

/// Validate a destination ID candidate and produce a safe unique ID.
///
/// `taken` answers for one id, because the identity table is shared (MASTER_SPEC §32.7): a
/// Skyrim instance called `riften` owns that id even with no folder and no Minecraft row in
/// sight, and asking a list of Minecraft instances would call it free until the write refused it.
fn resolve_destination_id(
    candidate: &ImportCandidate,
    custom_name: Option<&str>,
    taken: impl Fn(&str) -> bool,
) -> String {
    let base = custom_name.unwrap_or(&candidate.display_name).to_string();
    let sanitized = agora_game_api::path::sanitize_id(&base).to_ascii_lowercase();
    if sanitized.is_empty() {
        // Fall back to source_key if the name sanitizes to empty.
        return agora_game_api::path::sanitize_id(&candidate.source_key);
    }
    if !taken(&sanitized) {
        return sanitized;
    }
    // Collision: append a suffix until unique.
    for i in 1..100 {
        let candidate_id = format!("{sanitized}-{i}");
        if !taken(&candidate_id) {
            return candidate_id;
        }
    }
    format!("{}-{}", sanitized, Uuid::new_v4())
}

// ---------------------------------------------------------------------------
// File-copy helpers
// ---------------------------------------------------------------------------

const COPY_BUFFER_SIZE: usize = 64 * 1024; // 64 KiB
/// Stream-copy a regular file from `src` to `dst` while computing SHA-256.
/// Never follows symlinks. The caller must verify `src` is a regular file.
#[cfg(test)]
fn copy_file_with_hash(src: &Path, dst: &Path) -> io::Result<String> {
    copy_file_with_hash_control(src, dst, None, &mut |_| {})
}

fn hash_regular_file(path: &Path) -> io::Result<String> {
    agora_core::helpers::hash_file_sha256(path)
}

/// Move only the verified objects still named by the refreshed sidecar into
/// unpublished staging. The launcher publication journal then carries them.
fn preserve_referenced_displaced(
    live: &Path,
    staging: &Path,
    state: &pack_state::PackState,
) -> LauncherResult<()> {
    let source = live.join(pack_state::DISPLACED_DIR);
    let dest = staging.join(pack_state::DISPLACED_DIR);
    let failure = |message: String| LauncherError::Generic {
        code: "ERR_IMPORT_WRITE".into(),
        message,
    };
    match std::fs::symlink_metadata(&source) {
        Ok(meta) if meta.is_dir() && !agora_game_api::is_a_reparse_point(&meta) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        _ => {
            return Err(failure(format!(
                "Cannot read displaced files at {}.",
                source.display()
            )))
        }
    }
    for hash in state
        .displaced_hashes()
        .collect::<std::collections::BTreeSet<_>>()
    {
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(failure(format!("Invalid displaced file hash {hash}.")));
        }
        let from = source.join(hash);
        match std::fs::symlink_metadata(&from) {
            Ok(meta) if meta.is_file() && !agora_game_api::is_a_reparse_point(&meta) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            _ => {
                return Err(failure(format!(
                    "Cannot read displaced file {}.",
                    from.display()
                )))
            }
        }
        std::fs::create_dir_all(&dest).map_err(|e| failure(e.to_string()))?;
        let copied = copy_file_with_hash_control(&from, &dest.join(hash), None, &mut |_| {})
            .map_err(|e| failure(e.to_string()))?;
        if copied != hash {
            return Err(failure(format!(
                "Displaced file {} does not match its hash.",
                from.display()
            )));
        }
    }
    Ok(())
}

fn copy_file_with_hash_control(
    src: &Path,
    dst: &Path,
    cancellation: Option<&CancellationToken>,
    on_bytes: &mut dyn FnMut(u64),
) -> io::Result<String> {
    let mut src_file = std::fs::File::open(src)?;
    let mut dst_file = std::fs::File::create(dst)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; COPY_BUFFER_SIZE];
    loop {
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "import cancelled",
            ));
        }
        let n = src_file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha2::Digest::update(&mut hasher, &buf[..n]);
        use std::io::Write;
        dst_file.write_all(&buf[..n])?;
        on_bytes(n as u64);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn is_excluded_source_name(name: &str, is_directory: bool, at_root: bool) -> bool {
    (at_root
        && name
            .trim_end_matches(['.', ' '])
            .eq_ignore_ascii_case(pack_state::FILE_NAME))
        || agora_core::helpers::is_excluded_source_name(name, is_directory)
}

fn unsafe_filesystem_entry(path: &Path) -> bool {
    agora_core::helpers::unsafe_filesystem_entry(path)
}

use sha2::Digest;

/// Recursively copy files from `src_root` to `dst_root`, computing SHA-256 for
/// all regular files. Never follows symlinks/reparse points. Excludes known
/// launcher-control files and `.agora*` internals. Returns a file inventory.
#[cfg(test)]
fn copy_payload(src_root: &Path, dst_root: &Path) -> Result<Vec<InstanceImportFileRecord>, String> {
    copy_payload_control(src_root, dst_root, None, &mut |_| {})
}

fn copy_payload_control(
    src_root: &Path,
    dst_root: &Path,
    cancellation: Option<&CancellationToken>,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<Vec<InstanceImportFileRecord>, String> {
    if !src_root.is_dir() {
        return Err(format!("Source is not a directory: {}", src_root.display()));
    }

    let mut inventory: Vec<InstanceImportFileRecord> = Vec::new();
    let mut dirs: Vec<PathBuf> = vec![src_root.to_path_buf()];

    while let Some(src_dir) = dirs.pop() {
        let read_dir = match std::fs::read_dir(&src_dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };

        for entry in read_dir {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };

            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };

            // Never follow symlinks, junctions, or reparse points.
            if unsafe_filesystem_entry(&entry.path()) {
                continue;
            }

            let path = entry.path();
            let fname = entry.file_name().to_string_lossy().into_owned();

            // Exclude known launcher/Agora control files and directories.
            if is_excluded_source_name(&fname, file_type.is_dir(), src_dir == src_root) {
                continue;
            }

            if file_type.is_dir() {
                dirs.push(path);
                continue;
            }

            if !file_type.is_file() {
                continue;
            }

            // Compute relative path from src_root.
            let rel = path
                .strip_prefix(src_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");

            // Build the dest path mirroring the source structure.
            let dest = dst_root.join(&rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("Cannot create directory {}: {e}", parent.display()))?;
            }

            let hash = copy_file_with_hash_control(&path, &dest, cancellation, on_bytes)
                .map_err(|e| format!("Cannot copy {}: {e}", path.display()))?;

            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

            // Get source modified time in nanoseconds for baseline tracking.
            let source_modified_ns = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i64);

            inventory.push(InstanceImportFileRecord {
                relative_path: rel,
                sha256: hash,
                size,
                source_modified_ns,
            });
        }
    }

    inventory.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(inventory)
}

/// Hash an existing payload without writing a probe copy.
fn hash_payload(root: &Path) -> Result<Vec<InstanceImportFileRecord>, String> {
    if !root.is_dir() {
        return Err(format!("Payload is not a directory: {}", root.display()));
    }
    let mut inventory = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|error| format!("Cannot read {}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| error.to_string())?;
            let file_type = entry.file_type().map_err(|error| error.to_string())?;
            if unsafe_filesystem_entry(&entry.path()) {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_excluded_source_name(&name, file_type.is_dir(), dir == root) {
                continue;
            }
            if file_type.is_dir() {
                dirs.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let relative_path = path
                .strip_prefix(root)
                .map_err(|error| error.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            let metadata = entry.metadata().map_err(|error| error.to_string())?;
            let source_modified_ns = metadata
                .modified()
                .ok()
                .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|value| value.as_nanos() as i64);
            inventory.push(InstanceImportFileRecord {
                relative_path,
                sha256: hash_regular_file(&path)
                    .map_err(|error| format!("Cannot hash {}: {error}", path.display()))?,
                size: metadata.len(),
                source_modified_ns,
            });
        }
    }
    inventory.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(inventory)
}

/// Build final `InstanceManifest` arrays for mods, resourcepacks, shaders,
/// datapacks, and worlds from staged content with a given source label.
type ManifestInventories = (
    Vec<InstalledMod>,
    Vec<InstalledMod>,
    Vec<InstalledMod>,
    Vec<InstalledMod>,
    Vec<InstalledMod>,
);

/// Remove, from the freshly copied staging folder, each disabled copy whose
/// enabled twin is also in its folder. Leaving it would give the mod two files,
/// and the toggles could then not switch the enabled one off. Returns one note
/// per copy removed, for the import result.
fn drop_superseded_disabled_copies(staging: &Path) -> LauncherResult<Vec<String>> {
    let mut notes = Vec::new();
    for folder in ["mods", "resourcepacks", "shaderpacks", "datapacks", "saves"] {
        let root = staging.join(folder);
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut keys = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| LauncherError::Generic {
                code: "ERR_IMPORT_READ".into(),
                message: format!("Cannot read {folder}: {error}"),
            })?;
            let file_type = entry.file_type().map_err(|error| LauncherError::Generic {
                code: "ERR_IMPORT_READ".into(),
                message: format!("Cannot read {folder}: {error}"),
            })?;
            if file_type.is_file() {
                keys.push(format!("{folder}/{}", entry.file_name().to_string_lossy()));
            }
        }
        for key in crate::import::superseded_disabled_keys(&keys) {
            std::fs::remove_file(staging.join(&key)).map_err(|error| LauncherError::Generic {
                code: "ERR_IMPORT_COPY".into(),
                message: format!("Cannot leave {key} out of the import: {error}"),
            })?;
            let logical = crate::import::split_disabled_suffix(&key).unwrap_or(&key);
            notes.push(format!(
                "{key} was left out: it is a disabled copy of {logical}, which the folder also has, so only the enabled copy is kept."
            ));
        }
    }
    Ok(notes)
}

fn build_manifest_arrays(
    instance_dir: &Path,
    source_label: &str,
    loader: &str,
    minecraft_version: &str,
) -> LauncherResult<(ManifestInventories, Vec<String>)> {
    let notes = drop_superseded_disabled_copies(instance_dir)?;
    let mods = inventory_directory(
        instance_dir,
        "mods",
        "mod",
        source_label,
        loader,
        minecraft_version,
    )?;
    let resourcepacks = inventory_directory(
        instance_dir,
        "resourcepacks",
        "resourcepack",
        source_label,
        loader,
        minecraft_version,
    )?;
    let shaders = inventory_directory(
        instance_dir,
        "shaderpacks",
        "shader",
        source_label,
        loader,
        minecraft_version,
    )?;
    let datapacks = inventory_directory(
        instance_dir,
        "datapacks",
        "datapack",
        source_label,
        loader,
        minecraft_version,
    )?;
    let worlds = inventory_directory(
        instance_dir,
        "saves",
        "world",
        source_label,
        loader,
        minecraft_version,
    )?;
    Ok(((mods, resourcepacks, shaders, datapacks, worlds), notes))
}

/// Scan one content subdirectory and build `InstalledMod` entries.
fn inventory_directory(
    instance_dir: &Path,
    subdir: &str,
    content_type: &str,
    source: &str,
    loader: &str,
    minecraft_version: &str,
) -> LauncherResult<Vec<InstalledMod>> {
    let root = instance_dir.join(subdir);
    if !root.is_dir() {
        return Ok(Vec::new());
    }

    let mut items: Vec<InstalledMod> = Vec::new();
    let entries = match std::fs::read_dir(&root) {
        Ok(e) => e,
        Err(_) => return Ok(Vec::new()),
    };

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };

        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };

        if unsafe_filesystem_entry(&entry.path()) || (!ft.is_file() && !ft.is_dir()) {
            continue;
        }

        let fname = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        // Iris settings sidecars (`<pack>.zip.txt`) sit beside shader zips and
        // are not shaders, so they are neither listed nor counted.
        if content_type == "shader"
            && ft.is_file()
            && !crate::launcher_import::is_shader_pack_entry(&fname, false)
        {
            continue;
        }
        let sha = match hash_content_entry(&path) {
            Ok(value) => value,
            Err(_) => continue,
        };

        // A disabled file is recorded under its logical name, switched off, for
        // every content type (`x.jar.disabled` and `pack.zip.disabled` alike).
        let (filename, enabled) = match crate::import::split_disabled_suffix(&fname) {
            Some(logical) if ft.is_file() => (logical.to_string(), false),
            _ => (fname.clone(), true),
        };

        // Only attempt JAR metadata for .jar files.
        let (
            mod_jar_id,
            version,
            java_packages,
            provided_mod_ids,
            depends_on,
            optional_deps,
            incompatible_deps,
        ) = if filename.ends_with(".jar") && ft.is_file() {
            let meta = crate::jar_metadata::parse_jar_metadata_for_loader_at_mc(
                &path,
                loader,
                minecraft_version,
            );
            (
                meta.mod_jar_id.clone(),
                meta.mod_version,
                meta.java_packages,
                meta.provided_mods
                    .into_iter()
                    .map(|provided| provided.mod_id)
                    .collect(),
                meta.depends_on,
                meta.optional_deps,
                meta.incompatible_deps,
            )
        } else {
            (
                None,
                None,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
        };

        items.push(InstalledMod {
            provider: None,
            update_pinned: false,
            // Copied out of another launcher's instance, not user-added here.
            pack_managed: PackOwnership::Pack.pack_managed(),
            installed_as_dependency: false,
            filename,
            registry_id: None,
            modrinth_id: None,
            source: agora_game_api::ContentSource::LauncherImport(source.to_string()).stored(),
            source_url: None,
            version,
            sha256: sha,
            hash_verified: true,
            installed_at: chrono::Utc::now().to_rfc3339(),
            java_packages,
            mod_jar_id,
            provided_mod_ids,
            enabled,
            content_type: content_type.to_string(),
            depends_on,
            optional_deps,
            incompatible_deps,

            content_item_id: None,
            object_sha256: None,
        });
    }

    items.sort_by(|a, b| a.filename.cmp(&b.filename));
    crate::import::refuse_duplicate_names(&items, subdir)?;
    Ok(items)
}

fn hash_content_entry(path: &Path) -> LauncherResult<String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| LauncherError::Generic {
        code: "ERR_IMPORT_HASH".into(),
        message: error.to_string(),
    })?;
    if unsafe_filesystem_entry(path) {
        return Err(LauncherError::Generic {
            code: "ERR_IMPORT_UNSAFE_PATH".into(),
            message: format!("Refusing to hash symlink {}", path.display()),
        });
    }
    if metadata.is_file() {
        return hash_regular_file(path).map_err(|error| LauncherError::Generic {
            code: "ERR_IMPORT_HASH".into(),
            message: error.to_string(),
        });
    }
    let mut files = Vec::new();
    if metadata.is_dir() {
        let mut dirs = vec![path.to_path_buf()];
        while let Some(directory) = dirs.pop() {
            for entry in std::fs::read_dir(&directory).map_err(|error| LauncherError::Generic {
                code: "ERR_IMPORT_HASH".into(),
                message: error.to_string(),
            })? {
                let entry = entry.map_err(|error| LauncherError::Generic {
                    code: "ERR_IMPORT_HASH".into(),
                    message: error.to_string(),
                })?;
                let file_type = entry.file_type().map_err(|error| LauncherError::Generic {
                    code: "ERR_IMPORT_HASH".into(),
                    message: error.to_string(),
                })?;
                if unsafe_filesystem_entry(&entry.path()) {
                    continue;
                }
                if file_type.is_dir() {
                    dirs.push(entry.path());
                } else if file_type.is_file() {
                    files.push(entry.path());
                }
            }
        }
    }
    files.sort();
    let mut hasher = sha2::Sha256::new();
    for file in files {
        let relative = file.strip_prefix(path).unwrap_or(&file).to_string_lossy();
        let file_size = std::fs::metadata(&file)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        hasher.update((relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        hasher.update(file_size.to_le_bytes());
        let mut input = std::fs::File::open(&file).map_err(|error| LauncherError::Generic {
            code: "ERR_IMPORT_HASH".into(),
            message: error.to_string(),
        })?;
        let mut buffer = [0u8; COPY_BUFFER_SIZE];
        loop {
            let read = input
                .read(&mut buffer)
                .map_err(|error| LauncherError::Generic {
                    code: "ERR_IMPORT_HASH".into(),
                    message: error.to_string(),
                })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Compute a stable plan fingerprint from the serialized PerItemPlan fields.
fn plan_fingerprint(
    source_key: &str,
    launcher_kind: LauncherKind,
    destination_id: &str,
    action: &ItemAction,
    preserve_settings: bool,
) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(source_key.as_bytes());
    hasher.update(b"|");
    hasher.update(
        serde_json::to_string(&launcher_kind)
            .unwrap_or_default()
            .as_bytes(),
    );
    hasher.update(b"|");
    hasher.update(destination_id.as_bytes());
    hasher.update(b"|");
    hasher.update(serde_json::to_string(action).unwrap_or_default().as_bytes());
    hasher.update(b"|");
    hasher.update(if preserve_settings { b"1" } else { b"0" });
    hex::encode(hasher.finalize())
}

fn batch_fingerprint(item_fingerprints: &[String]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    for fp in item_fingerprints {
        hasher.update(fp.as_bytes());
        hasher.update(b"|");
    }
    hex::encode(hasher.finalize())
}

/// Check whether a file path holds nothing the user authored: a log folder, or a cache Agora
/// itself writes when it reads the instance.
fn is_baseline_ignored(rel: &str) -> bool {
    // A dependency cache from a version that kept it beside the game's own files. Reading an
    // instance writes it, so counting it made an untouched import look edited and the wizard
    // offer a second copy. The file now lives in `.agora/`, which is already excluded from the
    // copy and the inventory; this keeps the instances that already have the old one updatable.
    if rel.trim_end_matches('/') == "dependency_cache.json" {
        return true;
    }
    // Use Path to check prefixes like "logs/", "crash-reports/".
    let p = Path::new(rel);
    for component in p.components() {
        if let std::path::Component::Normal(name) = component {
            let name = name.to_string_lossy();
            if name == "logs" || name == "crash-reports" {
                return true;
            }
        }
    }
    false
}

/// Compare an inventory against the stored baseline and return true if the
/// meaningful (non-ignored, non-Agora-internal) files match.
fn is_baseline_unchanged(
    current: &[InstanceImportFileRecord],
    baseline: &[InstanceImportFileRecord],
) -> bool {
    let meaningful_current: Vec<_> = current
        .iter()
        .filter(|f| !is_baseline_ignored(&f.relative_path))
        .collect();
    let meaningful_baseline: Vec<_> = baseline
        .iter()
        .filter(|f| !is_baseline_ignored(&f.relative_path))
        .collect();

    if meaningful_current.len() != meaningful_baseline.len() {
        return false;
    }

    // Both are sorted by relative_path.
    for (a, b) in meaningful_current.iter().zip(meaningful_baseline.iter()) {
        if a.relative_path != b.relative_path || a.sha256 != b.sha256 {
            return false;
        }
    }
    true
}

fn inventories_equal(
    left: &[InstanceImportFileRecord],
    right: &[InstanceImportFileRecord],
) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            left.relative_path == right.relative_path
                && left.sha256 == right.sha256
                && left.size == right.size
        })
}

fn imported_metadata_unchanged(conn: &rusqlite::Connection, import: &InstanceImportRecord) -> bool {
    let Some(row) = agora_core::db::get_instance(conn, &import.instance_id)
        .ok()
        .flatten()
    else {
        return false;
    };
    let expected_tuple: Option<LoaderTuple> = serde_json::from_str(&import.source_metadata_json)
        .ok()
        .flatten();
    if let Some(tuple) = expected_tuple {
        if row.minecraft_version != tuple.minecraft_version
            || row.loader != tuple.loader
            || row.loader_version != tuple.loader_version
        {
            return false;
        }
    }
    let expected_settings: LaunchSettingsPreview =
        serde_json::from_str(&import.imported_settings_json).unwrap_or(LaunchSettingsPreview {
            memory_mb: None,
            java_path: None,
            jvm_args: Vec::new(),
        });
    row.jvm_memory_mb == expected_settings.memory_mb.unwrap_or(4096)
        && row.java_path == expected_settings.java_path
        && row.jvm_custom_args == expected_settings.jvm_args.join(" ")
}

fn source_metadata_matches_baseline(
    tuple: Option<&LoaderTuple>,
    settings: &LaunchSettingsPreview,
    preserve_settings: bool,
    import: &InstanceImportRecord,
) -> bool {
    let baseline_tuple: Option<LoaderTuple> = serde_json::from_str(&import.source_metadata_json)
        .ok()
        .flatten();
    if tuple != baseline_tuple.as_ref() {
        return false;
    }
    if !preserve_settings {
        return true;
    }
    let baseline_settings: LaunchSettingsPreview =
        serde_json::from_str(&import.imported_settings_json).unwrap_or(LaunchSettingsPreview {
            memory_mb: None,
            java_path: None,
            jvm_args: Vec::new(),
        });
    settings.memory_mb.unwrap_or(4096) == baseline_settings.memory_mb.unwrap_or(4096)
        && settings.java_path == baseline_settings.java_path
        && settings.jvm_args == baseline_settings.jvm_args
}

/// Sanitize launch settings from a candidate into the subset we preserve.
fn sanitize_settings(candidate: &ImportCandidate, preserve: bool) -> LaunchSettingsPreview {
    if !preserve {
        return LaunchSettingsPreview {
            memory_mb: None,
            java_path: None,
            jvm_args: Vec::new(),
        };
    }

    // Keep memory, filter java_path (reject launcher-owned paths), keep safe JVM args.
    let java_path = candidate
        .settings_preview
        .java_path
        .as_ref()
        .filter(|jp| {
            // Reject paths that look launcher-owned (within the launcher's directories).
            !jp.contains("PrismLauncher")
                && !jp.contains("CurseForge")
                && !jp.contains("ModrinthApp")
                && !jp.contains("com.modrinth.theseus")
                && !jp.contains("com.modrinth.app")
        })
        .cloned();

    LaunchSettingsPreview {
        // A value the source gives is the user's; only one the JVM cannot express is dropped so
        // the importer's safe default applies instead.
        memory_mb: candidate
            .settings_preview
            .memory_mb
            .filter(|memory| crate::gc::memory_mb_is_possible(*memory)),
        java_path,
        jvm_args: candidate
            .settings_preview
            .jvm_args
            .iter()
            .filter(|argument| crate::launcher_import::safe_jvm_argument(argument))
            .cloned()
            .collect(),
    }
}

fn rediscover_selection(selection: &ImportSelection) -> Option<ImportCandidate> {
    let (_, root) = selection.installation_key.split_once(':')?;
    let root = Path::new(root);
    let discovery = match selection.launcher_kind {
        LauncherKind::Prism => launcher_import::discover_prism_launcher(Some(root)),
        LauncherKind::CurseForge => launcher_import::discover_curseforge_launcher(Some(root)),
        LauncherKind::Modrinth => launcher_import::discover_modrinth_launcher(Some(root)),
    };
    discovery
        .candidates
        .into_iter()
        .find(|candidate| candidate.source_key == selection.source_key)
}

// ---------------------------------------------------------------------------
// LauncherImportService
// ---------------------------------------------------------------------------

/// Core service for launcher-instance discovery, planning, and execution.
#[derive(Clone)]
pub struct LauncherImportService {
    ctx: Ctx,
}

/// Explicit consent for a launcher refresh that replaces merged pack content.
#[derive(Clone, Copy, Debug, Default)]
pub struct LauncherRefreshOptions {
    pub drop_merged_packs: bool,
}

struct ImportJobGuard {
    staging: PathBuf,
    ctx: Ctx,
    job_id: String,
    armed: bool,
}

impl ImportJobGuard {
    fn new(staging: PathBuf, ctx: Ctx, job_id: String) -> Self {
        Self {
            staging,
            ctx,
            job_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ImportJobGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.staging);
        if let Ok(connection) = self.ctx.db() {
            let _ = db::delete_instance_import_job(&connection, &self.job_id);
        }
    }
}

impl LauncherImportService {
    /// Create a new service from the core context.
    pub fn new(ctx: Ctx) -> Self {
        Self { ctx }
    }

    /// Discover instances from all three source launchers.
    ///
    /// If `custom_root` is provided, it is passed to each adapter as a manual
    /// root hint in addition to any platform-default paths.
    pub fn discover(&self, custom_root: Option<PathBuf>) -> LauncherImportDiscovery {
        let custom = custom_root.as_deref();
        LauncherImportDiscovery {
            prism: launcher_import::discover_prism_launcher(custom),
            curseforge: launcher_import::discover_curseforge_launcher(custom),
            modrinth: launcher_import::discover_modrinth_launcher(custom),
            instances_root: self.ctx.paths.instances_root().display().to_string(),
        }
    }

    /// Build a fingerprinted immutable import plan from user selections.
    ///
    /// This step is read-only: it re-reads source metadata, resolves
    /// collisions, checks provenance, and validates loader support. It does
    /// not copy files or modify any state.
    pub fn plan(&self, selections: Vec<ImportSelection>) -> LauncherResult<LauncherImportPlan> {
        if selections.is_empty() {
            return Ok(LauncherImportPlan {
                batch_fingerprint: String::new(),
                items: Vec::new(),
                peak_bytes: 0,
                total_files: 0,
                batch_blockers: Vec::new(),
            });
        }

        // Re-discover candidates to re-validate source metadata.
        let discovery = self.discover(None);
        let all_candidates: Vec<&ImportCandidate> = discovery.all_candidates();

        let mut items: Vec<PerItemPlan> = Vec::new();
        let mut used_ids: Vec<String> = Vec::new();
        let mut used_names: Vec<String> = Vec::new();
        let mut peak_bytes: u64 = 0;
        let mut total_files: u64 = 0;

        // Open a single DB connection for provenance checks.
        let conn = self.ctx.db().ok();

        for sel in &selections {
            let rediscovered_custom = rediscover_selection(sel);
            let candidate = all_candidates
                .iter()
                .find(|c| {
                    c.launcher == sel.launcher_kind
                        && c.source_key == sel.source_key
                        && c.launcher_installation_key == sel.installation_key
                })
                .copied()
                .or(rediscovered_custom.as_ref());

            let candidate = match candidate {
                Some(c) => c,
                None => {
                    items.push(PerItemPlan {
                        fingerprint: String::new(),
                        destination_id: String::new(),
                        destination_name: sel.destination_name.clone().unwrap_or_default(),
                        action: ItemAction::New,
                        source_key: sel.source_key.clone(),
                        launcher_kind: sel.launcher_kind,
                        installation_key: sel.installation_key.clone(),
                        source_path: String::new(),
                        loader_tuple: None,
                        total_bytes: 0,
                        total_files: 0,
                        preserve_settings: sel.preserve_settings,
                        sanitized_settings: LaunchSettingsPreview {
                            memory_mb: None,
                            java_path: None,
                            jvm_args: Vec::new(),
                        },
                        existing_import: None,
                        blockers: vec!["Candidate not found in current discovery".to_string()],
                        warnings: Vec::new(),
                    });
                    continue;
                }
            };

            let mut blockers: Vec<String> = Vec::new();
            let mut warnings: Vec<String> = Vec::new();

            // Reject unsupported candidates.
            if let CandidateStatus::Unsupported { reasons } = &candidate.status {
                blockers.extend(reasons.clone());
            }

            // If this is NeedsReview, add a warning but allow through if no blockers.
            if matches!(candidate.status, CandidateStatus::NeedsReview) {
                warnings.extend(candidate.warnings.clone());
                // If no loader tuple, add a blocker.
                if candidate.loader_tuple.is_none() {
                    blockers.push("No loader tuple could be determined".to_string());
                }
            }

            // Validate loader support.
            let (resolved_tuple, loader_blockers, loader_warnings) =
                if let Some(ref tuple) = candidate.loader_tuple {
                    check_loader_supported(tuple)
                } else {
                    (
                        None,
                        vec!["No loader tuple available".to_string()],
                        Vec::new(),
                    )
                };
            blockers.extend(loader_blockers);
            warnings.extend(loader_warnings);

            let requested_name = sel
                .destination_name
                .clone()
                .unwrap_or_else(|| candidate.display_name.clone());
            let sanitized = sanitize_settings(candidate, sel.preserve_settings);

            // Is an id free? Asked of `instances`, which every game writes, rather than of the
            // Minecraft instances a list would show: another game's instance owns its id even
            // with its folder offline. Ids this plan batch has already claimed are taken too,
            // and a database that cannot answer counts as taken (a suffix, then the write's own
            // refusal, rather than a plan that cannot be carried out).
            let taken = |id: &str| {
                used_ids.iter().any(|used| used == id)
                    || conn.as_ref().is_some_and(|connection| {
                        db::instance_id_exists(connection, id).unwrap_or(true)
                    })
            };
            // Also check existing instance names, so a new copy does not take another's.
            let existing_names: Vec<String> = conn
                .as_ref()
                .and_then(|c| agora_core::db::list_instances(c).ok())
                .map(|rows| rows.into_iter().map(|r| r.name).collect())
                .unwrap_or_default();

            // Check provenance: has this source been imported before?
            let existing_import = conn.as_ref().and_then(|c| {
                find_instance_import_by_source(
                    c,
                    serde_json::to_string(&sel.launcher_kind)
                        .unwrap_or_default()
                        .trim_matches('"'),
                    &sel.installation_key,
                    &sel.source_key,
                )
                .ok()
                .flatten()
            });

            // Determine action and destination. Updates always target the
            // previously imported instance rather than a collision suffix.
            let (action, dest_id, dest_name, planned_existing_import) =
                if let Some(ref import) = existing_import {
                    // Check if the current Agora destination is unchanged.
                    let baseline = conn
                        .as_ref()
                        .and_then(|c| {
                            agora_core::db::list_instance_import_files(c, &import.instance_id).ok()
                        })
                        .unwrap_or_default();

                    let current_inv = self
                        .ctx
                        .paths
                        .instance_dir(&import.instance_id)
                        .ok()
                        .and_then(|path| hash_payload(&path).ok())
                        .unwrap_or_default();

                    let metadata_unchanged = conn
                        .as_ref()
                        .is_some_and(|connection| imported_metadata_unchanged(connection, import));
                    if !baseline.is_empty()
                        && is_baseline_unchanged(&current_inv, &baseline)
                        && metadata_unchanged
                    {
                        let existing_name = conn
                            .as_ref()
                            .and_then(|connection| {
                                agora_core::db::get_instance(connection, &import.instance_id)
                                    .ok()
                                    .flatten()
                            })
                            .map(|row| row.name)
                            .unwrap_or_else(|| requested_name.clone());
                        let source_inventory =
                            hash_payload(&candidate.payload_root).unwrap_or_default();
                        let action = if is_baseline_unchanged(&source_inventory, &baseline)
                            && source_metadata_matches_baseline(
                                candidate.loader_tuple.as_ref(),
                                &sanitized,
                                sel.preserve_settings,
                                import,
                            ) {
                            ItemAction::Unchanged
                        } else {
                            ItemAction::Update
                        };
                        (
                            action,
                            import.instance_id.clone(),
                            existing_name,
                            Some(import.clone()),
                        )
                    } else {
                        warnings.push(
                            "Agora copy was modified; offering a new copy instead of update"
                                .to_string(),
                        );
                        let id = resolve_destination_id(candidate, Some(&requested_name), taken);
                        (ItemAction::New, id, requested_name.clone(), None)
                    }
                } else {
                    let id = resolve_destination_id(candidate, Some(&requested_name), taken);
                    (ItemAction::New, id, requested_name.clone(), None)
                };

            if !used_ids.contains(&dest_id) {
                used_ids.push(dest_id.clone());
            }

            // A new copy never reuses another instance's display name: the
            // folder id is already made unique above, and the name gets the
            // same "(2)" suffix `.mrpack` imports suggest. Updates keep the
            // name of the instance they update.
            let dest_name = if matches!(action, ItemAction::New) {
                let normalized = |name: &str| name.trim().to_lowercase();
                let unique = crate::import::next_free_name(&dest_name, |candidate| {
                    existing_names
                        .iter()
                        .chain(used_names.iter())
                        .any(|taken| normalized(taken) == normalized(candidate))
                });
                if unique != dest_name {
                    warnings.push(format!(
                        "An instance named \"{dest_name}\" already exists; importing as \"{unique}\". Edit the name to choose another."
                    ));
                }
                used_names.push(unique.clone());
                unique
            } else {
                dest_name
            };

            // Build source path string for provenance.
            let source_path = candidate.payload_root.to_string_lossy().to_string();

            let per_item_fingerprint = plan_fingerprint(
                &sel.source_key,
                sel.launcher_kind,
                &dest_id,
                &action,
                sel.preserve_settings,
            );

            let total_bytes = candidate.inventory.total_bytes;
            let total_file_count = candidate.inventory.total_files;
            peak_bytes = peak_bytes.saturating_add(total_bytes);
            total_files = total_files.saturating_add(total_file_count);

            items.push(PerItemPlan {
                fingerprint: per_item_fingerprint,
                destination_id: dest_id,
                destination_name: dest_name,
                action,
                source_key: sel.source_key.clone(),
                launcher_kind: sel.launcher_kind,
                installation_key: sel.installation_key.clone(),
                source_path,
                loader_tuple: resolved_tuple,
                total_bytes,
                total_files: total_file_count,
                preserve_settings: sel.preserve_settings,
                sanitized_settings: sanitized,
                existing_import: planned_existing_import,
                blockers,
                warnings,
            });
        }

        let item_fingerprints: Vec<String> = items.iter().map(|i| i.fingerprint.clone()).collect();
        let bfp = batch_fingerprint(&item_fingerprints);

        let mut batch_blockers = Vec::new();
        if agora_core::helpers::check_disk_space_for(&self.ctx.paths.staging_root(), peak_bytes)
            .is_err()
        {
            batch_blockers.push(format!(
                "Not enough free disk space for {} bytes of instance data plus safety headroom",
                peak_bytes
            ));
        }

        Ok(LauncherImportPlan {
            batch_fingerprint: bfp,
            items,
            peak_bytes,
            total_files,
            batch_blockers,
        })
    }

    /// Execute a previously-built import plan.
    ///
    /// Each item is handled independently. Successes are kept if a sibling
    /// fails. The plan's source paths are re-validated before any mutation.
    pub async fn execute(
        &self,
        plan: LauncherImportPlan,
    ) -> LauncherResult<LauncherImportBatchResult> {
        self.execute_with_options(plan, LauncherRefreshOptions::default())
            .await
    }

    pub async fn execute_with_options(
        &self,
        plan: LauncherImportPlan,
        options: LauncherRefreshOptions,
    ) -> LauncherResult<LauncherImportBatchResult> {
        if !plan.batch_blockers.is_empty() {
            return Err(LauncherError::DiskFull);
        }
        agora_core::helpers::check_disk_space_for(&self.ctx.paths.staging_root(), plan.peak_bytes)?;
        // Validate network policy once for the batch.
        let policy = self.ctx.launch_network_policy()?;
        let operation = self
            .ctx
            .operation_manager
            .register("Import launcher instances");
        let operation_id = operation.id().clone();
        let cancellation = operation.token().clone();

        let mut outcomes: Vec<PerItemOutcome> = Vec::new();

        // One byte bar covers the whole run: only the items this run will copy
        // count, so skipped items do not hold the bar back.
        let runnable: Vec<&PerItemPlan> = plan
            .items
            .iter()
            .filter(|item| {
                item.blockers.is_empty() && !matches!(item.action, ItemAction::Unchanged)
            })
            .collect();
        let batch_bytes_total: u64 = runnable.iter().map(|item| item.total_bytes).sum();
        let mut batch_bytes_done: u64 = 0;
        let mut runnable_index: usize = 0;

        for (index, item) in plan.items.iter().enumerate() {
            if cancellation.is_cancelled() {
                outcomes.extend(
                    plan.items[index..]
                        .iter()
                        .map(|_| PerItemOutcome::Cancelled {
                            reason: "Import cancelled".into(),
                        }),
                );
                break;
            }
            // Skip items with blockers.
            if !item.blockers.is_empty() {
                outcomes.push(PerItemOutcome::Skipped {
                    reason: item.blockers.join("; "),
                });
                continue;
            }
            if matches!(item.action, ItemAction::Unchanged) {
                outcomes.push(PerItemOutcome::Skipped {
                    reason: "Already imported and unchanged".into(),
                });
                continue;
            }

            runnable_index += 1;
            let batch = BatchProgress {
                index: runnable_index,
                count: runnable.len(),
                bytes_before: batch_bytes_done,
                bytes_total: batch_bytes_total,
            };
            self.ctx.report_progress(
                ProgressEvent::new(
                    operation_id.clone(),
                    ProgressPhase::Staging,
                    format!(
                        "Importing {} ({} of {})",
                        item.destination_name, batch.index, batch.count
                    ),
                )
                .with_progress(batch.fraction())
                .with_sub_label(item.destination_name.clone())
                .with_bytes(batch.bytes_before, batch.bytes_total.max(1)),
            );
            let result = self
                .execute_item(item, &policy, &cancellation, &operation_id, batch, options)
                .await;
            batch_bytes_done = batch_bytes_done.saturating_add(item.total_bytes);

            match result {
                Ok(outcome) => outcomes.push(outcome),
                Err(_error) if cancellation.is_cancelled() => {
                    outcomes.push(PerItemOutcome::Cancelled {
                        reason: "Import cancelled".into(),
                    });
                }
                Err(e) => outcomes.push(PerItemOutcome::Failed {
                    error: import_failure_message(&item.destination_name, &e),
                    warnings: item.warnings.clone(),
                }),
            }
        }

        self.ctx.report_progress(
            ProgressEvent::new(
                operation_id,
                ProgressPhase::Done,
                "Launcher import complete",
            )
            .with_progress(1.0),
        );
        operation.complete();
        Ok(LauncherImportBatchResult { outcomes })
    }

    /// Execute a single planned item.
    /// Fetch the Minecraft version metadata and install the loader an imported
    /// instance plays with. A failure to reach the server does not fail the
    /// import: the files are local and already copied, so the note says what is
    /// missing and the launch fetches the metadata (and offers the loader repair)
    /// once Agora is online. Any other failure still fails the import.
    async fn prepare_runtime_or_defer(
        &self,
        mc_version: &str,
        loader_name: &str,
        loader_version: &str,
        policy: &NetworkPolicy,
        notes: &mut Vec<String>,
    ) -> LauncherResult<()> {
        if mc_version.is_empty() {
            return Ok(());
        }
        let minecraft_root = self.ctx.paths.minecraft_runtime_root();
        if let Err(error) = crate::minecraft_metadata::ensure_base_version_metadata(
            &minecraft_root,
            mc_version,
            policy,
            self.ctx.outbound_gate(),
        )
        .await
        {
            if !is_unreachable(&error) {
                return Err(error);
            }
            notes.push(deferred_download_note(
                mc_version,
                loader_name,
                loader_version,
                &error,
            ));
            return Ok(());
        }
        if !loader_name.is_empty() && loader_name != "vanilla" {
            if let Err(error) = LoaderService::new(self.ctx.clone())
                .ensure_installed(loader_name, mc_version, loader_version, false)
                .await
            {
                if !is_unreachable(&error) {
                    return Err(error);
                }
                notes.push(deferred_download_note(
                    "",
                    loader_name,
                    loader_version,
                    &error,
                ));
            }
        }
        Ok(())
    }

    async fn execute_item(
        &self,
        item: &PerItemPlan,
        policy: &NetworkPolicy,
        cancellation: &CancellationToken,
        operation_id: &agora_core::event_sink::OperationId,
        batch: BatchProgress,
        options: LauncherRefreshOptions,
    ) -> LauncherResult<PerItemOutcome> {
        check_cancelled(cancellation)?;
        let source_path = PathBuf::from(&item.source_path);
        let source_path = source_path
            .canonicalize()
            .map_err(|error| LauncherError::Generic {
                code: "ERR_IMPORT_SOURCE_MISSING".into(),
                message: format!("Cannot resolve source directory: {error}"),
            })?;
        if !source_path.is_dir() {
            return Err(LauncherError::Generic {
                code: "ERR_IMPORT_SOURCE_MISSING".into(),
                message: format!(
                    "Source directory no longer exists: {}",
                    source_path.display()
                ),
            });
        }
        let app_root = self
            .ctx
            .paths
            .root()
            .canonicalize()
            .unwrap_or_else(|_| self.ctx.paths.root().to_path_buf());
        if source_path.starts_with(&app_root) {
            return Err(LauncherError::Generic {
                code: "ERR_IMPORT_RECURSIVE_SOURCE".into(),
                message: "Agora's own data directory cannot be used as an import source.".into(),
            });
        }

        let dest_id = &item.destination_id;
        let dest_name = &item.destination_name;
        let previous_row = if matches!(item.action, ItemAction::Update) {
            let connection = self.ctx.db().map_err(|error| LauncherError::Generic {
                code: "ERR_LOCAL_STATE_FAILED".into(),
                message: error.to_string(),
            })?;
            agora_core::db::get_instance(&connection, dest_id).map_err(|error| {
                LauncherError::Generic {
                    code: "ERR_LOCAL_STATE_FAILED".into(),
                    message: error.to_string(),
                }
            })?
        } else {
            None
        };

        // ── Acquire destination lock ─────────────────────────────────────
        let lock = InstanceGuard::for_mutation_while_running_async(
            &self.ctx,
            dest_id,
            "launcher-import-execute",
        )
        .await?;

        // ── Create import job ────────────────────────────────────────────
        let final_path = self.ctx.paths.instances_root().join(dest_id);
        let mut pack_state = if matches!(item.action, ItemAction::Update) {
            let connection = self.ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
            let mut state = pack_state::read_instance(&final_path, &connection, dest_id)?;
            let merged: Vec<&str> = state
                .members
                .iter()
                .filter(|member| member.role == pack_state::PackRole::Merged)
                .map(|member| member.source.display_name.as_str())
                .collect();
            if !merged.is_empty() && !options.drop_merged_packs {
                return Err(LauncherError::Generic {
                    code: "ERR_IMPORT_REFRESH_MERGED_PACKS".into(),
                    message: format!("ERR_IMPORT_REFRESH_MERGED_PACKS: Launcher refresh would drop these merged packs: {}. Nothing was changed.", merged.join(", ")),
                });
            }
            if !merged.is_empty() {
                state
                    .members
                    .retain(|member| member.role == pack_state::PackRole::Base);
                let base_id = state.base().map(|member| member.member_id.clone());
                for layers in state.layers.values_mut() {
                    layers.retain(|layer| match &layer.source {
                        pack_state::LayerSource::Player => true,
                        pack_state::LayerSource::Member(id) => Some(id) == base_id.as_ref(),
                    });
                }
                state.layers.retain(|_, layers| !layers.is_empty());
                state.overrides.retain(|_, choice| {
                    choice
                        .declined_members
                        .retain(|id| Some(id) == base_id.as_ref());
                    !choice.declined_members.is_empty()
                });
            }
            state
        } else {
            pack_state::PackState::default()
        };
        let job_id = format!("import-job-{}", Uuid::new_v4());
        let staging_path = self
            .ctx
            .paths
            .staging_root()
            .join(format!(".agora-import-{dest_id}-{}", Uuid::new_v4()));
        let quarantine_path = matches!(item.action, ItemAction::Update).then(|| {
            self.ctx
                .paths
                .staging_root()
                .join(format!(".agora-quarantine-{dest_id}-{}", Uuid::new_v4()))
        });
        std::fs::create_dir_all(self.ctx.paths.instances_root()).map_err(|error| {
            LauncherError::Generic {
                code: "ERR_IMPORT_MKDIR".into(),
                message: format!("Cannot create instances directory: {error}"),
            }
        })?;

        // Register staging path just for job tracking.
        let staging = staging_path.clone();
        let final_dir = final_path.clone();

        let job = InstanceImportJob {
            job_id: job_id.clone(),
            instance_id: dest_id.clone(),
            launcher_kind: serde_json::to_string(&item.launcher_kind)
                .unwrap_or_default()
                .trim_matches('"')
                .to_string(),
            source_instance_key: item.source_key.clone(),
            staging_path: staging.to_string_lossy().to_string(),
            final_path: final_dir.to_string_lossy().to_string(),
            quarantine_path: quarantine_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            state: "staging".to_string(),
            plan_fingerprint: item.fingerprint.clone(),
            error: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
            receipts: true,
        };

        // The journal is required: without it a crash between rename and DB
        // registration can leave an unowned live directory.
        {
            let connection = self.ctx.db().map_err(|error| LauncherError::Generic {
                code: "ERR_LOCAL_STATE_FAILED".into(),
                message: format!("Cannot open import journal: {error}"),
            })?;
            agora_core::db::upsert_instance_import_job(&connection, &job).map_err(|error| {
                LauncherError::Generic {
                    code: "ERR_IMPORT_JOURNAL".into(),
                    message: format!("Cannot persist import journal: {error}"),
                }
            })?;
        }
        let mut job_guard = ImportJobGuard::new(staging.clone(), self.ctx.clone(), job_id.clone());

        // ── Create staging directory ─────────────────────────────────────
        std::fs::create_dir_all(&staging).map_err(|e| LauncherError::Generic {
            code: "ERR_IMPORT_MKDIR".into(),
            message: format!("Cannot create staging directory: {e}"),
        })?;

        let rollback_staging = || -> LauncherResult<()> {
            let _ = std::fs::remove_dir_all(&staging);
            if let Ok(connection) = self.ctx.db() {
                let _ = db::delete_instance_import_job(&connection, &job_id);
            }
            Ok(())
        };

        // Mark the staging folder before anything is copied into it. The marker travels with the
        // folder into the final directory on the rename, so recovery can prove it created it.
        if let Err(error) = write_import_owner_marker(&staging, &job_id) {
            let _ = rollback_staging();
            return Err(error);
        }

        // ── Stage: copy payload with hashing ─────────────────────────────
        let mut copied_bytes = 0u64;
        let mut last_reported = 0u64;
        let mut report_bytes = |delta: u64| {
            copied_bytes = copied_bytes.saturating_add(delta);
            if copied_bytes.saturating_sub(last_reported) >= 4 * 1024 * 1024
                || copied_bytes >= item.total_bytes
            {
                last_reported = copied_bytes;
                // Bytes are reported for the whole run, so the bar moves across
                // instances instead of restarting at each one.
                let run_bytes = batch.bytes_before.saturating_add(copied_bytes);
                self.ctx.report_progress(
                    ProgressEvent::new(
                        operation_id.clone(),
                        ProgressPhase::Staging,
                        format!(
                            "Copying {} ({} of {})",
                            item.destination_name, batch.index, batch.count
                        ),
                    )
                    .with_progress((run_bytes as f64 / batch.bytes_total.max(1) as f64).min(1.0))
                    .with_sub_label(item.destination_name.clone())
                    .with_bytes(run_bytes, batch.bytes_total.max(1)),
                );
            }
        };
        let file_inventory = match copy_payload_control(
            &source_path,
            &staging,
            Some(cancellation),
            &mut report_bytes,
        ) {
            Ok(inv) => inv,
            Err(e) => {
                let _ = rollback_staging();
                return Err(LauncherError::Generic {
                    code: "ERR_IMPORT_COPY".into(),
                    message: e,
                });
            }
        };
        if let Err(error) = check_cancelled(cancellation) {
            let _ = rollback_staging();
            return Err(error);
        }

        // Re-hash the source after copying so additions, removals, and same-size
        // mutations cannot produce a torn instance.
        if ensure_source_stable(&source_path, &file_inventory).is_err() {
            let _ = rollback_staging();
            return Err(LauncherError::Generic {
                code: "ERR_IMPORT_SOURCE_CHANGED".into(),
                message: "Source files changed while Agora was copying them.".into(),
            });
        }

        // ── Build manifest arrays ────────────────────────────────────────
        let source_label = match item.launcher_kind {
            LauncherKind::Prism => "prism",
            LauncherKind::CurseForge => "curseforge",
            LauncherKind::Modrinth => "modrinth",
        };

        let manifest_loader = item
            .loader_tuple
            .as_ref()
            .map(|tuple| tuple.loader.as_str())
            .unwrap_or("vanilla");
        let manifest_mc_version = item
            .loader_tuple
            .as_ref()
            .map(|tuple| tuple.minecraft_version.as_str())
            .unwrap_or("");
        let ((mut mods, resourcepacks, shaders, datapacks, worlds), copy_notes) =
            build_manifest_arrays(&staging, source_label, manifest_loader, manifest_mc_version)?;
        // Copied jars carry no download source. Where the user allows Modrinth,
        // ask it (one batched hash lookup) so a pack made from this setup can
        // be installed elsewhere. This never fails the import.
        if crate::modrinth::ModrinthService::new(self.ctx.clone())
            .check_enabled()
            .is_ok()
        {
            agora_core::source_identify::identify_mods_on_modrinth(&staging, &mut mods).await;
        }

        let (loader_name, loader_version, mc_version) = item
            .loader_tuple
            .as_ref()
            .map(|t| {
                (
                    t.loader.clone(),
                    t.loader_version.clone(),
                    t.minecraft_version.clone(),
                )
            })
            .unwrap_or_else(|| (String::new(), String::new(), String::new()));

        // Synthesize PackOrigin for launcher batch — platform Launcher, honest
        // identity is launcher_kind + installation_key + source_key. No
        // project/version id exists for a launcher copy; hash covers drift.
        let launcher_kind_str = match item.launcher_kind {
            LauncherKind::Prism => "prism",
            LauncherKind::CurseForge => "curseforge",
            LauncherKind::Modrinth => "modrinth",
        };
        let pack_files_for_manifest =
            pack_inventory::collect_pack_inventory(&staging).map_err(|message| {
                LauncherError::Generic {
                    code: "ERR_PACK_STATE_WRITE".into(),
                    message,
                }
            })?;
        let pack_hash_for_manifest = if pack_files_for_manifest.is_empty() {
            None
        } else {
            Some(crate::pack_inventory::pack_content_hash(
                &pack_files_for_manifest,
            ))
        };
        let pack_origin = agora_core::models::PackOrigin {
            platform: agora_core::models::PackPlatform::Launcher,
            pack_name: dest_name.clone(),
            project_id: None,
            version_id: None,
            version_number: None,
            origin_url: None,
            pack_content_hash: pack_hash_for_manifest,
            pack_minecraft_version: if mc_version.is_empty() {
                None
            } else {
                Some(mc_version.clone())
            },
            pack_loader: if loader_name.is_empty() {
                None
            } else {
                Some(loader_name.clone())
            },
            pack_loader_version: if loader_version.is_empty() {
                None
            } else {
                Some(loader_version.clone())
            },
            launcher_kind: Some(launcher_kind_str.to_string()),
            installation_key: Some(item.installation_key.clone()),
            source_key: Some(item.source_key.clone()),
            cloned_from: None,
            installed_at: chrono::Utc::now().to_rfc3339(),
        };

        let manifest = InstanceManifest {
            manifest_version: agora_core::models::CURRENT_MANIFEST_VERSION,
            game_data: Default::default(),
            pack_origin: Some(pack_origin.clone()),
            instance_id: dest_id.clone(),
            name: dest_name.clone(),
            minecraft_version: mc_version.clone(),
            loader: loader_name.clone(),
            loader_version: loader_version.clone(),
            is_locked: previous_row.as_ref().is_some_and(|row| row.is_locked),
            created_from_pack: None,
            mods,
            resourcepacks,
            shaders,
            datapacks,
            worlds,
            user_preferences: copied_memory_preferences(item, source_label),
        };

        pack_state.set_base(
            &pack_origin,
            pack_inventory::baseline_files(pack_files_for_manifest, &manifest),
            None,
        );
        if matches!(item.action, ItemAction::Update) {
            preserve_referenced_displaced(&final_path, &staging, &pack_state)?;
        }
        pack_state::write_unpublished(&staging, &pack_state)?;

        agora_core::helpers::atomic_write_manifest(
            &staging.join("instance_manifest.json"),
            &manifest,
        )
        .map_err(|e| LauncherError::Generic {
            code: "ERR_IMPORT_WRITE".into(),
            message: format!("Cannot write manifest: {e}"),
        })?;

        // Update job state.
        {
            let connection = self.ctx.db().map_err(|error| {
                let _ = rollback_staging();
                LauncherError::Generic {
                    code: "ERR_IMPORT_JOURNAL".into(),
                    message: format!("Cannot reopen import journal: {error}"),
                }
            })?;
            let mut j = job.clone();
            j.state = match item.action {
                ItemAction::New => "prepared_new",
                ItemAction::Update => "prepared_update",
                ItemAction::Unchanged => "prepared_new",
            }
            .to_string();
            j.updated_at = chrono::Utc::now().to_rfc3339();
            db::upsert_instance_import_job(&connection, &j).map_err(|error| {
                LauncherError::Generic {
                    code: "ERR_IMPORT_JOURNAL".into(),
                    message: format!("Cannot update import journal: {error}"),
                }
            })?;
        }

        // ── Health scan ──────────────────────────────────────────────────
        let health_report =
            health::health(&staging, &manifest, Some(&self.ctx.paths.registry_db()));
        self.ctx.report_progress(
            ProgressEvent::new(
                operation_id.clone(),
                ProgressPhase::HealthScan,
                format!("Checked {}", item.destination_name),
            )
            .with_sub_label(item.destination_name.clone()),
        );
        let mut health_warnings: Vec<String> = copy_notes;
        if health_report.score == HealthScore::Red {
            push_blocker_lines(&mut health_warnings, &health_report.blockers);
        }

        // ── Handle new vs update ─────────────────────────────────────────
        match item.action {
            ItemAction::New => {
                // ── Bootstrap Mojang metadata and install loader ─────────
                // Offline, the local files are still imported: what could not be
                // downloaded is fetched when the instance is next played.
                if let Err(e) = self
                    .prepare_runtime_or_defer(
                        &mc_version,
                        &loader_name,
                        &loader_version,
                        policy,
                        &mut health_warnings,
                    )
                    .await
                {
                    let _ = rollback_staging();
                    return Err(e);
                }
                if let Err(error) = check_cancelled(cancellation) {
                    let _ = rollback_staging();
                    return Err(error);
                }
                if let Err(error) = ensure_source_stable(&source_path, &file_inventory) {
                    let _ = rollback_staging();
                    return Err(error);
                }

                // ── Atomic rename ────────────────────────────────────────
                if let Err(error) = persist_import_job_state(&self.ctx, &job, "promoting_new") {
                    let _ = rollback_staging();
                    return Err(error);
                }
                if final_dir.exists() {
                    let _ = rollback_staging();
                    return Err(LauncherError::Generic {
                        code: "ERR_INSTANCE_EXISTS".into(),
                        message: format!("Instance '{dest_id}' already exists on disk"),
                    });
                }

                std::fs::rename(&staging, &final_dir).map_err(|e| LauncherError::Generic {
                    code: "ERR_IMPORT_FINALIZE".into(),
                    message: format!("Cannot finalize import: {e}"),
                })?;
                if let Err(error) = persist_import_job_state(&self.ctx, &job, "promoted_new") {
                    let _ = std::fs::rename(&final_dir, &staging);
                    let _ = rollback_staging();
                    return Err(error);
                }

                // ── DB registration ──────────────────────────────────────
                let row = InstanceRow {
                    instance_id: dest_id.clone(),
                    name: dest_name.clone(),
                    minecraft_version: mc_version.clone(),
                    loader: loader_name.clone(),
                    loader_version: loader_version.clone(),
                    is_modpack: false,
                    is_locked: false,
                    last_launched_at: None,
                    jvm_memory_mb: item.sanitized_settings.memory_mb.unwrap_or(4096),
                    jvm_memory_mode: if item.sanitized_settings.memory_mb.is_some() {
                        "manual".into()
                    } else {
                        "auto".into()
                    },
                    jvm_gc: "auto".into(),
                    jvm_custom_args: item.sanitized_settings.jvm_args.join(" "),
                    jvm_always_pre_touch: crate::jvm_config::recommended_java_version_for_minecraft(
                        &mc_version,
                    ) < 21,
                    created_at: chrono::Utc::now().to_rfc3339(),
                    java_path: item.sanitized_settings.java_path.clone(),
                    java_incompatible_override: false,
                    icon_path: None,
                    launch_mode_override: match item
                        .loader_tuple
                        .as_ref()
                        .map(|t| t.loader.as_str())
                    {
                        Some("vanilla") | None => "auto".to_string(),
                        _ => "auto".to_string(),
                    },
                    import_source: Some(source_label.to_string()),
                    total_play_ms: 0,
                };

                let conn = match self.ctx.db() {
                    Ok(c) => c,
                    Err(e) => {
                        // Rollback: move final dir back to staging for cleanup.
                        let _ = std::fs::rename(&final_dir, &staging);
                        let _ = rollback_staging();
                        return Err(LauncherError::Generic {
                            code: "ERR_LOCAL_STATE_FAILED".into(),
                            message: format!("Failed to open local state DB: {e}"),
                        });
                    }
                };

                // ── Persist import provenance ────────────────────────────
                let import_record = InstanceImportRecord {
                    instance_id: dest_id.clone(),
                    launcher_kind: serde_json::to_string(&item.launcher_kind)
                        .unwrap_or_default()
                        .trim_matches('"')
                        .to_string(),
                    installation_key: item.installation_key.clone(),
                    source_instance_key: item.source_key.clone(),
                    source_path: source_path.to_string_lossy().to_string(),
                    source_metadata_json: serde_json::to_string(&item.loader_tuple)
                        .unwrap_or_default(),
                    imported_settings_json: serde_json::to_string(&LaunchSettingsPreview {
                        memory_mb: Some(row.jvm_memory_mb),
                        java_path: row.java_path.clone(),
                        jvm_args: row
                            .jvm_custom_args
                            .split_whitespace()
                            .map(str::to_owned)
                            .collect(),
                    })
                    .unwrap_or_default(),
                    source_fingerprint: item.fingerprint.clone(),
                    imported_at: chrono::Utc::now().to_rfc3339(),
                    updated_at: chrono::Utc::now().to_rfc3339(),
                    last_result: "imported".to_string(),
                };

                // The row, provenance and job receipt commit together (§32.4).
                if let Err(e) = db::commit_instance_import(
                    &conn,
                    crate::GAME_ID,
                    &row,
                    &import_record,
                    &file_inventory,
                    // The job's own id is its receipt: recovery finishes the job if, and only
                    // if, this transaction committed.
                    Some(&job_id),
                ) {
                    // Nothing was registered: unpublish the folder and clean up.
                    let _ = std::fs::rename(&final_dir, &staging);
                    let _ = rollback_staging();
                    return Err(LauncherError::Generic {
                        code: "ERR_LOCAL_STATE_FAILED".into(),
                        message: format!("Failed to register imported instance: {e}"),
                    });
                }

                // ── Retire the job ───────────────────────────────────────
                // The row and its receipt together: a failure leaves both, and the next start
                // finishes the committed job.
                if let Err(error) = db::retire_instance_import_job(&conn, &job_id) {
                    eprintln!("[launcher-import] the finished job {job_id} stays for the next start: {error}");
                }
                job_guard.disarm();

                // The extraction rewrote tracked content; a pre-launch
                // snapshot reuse must not outlive the import.
                let _ = agora_core::snapshot::mark_instance_mutated(&final_dir);

                drop(lock);
                // Release the lock before returning.

                // Run health check as warning emission (non-fatal).
                let final_health =
                    health::health(&final_dir, &manifest, Some(&self.ctx.paths.registry_db()));
                if final_health.score == HealthScore::Red {
                    push_blocker_lines(&mut health_warnings, &final_health.blockers);
                }

                Ok(PerItemOutcome::Imported {
                    instance_id: dest_id.clone(),
                    warnings: health_warnings,
                })
            }

            ItemAction::Update => {
                let existing = match &item.existing_import {
                    Some(e) => e,
                    None => {
                        let _ = rollback_staging();
                        return Err(LauncherError::Generic {
                            code: "ERR_IMPORT_NO_EXISTING".into(),
                            message: "Update requested but no existing import record found"
                                .to_string(),
                        });
                    }
                };

                if final_dir.exists() {
                    pack_state::materialize_legacy_baseline(&self.ctx, &lock, &final_dir)?;
                    agora_core::snapshot::create_snapshot(
                        &final_dir,
                        Some("Before launcher import update"),
                        crate::snapshot_scope::tracked_entries(),
                    )
                    .map_err(|error| {
                        let _ = rollback_staging();
                        LauncherError::Generic {
                            code: "ERR_SNAPSHOT_FAILED".into(),
                            message: format!("Cannot create pre-update recovery snapshot: {error}"),
                        }
                    })?;
                }

                // ── Bootstrap Mojang metadata and loader (same as New) ───
                // Offline, the local files are still imported: what could not be
                // downloaded is fetched when the instance is next played.
                if let Err(e) = self
                    .prepare_runtime_or_defer(
                        &mc_version,
                        &loader_name,
                        &loader_version,
                        policy,
                        &mut health_warnings,
                    )
                    .await
                {
                    let _ = rollback_staging();
                    return Err(e);
                }
                if let Err(error) = check_cancelled(cancellation) {
                    let _ = rollback_staging();
                    return Err(error);
                }

                // ── Preserve .agora_snapshots if target exists ───────────
                let target_agora_snapshots = final_dir.join(".agora_snapshots");
                let staging_agora_snapshots = staging.join(".agora_snapshots");
                if target_agora_snapshots.exists() {
                    let _ = std::fs::remove_dir_all(&staging_agora_snapshots);
                    if let Err(message) =
                        copy_dir_recursive(&target_agora_snapshots, &staging_agora_snapshots)
                    {
                        let _ = rollback_staging();
                        return Err(LauncherError::Generic {
                            code: "ERR_SNAPSHOT_FAILED".into(),
                            message,
                        });
                    }
                }
                if let Err(error) = ensure_source_stable(&source_path, &file_inventory) {
                    let _ = rollback_staging();
                    return Err(error);
                }

                // ── Atomic swap ──────────────────────────────────────────
                // Quarantine old target, rename staging to final, restore on failure.
                let quarantine =
                    quarantine_path
                        .as_ref()
                        .ok_or_else(|| LauncherError::Generic {
                            code: "ERR_IMPORT_JOURNAL".into(),
                            message: "Update quarantine path was not journaled.".into(),
                        })?;

                if let Err(error) = persist_import_job_state(&self.ctx, &job, "swapping_update") {
                    let _ = rollback_staging();
                    return Err(error);
                }
                // The swap is a move between owner locations: the old tree leaves `instances/` for
                // the quarantine, and the staged tree takes its place. The instance-locations lock
                // is held across both renames (through the rollback paths and the quarantined
                // tree's removal), so a collection cannot list the owners between them and see
                // neither tree — the case in which it frees the blobs the returning tree needs
                // (MASTER_SPEC §32.8). A busy lock means another move is in flight: refuse and
                // leave both trees where they are.
                let _locations =
                    self.ctx
                        .wait_instance_locations("launcher-import-update")
                        .map_err(|error| LauncherError::Generic {
                            code: "ERR_IMPORT_LOCATIONS_BUSY".into(),
                            message: format!(
                        "the update of {} could not start: instance locations are busy ({}); \
                         nothing was changed",
                        final_dir.display(), error.message
                    ),
                        })?;
                if final_dir.exists() {
                    std::fs::rename(&final_dir, quarantine).map_err(|e| {
                        LauncherError::Generic {
                            code: "ERR_IMPORT_QUARANTINE".into(),
                            message: format!("Cannot quarantine old instance: {e}"),
                        }
                    })?;
                    // Mark the quarantine as soon as it exists, before anything else happens to
                    // it. A crash before this leaves an unmarked folder recovery will keep.
                    if let Err(error) = write_import_owner_marker(quarantine, &job_id) {
                        let _ = std::fs::rename(quarantine, &final_dir);
                        let _ = rollback_staging();
                        return Err(error);
                    }
                }

                if let Err(e) = std::fs::rename(&staging, &final_dir) {
                    // Restore from quarantine.
                    if final_dir.exists() {
                        let _ = std::fs::remove_dir_all(&final_dir);
                    }
                    if quarantine.exists() {
                        let _ = std::fs::rename(quarantine, &final_dir);
                        remove_import_owner_marker(&final_dir);
                    }
                    let _ = rollback_staging();
                    return Err(LauncherError::Generic {
                        code: "ERR_IMPORT_FINALIZE".into(),
                        message: format!("Cannot finalize update: {e}"),
                    });
                }
                if let Err(error) = persist_import_job_state(&self.ctx, &job, "promoted_update") {
                    let _ = std::fs::rename(&final_dir, &staging);
                    if quarantine.exists() {
                        let _ = std::fs::rename(quarantine, &final_dir);
                        remove_import_owner_marker(&final_dir);
                    }
                    let _ = rollback_staging();
                    return Err(error);
                }

                // ── Update DB ────────────────────────────────────────────
                let conn = match self.ctx.db() {
                    Ok(c) => c,
                    Err(e) => {
                        // Restore from quarantine.
                        let _ = std::fs::rename(&final_dir, &staging);
                        if quarantine.exists() {
                            let _ = std::fs::rename(quarantine, &final_dir);
                            remove_import_owner_marker(&final_dir);
                        }
                        let _ = rollback_staging();
                        return Err(LauncherError::Generic {
                            code: "ERR_LOCAL_STATE_FAILED".into(),
                            message: format!("Failed to open local state DB: {e}"),
                        });
                    }
                };

                let row = InstanceRow {
                    instance_id: dest_id.clone(),
                    name: dest_name.clone(),
                    minecraft_version: mc_version.clone(),
                    loader: loader_name.clone(),
                    loader_version: loader_version.clone(),
                    is_modpack: previous_row.as_ref().is_some_and(|row| row.is_modpack),
                    is_locked: previous_row.as_ref().is_some_and(|row| row.is_locked),
                    last_launched_at: previous_row
                        .as_ref()
                        .and_then(|row| row.last_launched_at.clone()),
                    jvm_memory_mb: if item.preserve_settings {
                        item.sanitized_settings.memory_mb.unwrap_or(4096)
                    } else {
                        previous_row
                            .as_ref()
                            .map(|row| row.jvm_memory_mb)
                            .unwrap_or(4096)
                    },
                    jvm_memory_mode: if item.preserve_settings
                        && item.sanitized_settings.memory_mb.is_some()
                    {
                        "manual".into()
                    } else {
                        previous_row
                            .as_ref()
                            .map(|row| row.jvm_memory_mode.clone())
                            .unwrap_or_else(|| "auto".into())
                    },
                    jvm_gc: previous_row
                        .as_ref()
                        .map(|row| row.jvm_gc.clone())
                        .unwrap_or_else(|| "auto".into()),
                    jvm_custom_args: if item.preserve_settings {
                        item.sanitized_settings.jvm_args.join(" ")
                    } else {
                        previous_row
                            .as_ref()
                            .map(|row| row.jvm_custom_args.clone())
                            .unwrap_or_default()
                    },
                    jvm_always_pre_touch: previous_row
                        .as_ref()
                        .map(|row| row.jvm_always_pre_touch)
                        .unwrap_or_else(|| {
                            crate::jvm_config::recommended_java_version_for_minecraft(&mc_version)
                                < 21
                        }),
                    created_at: previous_row
                        .as_ref()
                        .map(|row| row.created_at.clone())
                        .unwrap_or_else(|| existing.imported_at.clone()),
                    java_path: if item.preserve_settings {
                        item.sanitized_settings.java_path.clone()
                    } else {
                        previous_row.as_ref().and_then(|row| row.java_path.clone())
                    },
                    java_incompatible_override: previous_row
                        .as_ref()
                        .is_some_and(|row| row.java_incompatible_override),
                    icon_path: previous_row.as_ref().and_then(|row| row.icon_path.clone()),
                    launch_mode_override: previous_row
                        .as_ref()
                        .map(|row| row.launch_mode_override.clone())
                        .unwrap_or_else(|| "auto".into()),
                    import_source: Some(source_label.to_string()),
                    total_play_ms: 0,
                };

                // ── Update provenance ────────────────────────────────────
                let import_record = InstanceImportRecord {
                    instance_id: dest_id.clone(),
                    launcher_kind: existing.launcher_kind.clone(),
                    installation_key: item.installation_key.clone(),
                    source_instance_key: item.source_key.clone(),
                    source_path: source_path.to_string_lossy().to_string(),
                    source_metadata_json: serde_json::to_string(&item.loader_tuple)
                        .unwrap_or_default(),
                    imported_settings_json: serde_json::to_string(&LaunchSettingsPreview {
                        memory_mb: Some(row.jvm_memory_mb),
                        java_path: row.java_path.clone(),
                        jvm_args: row
                            .jvm_custom_args
                            .split_whitespace()
                            .map(str::to_owned)
                            .collect(),
                    })
                    .unwrap_or_default(),
                    source_fingerprint: item.fingerprint.clone(),
                    imported_at: existing.imported_at.clone(),
                    updated_at: chrono::Utc::now().to_rfc3339(),
                    last_result: "updated".to_string(),
                };

                // When the job receipt is absent, recovery puts the old folder back.
                if let Err(e) = db::commit_instance_import(
                    &conn,
                    crate::GAME_ID,
                    &row,
                    &import_record,
                    &file_inventory,
                    // The job's own id is its receipt: recovery finishes the job if, and only
                    // if, this transaction committed.
                    Some(&job_id),
                ) {
                    // Nothing was written: put the old instance back, then remove failed staging.
                    let _ = std::fs::rename(&final_dir, &staging);
                    if quarantine.exists() {
                        let _ = std::fs::rename(quarantine, &final_dir);
                        remove_import_owner_marker(&final_dir);
                    }
                    let _ = rollback_staging();
                    return Err(LauncherError::Generic {
                        code: "ERR_LOCAL_STATE_FAILED".into(),
                        message: format!("Failed to commit the updated instance: {e}"),
                    });
                }

                // ── Clean up quarantine, then retire the job ─────────────
                // Only once the old instance is gone: a job retired with its quarantine still there
                // would leave the old copy behind for good, and one that keeps its row without its
                // receipt would be read as never committed. A failed removal keeps both for the
                // next start, which finishes the committed job.
                match std::fs::remove_dir_all(quarantine) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => eprintln!(
                        "[launcher-import] the old copy of {dest_id} stays at {} for the next start: \
                         {error}",
                        quarantine.display()
                    ),
                    _ => {
                        if let Err(error) = db::retire_instance_import_job(&conn, &job_id) {
                            eprintln!(
                                "[launcher-import] the finished job {job_id} stays for the next \
                                 start: {error}"
                            );
                        }
                    }
                }
                job_guard.disarm();

                // The update rewrote tracked content; a pre-launch snapshot
                // reuse must not outlive the update.
                let _ = agora_core::snapshot::mark_instance_mutated(&final_dir);

                drop(lock);

                // Non-fatal health check.
                let final_health =
                    health::health(&final_dir, &manifest, Some(&self.ctx.paths.registry_db()));
                if final_health.score == HealthScore::Red {
                    push_blocker_lines(&mut health_warnings, &final_health.blockers);
                }

                Ok(PerItemOutcome::Updated {
                    instance_id: dest_id.clone(),
                    warnings: health_warnings,
                })
            }
            ItemAction::Unchanged => unreachable!("unchanged imports are skipped before execution"),
        }
    }
}

/// Record that an imported instance's memory was copied from its source launcher.
///
/// The editor shows this as "Copied from <launcher>" so the number is not
/// presented as a choice made in Agora. Empty when no memory was copied.
fn copied_memory_preferences(item: &PerItemPlan, source_label: &str) -> serde_json::Value {
    match item.sanitized_settings.memory_mb {
        Some(memory_mb) if item.preserve_settings => serde_json::json!({
            "memory_copied": { "launcher": source_label, "mb": memory_mb }
        }),
        _ => serde_json::json!({}),
    }
}

/// Where one instance sits in the import run, for progress events.
#[derive(Debug, Clone, Copy)]
struct BatchProgress {
    /// 1-based position among the instances this run will copy.
    index: usize,
    /// How many instances this run will copy.
    count: usize,
    /// Bytes of earlier instances in this run that are already handled.
    bytes_before: u64,
    /// Bytes this whole run will copy.
    bytes_total: u64,
}

impl BatchProgress {
    /// Fraction of the run's bytes handled before this instance starts (0.0 to 1.0).
    fn fraction(&self) -> f64 {
        if self.bytes_total == 0 {
            return (self.index.saturating_sub(1)) as f64 / self.count.max(1) as f64;
        }
        self.bytes_before as f64 / self.bytes_total as f64
    }
}

fn check_cancelled(cancellation: &CancellationToken) -> LauncherResult<()> {
    if cancellation.is_cancelled() {
        Err(LauncherError::Generic {
            code: "ERR_OPERATION_CANCELLED".into(),
            message: "Launcher import was cancelled.".into(),
        })
    } else {
        Ok(())
    }
}

fn persist_import_job_state(ctx: &Ctx, job: &InstanceImportJob, state: &str) -> LauncherResult<()> {
    let connection = ctx.db().map_err(|error| LauncherError::Generic {
        code: "ERR_IMPORT_JOURNAL".into(),
        message: format!("Cannot open import journal: {error}"),
    })?;
    let mut updated = job.clone();
    updated.state = state.to_string();
    updated.updated_at = chrono::Utc::now().to_rfc3339();
    agora_core::db::upsert_instance_import_job(&connection, &updated).map_err(|error| {
        LauncherError::Generic {
            code: "ERR_IMPORT_JOURNAL".into(),
            message: format!("Cannot update import journal: {error}"),
        }
    })
}

/// Ownership marker written into every directory an import creates before any content is put in
/// it: the staging folder (which becomes the final directory) and the quarantine folder. Recovery
/// deletes or moves a directory only when this marker names its job; a directory without it may
/// belong to a generic game instance or a different import and is kept and reported.
const IMPORT_OWNER_MARKER: &str = ".agora-import-owner.json";

#[derive(Debug, Serialize, Deserialize)]
struct ImportOwnerMarker {
    job_id: String,
}

fn write_import_owner_marker(dir: &Path, job_id: &str) -> LauncherResult<()> {
    let bytes = serde_json::to_vec(&ImportOwnerMarker {
        job_id: job_id.to_string(),
    })
    .map_err(|error| LauncherError::Generic {
        code: "ERR_IMPORT_JOURNAL".into(),
        message: error.to_string(),
    })?;
    std::fs::write(dir.join(IMPORT_OWNER_MARKER), bytes).map_err(|error| LauncherError::Generic {
        code: "ERR_IMPORT_JOURNAL".into(),
        message: format!("Cannot write the import ownership marker: {error}"),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnedDir {
    path: PathBuf,
    identity: PathIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlainDirState {
    Absent,
    Present,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QuarantineState {
    Absent,
    Present(OwnedDir),
}

/// Confirm `base` and every folder component down to `dir` are plain directories (never a link,
/// junction, or non-directory), without following links. Returns `Absent` only when `dir` (or a
/// missing intermediate directory below `base`) is `NotFound`; any link, non-directory, or
/// metadata error is `Err`.
fn plain_dir_below_with(
    base: &Path,
    dir: &Path,
    metadata: &dyn Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<PlainDirState, String> {
    let mut chain = Vec::new();
    let mut cursor = Some(dir);
    while let Some(path) = cursor {
        if path == base {
            break;
        }
        chain.push(path);
        cursor = path.parent();
    }
    if cursor != Some(base) || chain.is_empty() {
        return Err(format!(
            "{} is not strictly inside {}",
            dir.display(),
            base.display()
        ));
    }
    chain.reverse();

    match metadata(base) {
        Ok(meta) if meta.is_dir() && !agora_game_api::is_a_reparse_point(&meta) => {}
        Ok(_) => {
            return Err(format!(
                "{} is not a plain folder (a link or a file)",
                base.display()
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PlainDirState::Absent)
        }
        Err(error) => return Err(format!("cannot examine {}: {error}", base.display())),
    }

    for (index, part) in chain.iter().enumerate() {
        let is_last = index + 1 == chain.len();
        match metadata(part) {
            Ok(meta) if meta.is_dir() && !agora_game_api::is_a_reparse_point(&meta) => {}
            Ok(_) => {
                return Err(format!(
                    "{} is not a plain folder (a link or a file)",
                    part.display()
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let _ = is_last;
                return Ok(PlainDirState::Absent);
            }
            Err(error) => return Err(format!("cannot examine {}: {error}", part.display())),
        }
    }
    Ok(PlainDirState::Present)
}

fn read_import_owner_marker(
    dir: &Path,
    metadata: &dyn Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<Option<String>, String> {
    let marker_path = dir.join(IMPORT_OWNER_MARKER);
    match metadata(&marker_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot examine {}: {error}", marker_path.display())),
        Ok(meta) if !meta.is_file() || agora_game_api::is_a_reparse_point(&meta) => {
            return Err(format!(
                "{} is not a plain marker file",
                marker_path.display()
            ))
        }
        Ok(_) => {}
    }
    let text = std::fs::read_to_string(&marker_path)
        .map_err(|error| format!("cannot read {}: {error}", marker_path.display()))?;
    let marker: ImportOwnerMarker = serde_json::from_str(&text)
        .map_err(|error| format!("cannot parse {}: {error}", marker_path.display()))?;
    Ok(Some(marker.job_id))
}

fn verify_owned_dir_with(
    base: &Path,
    dir: &Path,
    job_id: &str,
    metadata: &dyn Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<Option<OwnedDir>, String> {
    match plain_dir_below_with(base, dir, metadata)? {
        PlainDirState::Absent => return Ok(None),
        PlainDirState::Present => {}
    }
    match read_import_owner_marker(dir, metadata)? {
        Some(owner) if owner == job_id => {}
        Some(_) | None => {
            return Err(format!("{} is not marked as this job's", dir.display()));
        }
    }
    match path_identity(dir) {
        Ok(Some(identity)) => Ok(Some(OwnedDir {
            path: dir.to_path_buf(),
            identity,
        })),
        Ok(None) => Ok(None),
        Err(error) => Err(format!(
            "cannot verify the identity of {}: {error}",
            dir.display()
        )),
    }
}

fn remove_import_owner_marker(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(IMPORT_OWNER_MARKER));
}

fn remove_plain_dir_children(dir: &Path, skip_marker: bool) -> Result<(), String> {
    let failed = |path: &Path, error: std::io::Error| format!("{}: {error}", path.display());
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(failed(dir, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| failed(dir, error))?;
        if skip_marker && entry.file_name() == IMPORT_OWNER_MARKER {
            continue;
        }
        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(failed(&path, error)),
        };
        if agora_game_api::is_a_reparse_point(&meta) {
            return Err(format!(
                "{} is a link, so cleanup left it alone",
                path.display()
            ));
        }
        if meta.is_dir() {
            remove_plain_dir_children(&path, false)?;
            match std::fs::remove_dir(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(failed(&path, error)),
            }
        } else {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(failed(&path, error)),
            }
        }
    }
    Ok(())
}

/// Remove a folder this job owns, verifying its ancestors, ownership marker, and directory
/// identity before enumerating, and removing its ownership marker last: a removal that stops
/// part way leaves the marker, so the next start still knows the folder is the job's and finishes
/// it. A folder that is already gone is done. `Err` names the folder and why it is still there.
fn remove_owned_dir(base: &Path, owned: &OwnedDir, job_id: &str) -> Result<(), String> {
    let dir = &owned.path;
    match plain_dir_below_with(base, dir, &|path| std::fs::symlink_metadata(path))? {
        PlainDirState::Absent => return Ok(()),
        PlainDirState::Present => {}
    }
    match path_identity(dir) {
        Ok(None) => return Ok(()),
        Ok(Some(current)) if current == owned.identity => {}
        Ok(Some(_)) => {
            return Err(format!(
                "{} changed before cleanup (its directory identity no longer matches)",
                dir.display()
            ))
        }
        Err(error) => return Err(format!("{}: {error}", dir.display())),
    }
    match read_import_owner_marker(dir, &|path| std::fs::symlink_metadata(path))? {
        Some(owner) if owner == job_id => {}
        Some(_) | None => return Err(format!("{} is not marked as this job's", dir.display())),
    }
    remove_plain_dir_children(dir, true)?;
    let marker_path = dir.join(IMPORT_OWNER_MARKER);
    match std::fs::remove_file(&marker_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{}: {error}", marker_path.display())),
    }
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{}: {error}", dir.display())),
    }
}

/// Recover interrupted imports before normal app operations begin.
///
/// Two-process rule: a job whose instance lock another Agora process holds belongs to a live
/// import (the executing import takes `LockResource::Instance` before writing its journal), so it
/// is left alone — staging, quarantine and the job row untouched — and reported, never recovered
/// underneath the live operation. Ownership rule: a directory is only deleted or moved when its
/// marker names the job; anything else is kept and reported.
pub fn recover_interrupted_jobs(ctx: &Ctx) -> Vec<String> {
    let mut warnings = Vec::new();
    let Ok(connection) = ctx.db() else {
        return warnings;
    };
    let Ok(jobs) = db::list_instance_import_jobs(&connection) else {
        return warnings;
    };
    for job in &jobs {
        if let Some(line) = recover_one_job(ctx, &connection, job) {
            warnings.push(line);
        }
    }
    warnings
}

/// Recover one journal row. Split from the sweep so the read-under-lock contract can be tested
/// with a row that changes between the listing and the lock acquisition.
fn recover_one_job(
    ctx: &Ctx,
    connection: &rusqlite::Connection,
    listed: &InstanceImportJob,
) -> Option<String> {
    let paths = &ctx.paths;
    // Never wait on the lock at startup: a live import in another process may hold it.
    let lock = ctx.lock_with_timeout(
        HostLock::Instance(listed.instance_id.clone()),
        "import-recover",
        std::time::Duration::ZERO,
    );
    let guard = match lock {
        Ok(guard) => guard,
        Err(error) => {
            return Some(format!(
                "The interrupted import for {} was left alone: another Agora holds the \
                 instance's lock right now ({}). Nothing was changed.",
                listed.instance_id, error.message
            ));
        }
    };
    // The writer holds this lock for the whole operation, so once we have it the journal is
    // final. Re-read it under the lock: a second recovery process may have finished this row
    // while we waited, or the writer may have updated it just before it crashed. Acting on the
    // row we listed before the lock would touch folders that no longer belong to this job.
    let fresh = match db::list_instance_import_jobs(connection) {
        Ok(list) => list,
        Err(error) => {
            return Some(format!(
                "The interrupted import for {} was left alone: its journal could not be re-read \
                 under the lock ({error}). Nothing was changed.",
                listed.instance_id
            ));
        }
    };
    let Some(job) = fresh.into_iter().find(|row| row.job_id == listed.job_id) else {
        return None; // another recovery process already finished this row
    };
    let staging = PathBuf::from(&job.staging_path);
    let final_dir = PathBuf::from(&job.final_path);
    if !staging.starts_with(paths.staging_root()) || !final_dir.starts_with(paths.instances_root())
    {
        let _ = db::delete_instance_import_job(connection, &job.job_id);
        return Some(format!(
            "Ignored unsafe interrupted import paths for {}",
            job.instance_id
        ));
    }

    // Launch releases the instance lock once the game is running and relies on a durable runtime
    // lease instead. Check it before ANY rename or quarantine in this function: a live lease, or a
    // lease whose state cannot be read, means the folder may belong to a running game.
    if let Err(error) = ctx
        .instance_idle_holding(guard.as_ref(), &job.instance_id)
        .map_err(LauncherError::from)
    {
        return Some(format!(
            "The interrupted import for {} is in use; will retry next start ({}). Nothing was \
             changed.",
            job.instance_id, error
        ));
    }

    // Every directory this recovery deletes or moves must be a plain folder under the data root
    // carrying this job's marker. Absence of a marker, a link, or an unreadable path means
    // someone else may own the folder, so keep it and report rather than guess.
    let staging_owned = match verify_owned_dir_with(paths.root(), &staging, &job.job_id, &|path| {
        std::fs::symlink_metadata(path)
    }) {
        Ok(owned) => owned,
        Err(reason) => {
            return Some(format!(
                "The interrupted import for {} was left alone: {reason}. Nothing was changed.",
                job.instance_id
            ));
        }
    };

    // The job committed if, and only if, its receipt (its own id, written in the registration's
    // transaction) is there. The import record's fingerprint is not proof: two updates of one
    // source with the same settings share it, so a second update cut off between its renames
    // would be read as committed and both copies of the instance deleted. A failed lookup is
    // "could not tell", never "no receipt": stop without touching the journal.
    let import_committed = match db::receipt_recorded(connection, &job.job_id) {
        Ok(present) => present,
        Err(error) => {
            return Some(format!(
                "The interrupted import for {} was left alone: whether it was registered could not be read ({error}). Nothing was changed.",
                job.instance_id
            ));
        }
    };
    let instance_committed = match db::get_instance(connection, &job.instance_id) {
        Ok(row) => row.is_some(),
        Err(error) => {
            return Some(format!(
                "The interrupted import for {} was left alone: its instance record could not be \
                 read ({error}). Nothing was changed.",
                job.instance_id
            ));
        }
    };
    let committed = import_committed && instance_committed;

    let quarantine = match resolve_import_quarantine(paths, &job) {
        Ok(quarantine) => quarantine,
        Err(reason) => {
            return Some(format!(
                "The interrupted import for {} was left alone: {reason} Nothing was changed.",
                job.instance_id
            ));
        }
    };
    // A job an older build wrote has no receipt even when it committed, so its missing receipt
    // proves nothing. An update of it that still has both copies (the old one in quarantine, the
    // new one possibly in place) is undecided unless the import record rules the commit out: the
    // record carries the job's fingerprint only once the update committed.
    if !job.receipts && !committed && job.state.contains("update") {
        if let QuarantineState::Present(quarantine) = &quarantine {
            let ruled_out = match db::get_instance_import(connection, &job.instance_id) {
                Ok(Some(record)) => record.source_fingerprint != job.plan_fingerprint,
                Ok(None) => true,
                Err(_) => false,
            };
            if !ruled_out {
                return Some(format!(
                    "The interrupted update of {} was left alone: an older Agora started it and \
                     did not record whether it finished, and both copies are there, the earlier \
                     one at {} and the instance folder {}. Nothing was changed. Keep the one you \
                     want: delete {} to keep the instance folder as it is, or put that folder in \
                     place of the instance folder to go back. The next start then clears the \
                     record.",
                    job.instance_id,
                    quarantine.path.display(),
                    final_dir.display(),
                    quarantine.path.display()
                ));
            }
        }
    }
    let line = if committed {
        // The job (and its receipt) is retired below only when both folders are gone: one left
        // behind keeps the job, so the next start tries the cleanup again.
        let cleaned = match &staging_owned {
            Some(owned) => remove_owned_dir(paths.root(), owned, &job.job_id),
            None => Ok(()),
        }
        .and_then(|()| match &quarantine {
            QuarantineState::Present(owned) => remove_owned_dir(paths.root(), owned, &job.job_id),
            QuarantineState::Absent => Ok(()),
        });
        if let Err(left) = cleaned {
            return Some(format!(
                "Imported instance {} is in place, but cleaning up after it did not finish ({left}); \
                 the next start tries again.",
                job.instance_id
            ));
        }
        format!(
            "Finished cleanup for imported instance {} after an interrupted shutdown",
            job.instance_id
        )
    } else if job.state.contains("update") {
        let line = if let QuarantineState::Present(quarantine) = quarantine {
            // The instance guard is already held. Keep the returning tree in one of the two
            // locations a collector sees throughout its scan, including a rollback of this move.
            let _locations = match ctx.lock_with_timeout(
                HostLock::InstanceLocations,
                "import-recover",
                std::time::Duration::ZERO,
            ) {
                Ok(guard) => guard,
                Err(error) => {
                    return Some(format!(
                        "The interrupted import for {} was left alone: instance locations are busy ({}). Nothing was changed.",
                        job.instance_id, error.message
                    ));
                }
            };
            let final_owned = match verify_owned_dir_with(
                paths.root(),
                &final_dir,
                &job.job_id,
                &|path| std::fs::symlink_metadata(path),
            ) {
                Ok(owned) => owned,
                Err(reason) => {
                    return Some(format!(
                        "The interrupted import for {} was left alone: {reason}. Nothing was changed.",
                        job.instance_id
                    ));
                }
            };
            // Verify quarantine identity and plain ancestors before moving anything.
            if let Err(reason) = plain_dir_below_with(paths.root(), &quarantine.path, &|path| {
                std::fs::symlink_metadata(path)
            }) {
                return Some(format!(
                    "The interrupted import for {} was left alone: {reason}. Nothing was changed.",
                    job.instance_id
                ));
            }
            match path_identity(&quarantine.path) {
                Ok(Some(id)) if id == quarantine.identity => {}
                Ok(_) => {
                    return Some(format!(
                        "The interrupted import for {} was left alone: {} changed before recovery. Nothing was changed.",
                        job.instance_id,
                        quarantine.path.display()
                    ));
                }
                Err(error) => {
                    return Some(format!(
                        "The interrupted import for {} was left alone: cannot examine {} ({error}). Nothing was changed.",
                        job.instance_id,
                        quarantine.path.display()
                    ));
                }
            }
            // The promoted tree may have been launched after the writer crashed and the OS
            // released its lock, so the player may have made saves in it. Never delete it: move it
            // aside next to the instance, mark it as this job's, and say where it went.
            let mut promoted_aside: Option<PathBuf> = None;
            if let Some(owned_final) = &final_owned {
                match path_identity(&owned_final.path) {
                    Ok(Some(id)) if id == owned_final.identity => {}
                    Ok(_) => {
                        return Some(format!(
                            "The interrupted import for {} was left alone: {} changed before recovery. Nothing was changed.",
                            job.instance_id,
                            final_dir.display()
                        ));
                    }
                    Err(error) => {
                        return Some(format!(
                            "The interrupted import for {} was left alone: cannot examine {} ({error}). Nothing was changed.",
                            job.instance_id,
                            final_dir.display()
                        ));
                    }
                }
                let parent = match final_dir.parent() {
                    Some(parent) => parent.to_path_buf(),
                    None => paths.instances_root(),
                };
                let aside = parent.join(format!(
                    ".agora-quarantine-{}-{}",
                    job.instance_id,
                    Uuid::new_v4()
                ));
                match std::fs::symlink_metadata(&aside) {
                    Ok(_) => {
                        return Some(format!(
                            "The interrupted import for {} was left alone: could not find a free \
                             quarantine name next to {}. Nothing was changed.",
                            job.instance_id,
                            final_dir.display()
                        ))
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Some(format!(
                            "The interrupted import for {} was left alone: the quarantine name \
                             next to {} could not be checked ({error}). Nothing was changed.",
                            job.instance_id,
                            final_dir.display()
                        ))
                    }
                }
                if let Err(error) = std::fs::rename(&final_dir, &aside) {
                    return Some(format!(
                        "The interrupted import for {} was left alone: the promoted folder could \
                         not be moved aside ({error}). Nothing was changed.",
                        job.instance_id
                    ));
                }
                if let Err(error) = write_import_owner_marker(&aside, &job.job_id) {
                    let _ = std::fs::rename(&aside, &final_dir);
                    return Some(format!(
                        "The interrupted import for {} was left alone: the promoted folder could \
                         not be marked as this job's ({error}). It was put back.",
                        job.instance_id
                    ));
                }
                promoted_aside = Some(aside);
            }
            if std::fs::rename(&quarantine.path, &final_dir).is_err() {
                if let Some(aside) = &promoted_aside {
                    let _ = std::fs::rename(aside, &final_dir);
                }
                return Some(format!(
                    "Could not restore interrupted update for {} from {}; the promoted folder was \
                     put back. Nothing was deleted.",
                    job.instance_id,
                    quarantine.path.display()
                ));
            }
            remove_import_owner_marker(&final_dir);
            let aside_note = match &promoted_aside {
                Some(aside) => format!(
                    " The promoted folder, including anything saved since the crash, was kept at \
                     {}.",
                    aside.display()
                ),
                None => String::new(),
            };
            format!(
                "Rolled back interrupted update for {}.{}",
                job.instance_id, aside_note
            )
        } else {
            format!("Rolled back interrupted update for {}", job.instance_id)
        };
        // The job is retired only once its staging folder is gone: one left behind keeps the
        // job, so the next start removes it rather than leaving a folder no job explains.
        if let Some(owned) = &staging_owned {
            if let Err(left) = remove_owned_dir(paths.root(), owned, &job.job_id) {
                return Some(format!(
                    "{line}, but cleaning up after it did not finish ({left}); the next start tries \
                     again."
                ));
            }
        }
        line
    } else {
        // Only a positive "no such instance" permits deleting the final directory. A failed
        // lookup means we cannot tell whether a live or newly created instance now owns it.
        let instance_exists = match db::get_instance(connection, &job.instance_id) {
            Ok(row) => row.is_some(),
            Err(error) => {
                return Some(format!(
                    "The interrupted import for {} was left alone: its instance record could not \
                     be read ({error}). The final directory was not deleted.",
                    job.instance_id
                ));
            }
        };
        if !instance_exists {
            let final_owned = match verify_owned_dir_with(
                paths.root(),
                &final_dir,
                &job.job_id,
                &|path| std::fs::symlink_metadata(path),
            ) {
                Ok(owned) => owned,
                Err(reason) => {
                    return Some(format!(
                        "The interrupted import for {} was left alone: {reason}. Nothing was changed.",
                        job.instance_id
                    ));
                }
            };
            if let Some(owned) = &final_owned {
                if let Err(left) = remove_owned_dir(paths.root(), owned, &job.job_id) {
                    return Some(format!(
                        "The interrupted import for {} was rolled back, but its unfinished instance \
                         folder could not be removed ({left}); the next start tries again.",
                        job.instance_id
                    ));
                }
            }
        }
        if let Some(owned) = &staging_owned {
            if let Err(left) = remove_owned_dir(paths.root(), owned, &job.job_id) {
                return Some(format!(
                    "The interrupted import for {} was rolled back, but its staging folder could not \
                     be removed ({left}); the next start tries again.",
                    job.instance_id
                ));
            }
        }
        format!("Rolled back interrupted import for {}", job.instance_id)
    };
    if let Err(error) = db::retire_instance_import_job(connection, &job.job_id) {
        return Some(format!(
            "{line}. Its record stays for the next start: {error}"
        ));
    }
    Some(line)
}

/// Resolve the update quarantine a job's journal names. A fallback scan must match exactly one
/// directory *owned by this job*: the folder is `.agora-quarantine-<id>-<uuid>`, so the suffix
/// after this job's prefix has to be a UUID, and the folder must carry this job's marker. A plain
/// prefix match lets `foo` claim `foo-bar`'s backup, and more than one match is ambiguity.
fn resolve_import_quarantine(
    paths: &agora_core::app_paths::AppPaths,
    job: &InstanceImportJob,
) -> Result<QuarantineState, String> {
    resolve_import_quarantine_with(paths, job, &|path| std::fs::symlink_metadata(path))
}

fn resolve_import_quarantine_with(
    paths: &agora_core::app_paths::AppPaths,
    job: &InstanceImportJob,
    metadata: &dyn Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<QuarantineState, String> {
    if let Some(recorded) = &job.quarantine_path {
        let path = PathBuf::from(recorded);
        if !path.starts_with(paths.staging_root()) || path == paths.staging_root() {
            return Err(format!(
                "its journal names a quarantine outside the staging folder ({})",
                path.display()
            ));
        }
        return match verify_owned_dir_with(paths.root(), &path, &job.job_id, metadata)? {
            Some(owned) => Ok(QuarantineState::Present(owned)),
            None => Ok(QuarantineState::Absent),
        };
    }
    find_import_quarantine(paths, &job.instance_id, &job.job_id)
}

fn find_import_quarantine(
    paths: &agora_core::app_paths::AppPaths,
    instance_id: &str,
    job_id: &str,
) -> Result<QuarantineState, String> {
    let staging_root = paths.staging_root();
    let meta_fn = |path: &Path| std::fs::symlink_metadata(path);
    match plain_dir_below_with(paths.root(), &staging_root, &meta_fn)? {
        PlainDirState::Absent => return Ok(QuarantineState::Absent),
        PlainDirState::Present => {}
    }
    let prefix = format!(".agora-quarantine-{instance_id}-");
    let read = match std::fs::read_dir(&staging_root) {
        Ok(read) => read,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(QuarantineState::Absent)
        }
        Err(error) => return Err(format!("the staging folder could not be read ({error})")),
    };
    let mut named = Vec::new();
    for entry in read {
        let entry =
            entry.map_err(|error| format!("the staging folder could not be read ({error})"))?;
        let path = entry.path();
        let matches = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(&prefix))
            .is_some_and(|suffix| Uuid::parse_str(suffix).is_ok());
        if matches {
            named.push(path);
        }
    }
    let format_paths = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut owned = Vec::new();
    for path in &named {
        match plain_dir_below_with(paths.root(), path, &meta_fn)? {
            PlainDirState::Absent => continue,
            PlainDirState::Present => {}
        }
        match read_import_owner_marker(path, &meta_fn)? {
            Some(owner) if owner == job_id => {
                if let Some(identity) = path_identity(path).map_err(|error| {
                    format!("cannot verify the identity of {}: {error}", path.display())
                })? {
                    owned.push(OwnedDir {
                        path: path.clone(),
                        identity,
                    });
                }
            }
            Some(_) | None => {}
        }
    }
    match owned.len() {
        0 if named.is_empty() => Ok(QuarantineState::Absent),
        0 => Err(format!(
            "quarantine folders exist for instance {instance_id} but none is marked as this \
             job's ({}); none was touched",
            format_paths(&named)
        )),
        1 => Ok(QuarantineState::Present(owned.swap_remove(0))),
        _ => {
            let paths: Vec<PathBuf> = owned.into_iter().map(|dir| dir.path).collect();
            Err(format!(
                "more than one quarantine folder is marked as this job's for instance \
                 {instance_id} ({}); none was touched",
                format_paths(&paths)
            ))
        }
    }
}

/// Verify that source files are still present and have not changed in size
/// since the copy was made (basic stability check).
fn verify_source_stable(
    source_root: &Path,
    inventory: &[InstanceImportFileRecord],
) -> Result<(), String> {
    for file in inventory {
        let src_path = source_root.join(&file.relative_path);
        let meta = match std::fs::metadata(&src_path) {
            Ok(m) => m,
            Err(_) => {
                return Err(format!(
                    "Source file vanished during copy: {}",
                    file.relative_path
                ))
            }
        };
        if meta.len() != file.size {
            return Err(format!(
                "Source file size changed during copy: {} (was {}, now {})",
                file.relative_path,
                file.size,
                meta.len()
            ));
        }
    }
    Ok(())
}

fn ensure_source_stable(
    source_root: &Path,
    copied_inventory: &[InstanceImportFileRecord],
) -> LauncherResult<()> {
    let source_inventory = hash_payload(source_root).map_err(|message| LauncherError::Generic {
        code: "ERR_IMPORT_SOURCE_CHANGED".into(),
        message,
    })?;
    if !inventories_equal(&source_inventory, copied_inventory)
        || verify_source_stable(source_root, copied_inventory).is_err()
    {
        return Err(LauncherError::Generic {
            code: "ERR_IMPORT_SOURCE_CHANGED".into(),
            message: "Source files changed while Agora was preparing the import.".into(),
        });
    }
    Ok(())
}

/// Recursively copy a directory (simple non-hashing copy, used for
/// `.agora_snapshots` preservation during updates).
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.is_dir() {
        return Err(format!("Not a directory: {}", src.display()));
    }
    std::fs::create_dir_all(dst).map_err(|e| format!("Cannot create {dst:?}: {e}"))?;
    for entry in
        std::fs::read_dir(src).map_err(|e| format!("Cannot read {}: {e}", src.display()))?
    {
        let entry = entry.map_err(|e| format!("Entry error: {e}"))?;
        let ft = entry.file_type().map_err(|e| format!("FT error: {e}"))?;
        let fname = entry.file_name();
        let src_child = entry.path();
        let dst_child = dst.join(&fname);

        if unsafe_filesystem_entry(&entry.path()) {
            continue;
        }
        if ft.is_dir() {
            copy_dir_recursive(&src_child, &dst_child)?;
        } else if ft.is_file() {
            std::fs::copy(&src_child, &dst_child)
                .map_err(|e| format!("Cannot copy {}: {e}", src_child.display()))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helper: LauncherKind serialization for DB storage
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Add one "Needs fixing" line per distinct blocker message. The pre-install
/// and post-install scans report the same problems, and a result list that
/// shows each twice reads as twice as many problems.
fn push_blocker_lines(lines: &mut Vec<String>, blockers: &[health::Blocker]) {
    for blocker in blockers {
        let line = format!("Needs fixing: {}", blocker.message);
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::db::{init_local_state_db, instance_id_exists, local_state_connection};

    #[test]
    fn blocker_lines_are_deduplicated_across_scans() {
        let blocker = |msg: &str| health::Blocker {
            kind: health::BlockerKind::MissingRequiredDependency,
            mod_id: None,
            filename: None,
            message: msg.into(),
            suggested_action: None,
            loader_compatibility: None,
            missing_file: None,
        };
        let mut lines = Vec::new();
        push_blocker_lines(
            &mut lines,
            &[
                blocker("A needs B, which isn't installed."),
                blocker("C needs D, which isn't installed."),
            ],
        );
        push_blocker_lines(&mut lines, &[blocker("A needs B, which isn't installed.")]);
        assert_eq!(lines.len(), 2, "{lines:?}");
    }

    use super::*;
    use crate::launcher_import::{ContentInventory, LaunchStrategy};
    use agora_core::{content_store, process_identity, snapshot};

    /// A fresh temp directory for one test. The random component matters:
    /// `%TEMP%` is shared, and a name built from the process id and a
    /// process-local counter collides with a leftover directory once Windows
    /// reuses that pid, which made these tests fail beside their neighbours.
    fn test_tmp(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "agora-launcher-import-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ))
    }

    fn test_ctx() -> Ctx {
        let tmp = test_tmp("ctx");
        let _ = std::fs::create_dir_all(&tmp);
        let ctx = crate::testing_context(tmp);
        let _ = init_local_state_db(&ctx.paths.local_state_db());
        ctx
    }

    /// Mirror the ownership marker production writes into a directory before it puts content in.
    fn mark_owner(dir: &Path, job_id: &str) {
        std::fs::write(
            dir.join(".agora-import-owner.json"),
            serde_json::json!({ "job_id": job_id }).to_string(),
        )
        .unwrap();
    }

    // --------------------------------------------------------------
    // copy_payload tests
    // --------------------------------------------------------------

    #[test]
    fn test_copy_payload_basic() {
        let src = test_tmp("copy-src");
        let dst = test_tmp("copy-dst");
        std::fs::create_dir_all(src.join("mods")).unwrap();
        std::fs::write(src.join("mods").join("test.jar"), b"hello").unwrap();
        std::fs::create_dir_all(src.join("config")).unwrap();
        std::fs::write(src.join("config").join("options.txt"), b"opt").unwrap();

        let _inv = copy_payload(&src, &dst).unwrap();
        assert_eq!(_inv.len(), 2);

        assert!(dst.join("mods").join("test.jar").exists());
        assert!(dst.join("config").join("options.txt").exists());
    }

    #[test]
    fn test_copy_payload_excludes_control_files() {
        let src = test_tmp("copy-excl");
        let dst = test_tmp("copy-excl-dst");
        std::fs::create_dir_all(src.clone()).unwrap();
        std::fs::create_dir_all(src.join("mods")).unwrap();
        std::fs::write(src.join("mods").join("real-mod.jar"), b"mod").unwrap();
        std::fs::write(src.join("minecraftinstance.json"), b"{}").unwrap();
        std::fs::write(src.join("profile.json"), b"{}").unwrap();
        std::fs::write(src.join("instance_manifest.json"), b"{}").unwrap();
        std::fs::write(src.join(".curseclient"), b"nope").unwrap();

        let inv = copy_payload(&src, &dst).unwrap();
        // Only real-mod.jar should be in inventory.
        assert_eq!(inv.len(), 1);
        assert!(!dst.join("minecraftinstance.json").exists());
        assert!(!dst.join("profile.json").exists());
    }

    #[test]
    fn test_copy_payload_skips_symlinks() {
        let src = test_tmp("copy-sym");
        let dst = test_tmp("copy-sym-dst");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("real.txt"), b"real").unwrap();
        // Create a symlink if supported; otherwise skip this test.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/nonexistent", src.join("link")).unwrap();
        }
        #[cfg(windows)]
        {
            // Try to create a symlink (may fail on some Windows configs).
            let _ = std::os::windows::fs::symlink_file("/nonexistent", src.join("link"));
        }

        let _inv = copy_payload(&src, &dst).unwrap();
        // Only real.txt should be present; symlinks are skipped.
        assert!(dst.join("real.txt").exists());
    }

    #[test]
    fn test_copy_payload_includes_disabled_jars() {
        let src = test_tmp("copy-disabled");
        let dst = test_tmp("copy-disabled-dst");
        std::fs::create_dir_all(src.join("mods")).unwrap();
        std::fs::write(
            src.join("mods").join("disabled-mod.jar.disabled"),
            b"disabled",
        )
        .unwrap();

        let inv = copy_payload(&src, &dst).unwrap();
        assert_eq!(inv.len(), 1);
        assert!(dst.join("mods").join("disabled-mod.jar.disabled").exists());
    }

    // --------------------------------------------------------------
    // plan_fingerprint tests
    // --------------------------------------------------------------

    #[test]
    fn test_plan_fingerprint_is_stable() {
        let fp1 = plan_fingerprint("key1", LauncherKind::Prism, "dest1", &ItemAction::New, true);
        let fp2 = plan_fingerprint("key1", LauncherKind::Prism, "dest1", &ItemAction::New, true);
        assert_eq!(fp1, fp2);
    }

    #[test]
    fn test_plan_fingerprint_differs_on_action() {
        let fp_new = plan_fingerprint("k", LauncherKind::Prism, "d", &ItemAction::New, true);
        let fp_upd = plan_fingerprint("k", LauncherKind::Prism, "d", &ItemAction::Update, true);
        assert_ne!(fp_new, fp_upd);
    }

    #[test]
    fn test_batch_fingerprint_is_stable() {
        let fp = batch_fingerprint(&["a".into(), "b".into()]);
        let fp2 = batch_fingerprint(&["a".into(), "b".into()]);
        assert_eq!(fp, fp2);
    }

    // --------------------------------------------------------------
    // resolve_destination_id tests
    // --------------------------------------------------------------

    fn make_candidate(name: &str) -> ImportCandidate {
        let root = PathBuf::from("/tmp");
        ImportCandidate {
            source_key: name.to_string(),
            launcher: LauncherKind::Prism,
            launcher_installation_key: "test".to_string(),
            display_name: name.to_string(),
            icon_path: None,
            payload_root: root.clone(),
            inventory: ContentInventory {
                payload_root: root,
                total_files: 0,
                total_bytes: 0,
                has_mods: false,
                has_resourcepacks: false,
                has_shaderpacks: false,
                has_datapacks: false,
                has_saves: false,
                mod_count: None,
                resourcepack_count: None,
                shaderpack_count: None,
                world_count: None,
            },
            loader_tuple: None,
            last_played: None,
            launch_strategy: LaunchStrategy::Normal,
            settings_preview: LaunchSettingsPreview {
                memory_mb: None,
                java_path: None,
                jvm_args: Vec::new(),
            },
            status: CandidateStatus::Ready,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn test_resolve_destination_id_unique() {
        let c = make_candidate("My Instance");
        let id = resolve_destination_id(&c, None, |_| false);
        assert_eq!(id, "my-instance");
    }

    #[test]
    fn test_resolve_destination_id_collision() {
        let c = make_candidate("My Instance");
        let id = resolve_destination_id(&c, None, |id| id == "my-instance");
        assert_eq!(id, "my-instance-1");
    }

    #[test]
    fn test_resolve_destination_id_custom_name() {
        let c = make_candidate("Original");
        let id = resolve_destination_id(&c, Some("Custom"), |_| false);
        assert_eq!(id, "custom");
    }

    #[test]
    fn a_skyrim_instance_owns_its_id_for_a_minecraft_import() {
        // The planner asked `list_instances`, which lists Minecraft instances only, so an id a
        // Skyrim instance owns read as free: the import was planned onto it and the write then
        // refused it. The other game's folder need not exist for its id to be taken.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("local_state.db");
        init_local_state_db(&path).unwrap();
        let conn = local_state_connection(&path).unwrap();
        conn.execute(
            "INSERT INTO instances (instance_id, game, name, created_at)
             VALUES ('riften', 'skyrim-se', 'Riften', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();

        let candidate = make_candidate("Riften");
        let id = resolve_destination_id(&candidate, Some("Riften"), |id| {
            instance_id_exists(&conn, id).unwrap_or(true)
        });
        assert_eq!(
            id, "riften-1",
            "an id another game owns is not free for a Minecraft import"
        );
    }

    // --------------------------------------------------------------
    // is_baseline_unchanged tests
    // --------------------------------------------------------------

    #[test]
    fn test_baseline_matching() {
        let current = vec![
            InstanceImportFileRecord {
                relative_path: "mods/a.jar".into(),
                sha256: "abc".into(),
                size: 100,
                source_modified_ns: None,
            },
            InstanceImportFileRecord {
                relative_path: "logs/latest.log".into(),
                sha256: "log".into(),
                size: 50,
                source_modified_ns: None,
            },
        ];
        let baseline = vec![InstanceImportFileRecord {
            relative_path: "mods/a.jar".into(),
            sha256: "abc".into(),
            size: 100,
            source_modified_ns: None,
        }];
        // logs/ should be ignored, so a.jar matches -> unchanged.
        assert!(is_baseline_unchanged(&current, &baseline));
    }

    #[test]
    fn test_baseline_mismatch() {
        let current = vec![InstanceImportFileRecord {
            relative_path: "mods/a.jar".into(),
            sha256: "abc".into(),
            size: 100,
            source_modified_ns: None,
        }];
        let baseline = vec![InstanceImportFileRecord {
            relative_path: "mods/a.jar".into(),
            sha256: "def".into(),
            size: 100,
            source_modified_ns: None,
        }];
        assert!(!is_baseline_unchanged(&current, &baseline));
    }

    #[test]
    fn test_baseline_new_file() {
        let current = vec![
            InstanceImportFileRecord {
                relative_path: "mods/a.jar".into(),
                sha256: "abc".into(),
                size: 100,
                source_modified_ns: None,
            },
            InstanceImportFileRecord {
                relative_path: "mods/b.jar".into(),
                sha256: "def".into(),
                size: 200,
                source_modified_ns: None,
            },
        ];
        let baseline = vec![InstanceImportFileRecord {
            relative_path: "mods/a.jar".into(),
            sha256: "abc".into(),
            size: 100,
            source_modified_ns: None,
        }];
        // b.jar is new -> not unchanged.
        assert!(!is_baseline_unchanged(&current, &baseline));
    }

    // --------------------------------------------------------------
    // copy_file_with_hash tests
    // --------------------------------------------------------------

    #[test]
    fn test_copy_file_with_hash_matches() {
        let dir = test_tmp("hash-copy");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("test.bin");
        let dst = dir.join("out.bin");
        let data = b"some test data for hashing";
        std::fs::write(&src, data).unwrap();

        let hash = copy_file_with_hash(&src, &dst).unwrap();
        assert_eq!(hash, sha256_hex(data));
        assert!(dst.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), data);
    }

    // --------------------------------------------------------------
    // sanitize_settings tests
    // --------------------------------------------------------------

    fn make_candidate_with_settings(
        memory_mb: Option<i64>,
        java_path: Option<&str>,
        jvm_args: Vec<&str>,
    ) -> ImportCandidate {
        let mut c = make_candidate("settings-test");
        c.settings_preview = LaunchSettingsPreview {
            memory_mb,
            java_path: java_path.map(|s| s.to_string()),
            jvm_args: jvm_args.into_iter().map(|s| s.to_string()).collect(),
        };
        c
    }

    #[test]
    fn test_sanitize_settings_preserve_memory() {
        let c = make_candidate_with_settings(Some(8192), None, vec![]);
        let s = sanitize_settings(&c, true);
        assert_eq!(s.memory_mb, Some(8192));
    }

    #[test]
    fn test_sanitize_settings_keeps_a_low_source_value_instead_of_clamping_it() {
        // The user chose 512 MB in another launcher; it is theirs until they change it.
        let c = make_candidate_with_settings(Some(512), None, vec![]);
        let s = sanitize_settings(&c, true);
        assert_eq!(s.memory_mb, Some(512));
    }

    #[test]
    fn test_sanitize_settings_drops_an_impossible_source_value_for_the_default() {
        for value in [0, -1, i64::MAX] {
            let c = make_candidate_with_settings(Some(value), None, vec![]);
            let s = sanitize_settings(&c, true);
            assert_eq!(s.memory_mb, None, "{value}");
        }
    }

    #[test]
    fn test_sanitize_settings_rejects_launcher_java_path() {
        let c = make_candidate_with_settings(
            None,
            Some("C:\\PrismLauncher\\runtime\\java17\\bin\\javaw.exe"),
            vec![],
        );
        let s = sanitize_settings(&c, true);
        assert!(s.java_path.is_none());
    }

    #[test]
    fn test_sanitize_settings_keep_system_java() {
        let c = make_candidate_with_settings(
            None,
            Some("C:\\Program Files\\Java\\jdk-17\\bin\\javaw.exe"),
            vec![],
        );
        let s = sanitize_settings(&c, true);
        assert!(s.java_path.is_some());
    }

    #[test]
    fn test_sanitize_settings_discarded_when_not_preserved() {
        let c = make_candidate_with_settings(Some(4096), Some("/usr/bin/java"), vec![]);
        let s = sanitize_settings(&c, false);
        assert!(s.memory_mb.is_none());
        assert!(s.java_path.is_none());
    }

    #[test]
    fn test_sanitize_settings_allows_jvm_args() {
        let c = make_candidate_with_settings(None, None, vec!["-XX:+UseG1GC", "-Dfoo=bar"]);
        let s = sanitize_settings(&c, true);
        assert!(s.jvm_args.contains(&"-XX:+UseG1GC".to_string()));
        assert!(s.jvm_args.contains(&"-Dfoo=bar".to_string()));
    }

    #[test]
    fn test_sanitize_settings_drops_jvm_args_that_run_commands_or_load_code() {
        let refused = [
            "-XX:OnError=touch /tmp/pwned",
            "-XX:OnOutOfMemoryError=touch /tmp/pwned",
            "@args.txt",
            "-Xbootclasspath:/tmp/evil.jar",
            "-Xbootclasspath/a:/tmp/evil.jar",
            "-Xbootclasspath/p:/tmp/evil.jar",
            "-Djava.system.class.loader=evil.Loader",
            "-javaagent:/tmp/evil.jar",
            "-agentlib:jdwp=transport=dt_socket,server=y",
            "-agentpath:/tmp/evil.so",
            "-Xrunjdwp:transport=dt_socket",
        ];
        let mut args = vec!["-XX:+UseG1GC"];
        args.extend(refused);
        let c = make_candidate_with_settings(None, None, args);
        let s = sanitize_settings(&c, true);
        assert!(
            s.jvm_args == vec!["-XX:+UseG1GC".to_string()],
            "only the safe argument may remain: {:?}",
            s.jvm_args
        );
    }

    // --------------------------------------------------------------
    // verify_source_stable tests
    // --------------------------------------------------------------

    #[test]
    fn test_verify_source_stable_ok() {
        let dir = test_tmp("verify-ok");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"data").unwrap();
        let inv = vec![InstanceImportFileRecord {
            relative_path: "a.txt".into(),
            sha256: "".into(),
            size: 4,
            source_modified_ns: None,
        }];
        assert!(verify_source_stable(&dir, &inv).is_ok());
    }

    #[test]
    fn test_verify_source_stable_size_changed() {
        let dir = test_tmp("verify-fail");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"data").unwrap();
        let inv = vec![InstanceImportFileRecord {
            relative_path: "a.txt".into(),
            sha256: "".into(),
            size: 999,
            source_modified_ns: None,
        }];
        assert!(verify_source_stable(&dir, &inv).is_err());
    }

    #[test]
    fn test_verify_source_stable_vanished() {
        let dir = test_tmp("verify-vanish");
        std::fs::create_dir_all(&dir).unwrap();
        // Don't create the file.
        let inv = vec![InstanceImportFileRecord {
            relative_path: "ghost.txt".into(),
            sha256: "".into(),
            size: 10,
            source_modified_ns: None,
        }];
        assert!(verify_source_stable(&dir, &inv).is_err());
    }

    // --------------------------------------------------------------
    // Full service integration tests (temp fixtures)
    // --------------------------------------------------------------

    #[test]
    fn test_discover_returns_empty_when_no_launcher() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx);
        let discovery = svc.discover(Some(PathBuf::from("C:\\nonexistent_agora_test_path_xyz")));
        assert!(discovery.prism.launcher.is_none());
        assert!(discovery.curseforge.launcher.is_none());
        assert!(discovery.modrinth.launcher.is_none());
        assert!(discovery.ready_candidates().is_empty());
        assert!(discovery.all_candidates().is_empty());
    }

    #[test]
    fn test_discover_with_prism_fixture() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx);

        let root = test_tmp("prism-disc");
        let pd = root.join("PrismLauncher");
        std::fs::create_dir_all(&pd).unwrap();
        std::fs::write(
            pd.join("prismlauncher.cfg"),
            "[General]\nInstanceDir=instances\n",
        )
        .unwrap();
        let inst_dir = pd.join("instances");
        std::fs::create_dir_all(&inst_dir).unwrap();
        std::fs::create_dir_all(inst_dir.join("TestInst").join("minecraft").join("mods")).unwrap();
        std::fs::write(
            inst_dir.join("TestInst").join("instance.cfg"),
            "[Minecraft]\nname=Test Instance\n",
        )
        .unwrap();
        std::fs::write(
            inst_dir.join("TestInst").join("mmc-pack.json"),
            r#"{"components":[{"uid":"net.minecraft","version":"1.21"},{"uid":"net.fabricmc.fabric-loader","version":"0.16.0"}]}"#,
        )
        .unwrap();
        std::fs::write(
            inst_dir
                .join("TestInst")
                .join("minecraft")
                .join("mods")
                .join("mod.jar"),
            b"mod content",
        )
        .unwrap();

        let discovery = svc.discover(Some(pd));
        assert!(discovery.prism.launcher.is_some());
        assert!(!discovery.prism.candidates.is_empty());
        let candidates = discovery.ready_candidates();
        assert!(!candidates.is_empty());
        assert_eq!(candidates[0].display_name, "Test Instance");
    }

    #[tokio::test]
    async fn test_plan_with_valid_selection() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx.clone());

        let root = test_tmp("plan-test");
        let pd = root.join("PrismLauncher");
        std::fs::create_dir_all(&pd).unwrap();
        std::fs::write(
            pd.join("prismlauncher.cfg"),
            "[General]\nInstanceDir=instances\n",
        )
        .unwrap();
        let inst_dir = pd.join("instances");
        std::fs::create_dir_all(&inst_dir).unwrap();
        std::fs::create_dir_all(inst_dir.join("PlanInst").join("minecraft").join("mods")).unwrap();
        std::fs::write(
            inst_dir.join("PlanInst").join("instance.cfg"),
            "[Minecraft]\nname=Plan Instance\n",
        )
        .unwrap();
        std::fs::write(
            inst_dir.join("PlanInst").join("mmc-pack.json"),
            r#"{"components":[{"uid":"net.minecraft","version":"1.21"},{"uid":"net.fabricmc.fabric-loader","version":"0.16.0"}]}"#,
        )
        .unwrap();
        std::fs::write(
            inst_dir
                .join("PlanInst")
                .join("minecraft")
                .join("mods")
                .join("a.jar"),
            b"mod content",
        )
        .unwrap();

        let discovery = svc.discover(Some(pd));
        let prism_candidates = discovery.prism.candidates;
        assert!(!prism_candidates.is_empty());
        let c = &prism_candidates[0];

        let sel = ImportSelection {
            source_key: c.source_key.clone(),
            launcher_kind: c.launcher,
            installation_key: discovery
                .prism
                .launcher
                .as_ref()
                .unwrap()
                .installation_key
                .clone(),
            destination_name: None,
            preserve_settings: true,
        };

        let plan = svc.plan(vec![sel]).unwrap();
        assert_eq!(plan.items.len(), 1);
        let item = &plan.items[0];
        assert_eq!(item.destination_name, "Plan Instance");
        assert!(!item.fingerprint.is_empty());
        assert!(!plan.batch_fingerprint.is_empty());
    }

    #[tokio::test]
    async fn test_plan_gives_a_repeated_display_name_a_numbered_suffix() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx.clone());

        let root = test_tmp("plan-dup-name");
        let pd = root.join("PrismLauncher");
        std::fs::create_dir_all(&pd).unwrap();
        std::fs::write(
            pd.join("prismlauncher.cfg"),
            "[General]
InstanceDir=instances
",
        )
        .unwrap();
        let inst_dir = pd.join("instances");
        let mc = inst_dir.join("DupInst").join("minecraft");
        std::fs::create_dir_all(mc.join("mods")).unwrap();
        std::fs::write(
            inst_dir.join("DupInst").join("instance.cfg"),
            "[Minecraft]
name=Dup Instance
",
        )
        .unwrap();
        std::fs::write(
            inst_dir.join("DupInst").join("mmc-pack.json"),
            r#"{"components":[{"uid":"net.minecraft","version":"1.21"},{"uid":"net.fabricmc.fabric-loader","version":"0.16.0"}]}"#,
        )
        .unwrap();
        std::fs::write(mc.join("mods").join("a.jar"), b"mod content").unwrap();

        let discovery = svc.discover(Some(pd));
        let candidate = &discovery.prism.candidates[0];
        let selection = ImportSelection {
            source_key: candidate.source_key.clone(),
            launcher_kind: candidate.launcher,
            installation_key: discovery
                .prism
                .launcher
                .as_ref()
                .unwrap()
                .installation_key
                .clone(),
            destination_name: None,
            preserve_settings: true,
        };

        let plan = svc
            .plan(vec![selection.clone(), selection.clone()])
            .unwrap();
        assert_eq!(plan.items[0].destination_name, "Dup Instance");
        assert_eq!(plan.items[1].destination_name, "Dup Instance (2)");
        assert_ne!(plan.items[0].destination_id, plan.items[1].destination_id);
    }

    #[tokio::test]
    async fn test_plan_rejects_unsupported_candidate() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx);

        let root = test_tmp("plan-reject");
        let pd = root.join("PrismLauncher");
        std::fs::create_dir_all(&pd).unwrap();
        std::fs::write(
            pd.join("prismlauncher.cfg"),
            "[General]\nInstanceDir=instances\n",
        )
        .unwrap();
        let inst_dir = pd.join("instances");
        std::fs::create_dir_all(&inst_dir).unwrap();
        std::fs::create_dir_all(inst_dir.join("BrokenInst")).unwrap();
        std::fs::write(
            inst_dir.join("BrokenInst").join("instance.cfg"),
            "[Minecraft]\nname=Broken\n",
        )
        .unwrap();
        std::fs::write(
            inst_dir.join("BrokenInst").join("mmc-pack.json"),
            r#"{"components":[{"uid":"net.minecraft","version":"99.0.0"},{"uid":"com.example.unknown","version":"1.0"}]}"#,
        )
        .unwrap();

        let discovery = svc.discover(Some(pd));
        let c = &discovery.prism.candidates[0];
        let sel = ImportSelection {
            source_key: c.source_key.clone(),
            launcher_kind: c.launcher,
            installation_key: discovery
                .prism
                .launcher
                .as_ref()
                .unwrap()
                .installation_key
                .clone(),
            destination_name: None,
            preserve_settings: true,
        };

        let plan = svc.plan(vec![sel]).unwrap();
        assert!(!plan.items[0].blockers.is_empty());
    }

    #[tokio::test]
    async fn test_execute_empty_plan() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx);

        let plan = LauncherImportPlan {
            batch_fingerprint: String::new(),
            items: Vec::new(),
            peak_bytes: 0,
            total_files: 0,
            batch_blockers: Vec::new(),
        };
        let result = svc.execute(plan).await.unwrap();
        assert!(result.outcomes.is_empty());
    }

    #[tokio::test]
    async fn test_execute_full_import_new_instance() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx.clone());

        // Create a source instance directory.
        let src_root = test_tmp("exec-src");
        std::fs::create_dir_all(src_root.join("mods")).unwrap();
        std::fs::write(src_root.join("mods").join("sodium.jar"), b"sodium content").unwrap();
        std::fs::write(src_root.join("options.txt"), b"options").unwrap();
        std::fs::create_dir_all(src_root.join("resourcepacks")).unwrap();
        std::fs::write(src_root.join("resourcepacks").join("vanilla.zip"), b"zip").unwrap();

        let item = PerItemPlan {
            fingerprint: plan_fingerprint(
                "test-key",
                LauncherKind::Prism,
                "test-import",
                &ItemAction::New,
                true,
            ),
            destination_id: "test-import".to_string(),
            destination_name: "Test Import".to_string(),
            action: ItemAction::New,
            source_key: "test-key".to_string(),
            launcher_kind: LauncherKind::Prism,
            installation_key: "prism:test".to_string(),
            source_path: src_root.to_string_lossy().to_string(),
            loader_tuple: Some(LoaderTuple {
                loader: "vanilla".to_string(),
                loader_version: String::new(),
                minecraft_version: String::new(),
            }),
            total_bytes: 100,
            total_files: 3,
            preserve_settings: false,
            sanitized_settings: LaunchSettingsPreview {
                memory_mb: None,
                java_path: None,
                jvm_args: Vec::new(),
            },
            existing_import: None,
            blockers: Vec::new(),
            warnings: Vec::new(),
        };

        let plan = LauncherImportPlan {
            batch_fingerprint: batch_fingerprint(std::slice::from_ref(&item.fingerprint)),
            items: vec![item],
            peak_bytes: 100,
            total_files: 3,
            batch_blockers: Vec::new(),
        };

        let result = svc.execute(plan).await.unwrap();
        assert_eq!(result.outcomes.len(), 1);
        match &result.outcomes[0] {
            PerItemOutcome::Imported {
                instance_id,
                warnings,
            } => {
                assert_eq!(instance_id, "test-import");
                assert!(warnings.is_empty());
            }
            other => panic!("Expected Imported, got {other:?}"),
        }

        // Verify instance directory exists.
        let instance_dir = ctx.paths.instances_root().join("test-import");
        assert!(instance_dir.exists());
        assert!(instance_dir.join("instance_manifest.json").exists());
        assert!(instance_dir.join("mods").join("sodium.jar").exists());

        // Verify DB registration.
        let conn = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let row = agora_core::db::get_instance(&conn, "test-import").unwrap();
        assert!(row.is_some());
        assert_eq!(row.unwrap().name, "Test Import");

        // Verify provenance.
        let import =
            find_instance_import_by_source(&conn, "prism", "prism:test", "test-key").unwrap();
        assert!(import.is_some());
    }

    /// One runnable plan item whose payload is `src_root`, with exact byte totals.
    fn runnable_plan_item(
        src_root: &Path,
        destination_id: &str,
        total_bytes: u64,
        preserve_settings: bool,
        memory_mb: Option<i64>,
    ) -> PerItemPlan {
        PerItemPlan {
            fingerprint: plan_fingerprint(
                destination_id,
                LauncherKind::Prism,
                destination_id,
                &ItemAction::New,
                preserve_settings,
            ),
            destination_id: destination_id.to_string(),
            destination_name: format!("Name {destination_id}"),
            action: ItemAction::New,
            source_key: destination_id.to_string(),
            launcher_kind: LauncherKind::Prism,
            installation_key: "prism:test".to_string(),
            source_path: src_root.to_string_lossy().to_string(),
            loader_tuple: Some(LoaderTuple {
                loader: "vanilla".to_string(),
                loader_version: String::new(),
                minecraft_version: "1.20.1".to_string(),
            }),
            total_bytes,
            total_files: 1,
            preserve_settings,
            sanitized_settings: LaunchSettingsPreview {
                memory_mb,
                java_path: None,
                jvm_args: Vec::new(),
            },
            existing_import: None,
            blockers: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn plan_of(items: Vec<PerItemPlan>) -> LauncherImportPlan {
        let fingerprints: Vec<String> = items.iter().map(|i| i.fingerprint.clone()).collect();
        LauncherImportPlan {
            batch_fingerprint: batch_fingerprint(&fingerprints),
            peak_bytes: items.iter().map(|i| i.total_bytes).sum(),
            total_files: items.iter().map(|i| i.total_files).sum(),
            items,
            batch_blockers: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_launcher_refresh_refuses_to_drop_merged_packs() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx.clone());
        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(source.path().join("mods")).unwrap();
        std::fs::write(source.path().join("mods/a.jar"), b"old").unwrap();
        let mut item = runnable_plan_item(source.path(), "refresh-merged", 3, false, None);
        let imported = svc.execute(plan_of(vec![item.clone()])).await.unwrap();
        assert!(matches!(
            imported.outcomes[0],
            PerItemOutcome::Imported { .. }
        ));
        let conn = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        item.existing_import =
            find_instance_import_by_source(&conn, "prism", "prism:test", "refresh-merged").unwrap();
        assert!(item.existing_import.is_some());
        item.action = ItemAction::Update;
        item.fingerprint = plan_fingerprint(
            &item.source_key,
            item.launcher_kind,
            &item.destination_id,
            &item.action,
            false,
        );

        let dir = ctx.paths.instance_dir("refresh-merged").unwrap();
        let mut state = crate::pack_update::tests::pack_state_fixture("mods/a.jar", b"old");
        let mut merged = state["members"][0].clone();
        merged["member_id"] = "merged".into();
        merged["role"] = "merged".into();
        merged["source"]["display_name"] = "Test Kit".into();
        state["members"].as_array_mut().unwrap().push(merged);
        let kept_hash = sha256_hex(b"player config");
        let dropped_hash = sha256_hex(b"merged pack config");
        let mut typed_state: pack_state::PackState = serde_json::from_value(state).unwrap();
        typed_state.layers.insert(
            "mods/a.jar".into(),
            vec![
                pack_state::FileLayer {
                    source: pack_state::LayerSource::Player,
                    sha256: kept_hash.clone(),
                },
                pack_state::FileLayer {
                    source: pack_state::LayerSource::Member("merged".into()),
                    sha256: dropped_hash.clone(),
                },
            ],
        );
        let bytes = serde_json::to_vec(&typed_state).unwrap();
        std::fs::write(dir.join("agora-packs.json"), &bytes).unwrap();
        let store = dir.join(pack_state::DISPLACED_DIR);
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(&kept_hash), b"player config").unwrap();
        std::fs::write(store.join(&dropped_hash), b"merged pack config").unwrap();
        std::fs::write(source.path().join("mods/a.jar"), b"new").unwrap();

        let result = svc.execute(plan_of(vec![item.clone()])).await.unwrap();
        match &result.outcomes[0] {
            PerItemOutcome::Failed { error, .. } => assert!(
                error.contains("ERR_IMPORT_REFRESH_MERGED_PACKS") && error.contains("Test Kit"),
                "the refusal names the merged pack: {error}"
            ),
            other => panic!("expected a merged-pack refusal, got {other:?}"),
        }
        assert_eq!(std::fs::read(dir.join("mods/a.jar")).unwrap(), b"old");
        assert_eq!(std::fs::read(dir.join("agora-packs.json")).unwrap(), bytes);
        let result = svc
            .execute_with_options(
                plan_of(vec![item.clone()]),
                LauncherRefreshOptions {
                    drop_merged_packs: true,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(result.outcomes[0], PerItemOutcome::Updated { .. }),
            "{:?}",
            result.outcomes
        );
        assert_eq!(std::fs::read(dir.join("mods/a.jar")).unwrap(), b"new");
        assert_eq!(
            pack_state::read_existing(&dir)
                .unwrap()
                .unwrap()
                .members
                .len(),
            1
        );
        assert_eq!(
            std::fs::read(store.join(&kept_hash)).unwrap(),
            b"player config"
        );
        assert!(!store.join(&dropped_hash).is_file());

        // A regular refresh uses the same preservation rule after the kit is gone.
        item.existing_import =
            find_instance_import_by_source(&conn, "prism", "prism:test", "refresh-merged").unwrap();
        std::fs::write(source.path().join("mods/a.jar"), b"now").unwrap();
        let result = svc.execute(plan_of(vec![item])).await.unwrap();
        assert!(
            matches!(result.outcomes[0], PerItemOutcome::Updated { .. }),
            "{:?}",
            result.outcomes
        );
        assert_eq!(
            std::fs::read(store.join(&kept_hash)).unwrap(),
            b"player config"
        );
    }

    #[tokio::test]
    async fn test_execute_reports_byte_progress_across_the_whole_run() {
        let sink = std::sync::Arc::new(agora_core::event_sink::CollectingProgressSink::new());
        let ctx = test_ctx().with_progress_sink(sink.clone());
        let svc = LauncherImportService::new(ctx);

        let first = test_tmp("progress-first");
        let second = test_tmp("progress-second");
        for root in [&first, &second] {
            std::fs::create_dir_all(root.join("mods")).unwrap();
            std::fs::write(root.join("mods").join("a.jar"), b"0123456789").unwrap();
        }
        let plan = plan_of(vec![
            runnable_plan_item(&first, "progress-one", 10, false, None),
            runnable_plan_item(&second, "progress-two", 10, false, None),
        ]);

        let result = svc.execute(plan).await.unwrap();
        assert_eq!(result.outcomes.len(), 2);

        let events = sink.events();
        let find = |message: &str| {
            events
                .iter()
                .find(|e| e.message == message)
                .unwrap_or_else(|| panic!("no event {message:?} in {events:?}"))
        };
        // The second instance's bar starts where the first one ended.
        let start_two = find("Importing Name progress-two (2 of 2)");
        assert_eq!(start_two.bytes_downloaded, Some(10));
        assert_eq!(start_two.bytes_total, Some(20));
        let copy_two = find("Copying Name progress-two (2 of 2)");
        assert_eq!(copy_two.bytes_downloaded, Some(20));
        assert_eq!(copy_two.bytes_total, Some(20));
        assert_eq!(copy_two.progress, Some(1.0));
        let copy_one = find("Copying Name progress-one (1 of 2)");
        assert_eq!(copy_one.bytes_downloaded, Some(10));
    }

    #[tokio::test]
    async fn test_execute_records_copied_memory_in_manifest() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx.clone());
        let src_root = test_tmp("memory-copy-src");
        std::fs::create_dir_all(src_root.join("mods")).unwrap();
        std::fs::write(src_root.join("mods").join("a.jar"), b"0123456789").unwrap();

        let item = runnable_plan_item(&src_root, "memory-copied", 10, true, Some(12064));
        let result = svc.execute(plan_of(vec![item])).await.unwrap();
        assert!(matches!(
            result.outcomes[0],
            PerItemOutcome::Imported { .. }
        ));

        let instance_dir = ctx.paths.instances_root().join("memory-copied");
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(instance_dir.join("instance_manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest["user_preferences"]["memory_copied"]["mb"],
            serde_json::json!(12064)
        );
        assert_eq!(
            manifest["user_preferences"]["memory_copied"]["launcher"],
            serde_json::json!("prism")
        );

        let conn = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let row = agora_core::db::get_instance(&conn, "memory-copied")
            .unwrap()
            .unwrap();
        assert_eq!(row.jvm_memory_mb, 12064);
        assert_eq!(row.jvm_memory_mode, "manual");
    }

    #[tokio::test]
    async fn test_execute_without_copied_memory_records_no_memory_source() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx.clone());
        let src_root = test_tmp("memory-none-src");
        std::fs::create_dir_all(src_root.join("mods")).unwrap();
        std::fs::write(src_root.join("mods").join("a.jar"), b"0123456789").unwrap();

        // Settings not preserved, and a preserved item with no memory, both copy nothing.
        let dropped = runnable_plan_item(&src_root, "memory-dropped", 10, false, Some(12064));
        let absent = runnable_plan_item(&src_root, "memory-absent", 10, true, None);
        svc.execute(plan_of(vec![dropped, absent])).await.unwrap();

        for id in ["memory-dropped", "memory-absent"] {
            let manifest: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(
                    ctx.paths
                        .instances_root()
                        .join(id)
                        .join("instance_manifest.json"),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(manifest["user_preferences"], serde_json::json!({}), "{id}");
        }
    }

    #[test]
    fn test_batch_progress_fraction_is_safe_for_empty_runs() {
        let empty = BatchProgress {
            index: 1,
            count: 0,
            bytes_before: 0,
            bytes_total: 0,
        };
        assert_eq!(empty.fraction(), 0.0);
        let halfway = BatchProgress {
            index: 2,
            count: 2,
            bytes_before: 50,
            bytes_total: 100,
        };
        assert_eq!(halfway.fraction(), 0.5);
    }

    /// An update import renames the old instance folder into `staging/.agora-quarantine-*` and the
    /// staged tree into its place. That is a move between owner locations, so it happens under the
    /// instance-locations lock: while another operation holds it, the update refuses and leaves both
    /// trees where they are (MASTER_SPEC §32.8).
    #[tokio::test]
    async fn test_update_refuses_while_instance_locations_are_held() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx.clone());

        let src_root = test_tmp("loc-src");
        std::fs::create_dir_all(src_root.join("mods")).unwrap();
        std::fs::write(src_root.join("mods").join("a.jar"), b"mod a").unwrap();

        let plan =
            |action: ItemAction, existing: Option<InstanceImportRecord>| LauncherImportPlan {
                batch_fingerprint: String::new(),
                items: vec![PerItemPlan {
                    fingerprint: plan_fingerprint(
                        "loc-key",
                        LauncherKind::Prism,
                        "loc-inst",
                        &action,
                        false,
                    ),
                    destination_id: "loc-inst".to_string(),
                    destination_name: "Loc Instance".to_string(),
                    action,
                    source_key: "loc-key".to_string(),
                    launcher_kind: LauncherKind::Prism,
                    installation_key: "prism:loc".to_string(),
                    source_path: src_root.to_string_lossy().to_string(),
                    loader_tuple: Some(LoaderTuple {
                        loader: "vanilla".to_string(),
                        loader_version: String::new(),
                        minecraft_version: String::new(),
                    }),
                    total_bytes: 6,
                    total_files: 1,
                    preserve_settings: false,
                    sanitized_settings: LaunchSettingsPreview {
                        memory_mb: None,
                        java_path: None,
                        jvm_args: Vec::new(),
                    },
                    existing_import: existing,
                    blockers: Vec::new(),
                    warnings: Vec::new(),
                }],
                peak_bytes: 6,
                total_files: 1,
                batch_blockers: Vec::new(),
            };

        svc.execute(plan(ItemAction::New, None)).await.unwrap();
        let conn = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let existing = find_instance_import_by_source(&conn, "prism", "prism:loc", "loc-key")
            .unwrap()
            .unwrap();
        let final_dir = ctx.paths.instances_root().join("loc-inst");
        let before = std::fs::read_dir(&final_dir).unwrap().count();

        // Another Agora holds the owner locations. It runs on its own thread, as another process
        // would: a lock this thread held itself would be a lock-order refusal, not contention.
        let other = Ctx::for_testing(ctx.paths.root().to_path_buf());
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _held = other
                .lock(HostLock::InstanceLocations, "test-holds-locations")
                .unwrap();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        held_rx.recv().unwrap();

        let result = svc
            .execute(plan(ItemAction::Update, Some(existing)))
            .await
            .unwrap();
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let message = match &result.outcomes[0] {
            PerItemOutcome::Failed { error, .. } => error.clone(),
            other => panic!("an update with the locations held must fail, got {other:?}"),
        };
        assert!(
            message.contains("instance locations are busy"),
            "the failure says why: {message}"
        );

        // Nothing moved: the instance is where it was, with what it had, and nothing was quarantined.
        assert_eq!(std::fs::read_dir(&final_dir).unwrap().count(), before);
        let quarantines: Vec<_> = std::fs::read_dir(ctx.paths.staging_root())
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".agora-quarantine-loc-inst-")
            })
            .collect();
        assert!(
            quarantines.is_empty(),
            "a refused update leaves no quarantined tree: {quarantines:?}"
        );
    }

    #[tokio::test]
    async fn test_execute_update_unchanged() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx.clone());

        // Create source.
        let src_root = test_tmp("upd-src");
        std::fs::create_dir_all(src_root.join("mods")).unwrap();
        std::fs::write(src_root.join("mods").join("a.jar"), b"mod a").unwrap();

        // First import to create the baseline.
        let item_new = PerItemPlan {
            fingerprint: plan_fingerprint(
                "upd-key",
                LauncherKind::Prism,
                "upd-inst",
                &ItemAction::New,
                false,
            ),
            destination_id: "upd-inst".to_string(),
            destination_name: "Update Instance".to_string(),
            action: ItemAction::New,
            source_key: "upd-key".to_string(),
            launcher_kind: LauncherKind::Prism,
            installation_key: "prism:upd".to_string(),
            source_path: src_root.to_string_lossy().to_string(),
            loader_tuple: Some(LoaderTuple {
                loader: "vanilla".to_string(),
                loader_version: String::new(),
                minecraft_version: String::new(),
            }),
            total_bytes: 6,
            total_files: 1,
            preserve_settings: false,
            sanitized_settings: LaunchSettingsPreview {
                memory_mb: None,
                java_path: None,
                jvm_args: Vec::new(),
            },
            existing_import: None,
            blockers: Vec::new(),
            warnings: Vec::new(),
        };

        let plan_new = LauncherImportPlan {
            batch_fingerprint: String::new(),
            items: vec![item_new],
            peak_bytes: 6,
            total_files: 1,
            batch_blockers: Vec::new(),
        };
        svc.execute(plan_new).await.unwrap();

        // Now create update plan.
        let conn = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let existing = find_instance_import_by_source(&conn, "prism", "prism:upd", "upd-key")
            .unwrap()
            .unwrap();

        let item_upd = PerItemPlan {
            fingerprint: plan_fingerprint(
                "upd-key",
                LauncherKind::Prism,
                "upd-inst",
                &ItemAction::Update,
                false,
            ),
            destination_id: "upd-inst".to_string(),
            destination_name: "Update Instance".to_string(),
            action: ItemAction::Update,
            source_key: "upd-key".to_string(),
            launcher_kind: LauncherKind::Prism,
            installation_key: "prism:upd".to_string(),
            source_path: src_root.to_string_lossy().to_string(),
            loader_tuple: Some(LoaderTuple {
                loader: "vanilla".to_string(),
                loader_version: String::new(),
                minecraft_version: String::new(),
            }),
            total_bytes: 6,
            total_files: 1,
            preserve_settings: false,
            sanitized_settings: LaunchSettingsPreview {
                memory_mb: None,
                java_path: None,
                jvm_args: Vec::new(),
            },
            existing_import: Some(existing),
            blockers: Vec::new(),
            warnings: Vec::new(),
        };

        let plan_upd = LauncherImportPlan {
            batch_fingerprint: String::new(),
            items: vec![item_upd],
            peak_bytes: 6,
            total_files: 1,
            batch_blockers: Vec::new(),
        };
        let result = svc.execute(plan_upd).await.unwrap();
        match &result.outcomes[0] {
            PerItemOutcome::Updated { instance_id, .. } => {
                assert_eq!(instance_id, "upd-inst");
            }
            other => panic!("Expected Updated, got {other:?}"),
        }
    }

    /// An update whose registration fails leaves the old instance whole: its files, its row and its
    /// import record (the receipt recovery judges by) together, never the new row with old files.
    #[tokio::test]
    async fn test_update_whose_registration_fails_keeps_the_old_row_with_the_old_files() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx.clone());
        let src_root = test_tmp("upd-fail-src");
        std::fs::create_dir_all(src_root.join("mods")).unwrap();
        std::fs::write(src_root.join("mods").join("a.jar"), b"mod a").unwrap();
        let item = |action: ItemAction, minecraft: &str, existing| PerItemPlan {
            fingerprint: plan_fingerprint(
                "upd-fail-key",
                LauncherKind::Prism,
                "upd-fail",
                &action,
                false,
            ),
            destination_id: "upd-fail".to_string(),
            destination_name: "Update Fail".to_string(),
            action,
            source_key: "upd-fail-key".to_string(),
            launcher_kind: LauncherKind::Prism,
            installation_key: "prism:upd-fail".to_string(),
            source_path: src_root.to_string_lossy().to_string(),
            loader_tuple: Some(LoaderTuple {
                loader: "vanilla".to_string(),
                loader_version: String::new(),
                minecraft_version: minecraft.to_string(),
            }),
            total_bytes: 6,
            total_files: 1,
            preserve_settings: false,
            sanitized_settings: LaunchSettingsPreview {
                memory_mb: None,
                java_path: None,
                jvm_args: Vec::new(),
            },
            existing_import: existing,
            blockers: Vec::new(),
            warnings: Vec::new(),
        };
        let plan = |item| LauncherImportPlan {
            batch_fingerprint: String::new(),
            items: vec![item],
            peak_bytes: 6,
            total_files: 1,
            batch_blockers: Vec::new(),
        };
        svc.execute(plan(item(ItemAction::New, "1.20.1", None)))
            .await
            .unwrap();
        let conn = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let existing =
            find_instance_import_by_source(&conn, "prism", "prism:upd-fail", "upd-fail-key")
                .unwrap()
                .unwrap();
        let row_before = db::get_instance(&conn, "upd-fail").unwrap().unwrap();
        let record_before = db::get_instance_import(&conn, "upd-fail").unwrap().unwrap();

        // The source changed, and this time the import record cannot be written.
        std::fs::write(src_root.join("mods").join("a.jar"), b"mod a v2").unwrap();
        conn.execute_batch(
            "CREATE TRIGGER refuse_import_record BEFORE UPDATE ON instance_imports
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;",
        )
        .unwrap();
        let result = svc
            .execute(plan(item(ItemAction::Update, "1.21.1", Some(existing))))
            .await;
        conn.execute_batch("DROP TRIGGER refuse_import_record")
            .unwrap();
        if let Ok(result) = &result {
            assert!(
                !matches!(result.outcomes[0], PerItemOutcome::Updated { .. }),
                "{:?}",
                result.outcomes[0]
            );
        }

        let final_dir = ctx.paths.instance_dir("upd-fail").unwrap();
        assert_eq!(
            std::fs::read(final_dir.join("mods").join("a.jar")).unwrap(),
            b"mod a",
            "the old files are back"
        );
        let row_after = db::get_instance(&conn, "upd-fail").unwrap().unwrap();
        assert_eq!(row_after.minecraft_version, row_before.minecraft_version);
        assert_eq!(
            db::get_instance_import(&conn, "upd-fail")
                .unwrap()
                .unwrap()
                .source_fingerprint,
            record_before.source_fingerprint
        );
    }

    #[test]
    fn test_recover_interrupted_new_import_removes_orphan() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("recover-new-staging");
        let final_dir = ctx.paths.instances_root().join("recover-new");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&final_dir).unwrap();
        mark_owner(&staging, "recover-new-job");
        mark_owner(&final_dir, "recover-new-job");
        let connection = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        agora_core::db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "recover-new-job".into(),
                instance_id: "recover-new".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: None,
                state: "prepared_new".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        let warnings = recover_interrupted_jobs(&ctx);
        assert!(!warnings.is_empty());
        assert!(!staging.exists());
        assert!(!final_dir.exists());
        let connection = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        assert!(agora_core::db::list_instance_import_jobs(&connection)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_recover_interrupted_update_restores_quarantine() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("recover-update-staging");
        let final_dir = ctx.paths.instances_root().join("recover-update");
        let quarantine = ctx
            .paths
            .staging_root()
            .join(".agora-quarantine-recover-update-test");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&final_dir).unwrap();
        std::fs::write(final_dir.join("new.txt"), b"new").unwrap();
        std::fs::create_dir_all(&quarantine).unwrap();
        std::fs::write(quarantine.join("old.txt"), b"old").unwrap();
        mark_owner(&staging, "recover-update-job");
        mark_owner(&final_dir, "recover-update-job");
        mark_owner(&quarantine, "recover-update-job");
        let connection = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        agora_core::db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "recover-update-job".into(),
                instance_id: "recover-update".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: Some(quarantine.to_string_lossy().into_owned()),
                state: "prepared_update".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        recover_interrupted_jobs(&ctx);
        assert!(final_dir.join("old.txt").exists());
        assert!(!final_dir.join("new.txt").exists());
        assert!(!quarantine.exists());
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        assert!(
            db::list_instance_import_jobs(&connection)
                .unwrap()
                .is_empty(),
            "a finished rollback must clear its job row so it cannot re-run"
        );
    }

    /// Two updates of one source with the same settings share a plan fingerprint. The second is cut
    /// off after the old instance went to quarantine and before the new folder took its place: the
    /// first update's import record (same fingerprint) is not proof that this one committed, so
    /// recovery puts the old instance back. It used to delete both copies.
    #[test]
    fn a_second_update_cut_off_between_its_renames_puts_the_old_instance_back() {
        let ctx = test_ctx();
        let id = "repeat-update";
        let staging = ctx.paths.staging_root().join("repeat-update-staging");
        let final_dir = ctx.paths.instances_root().join(id);
        let quarantine = ctx
            .paths
            .staging_root()
            .join(".agora-quarantine-repeat-update");
        std::fs::create_dir_all(ctx.paths.instances_root()).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("new.txt"), b"second update").unwrap();
        std::fs::create_dir_all(&quarantine).unwrap();
        std::fs::write(
            quarantine.join("old.txt"),
            b"the instance after the first update",
        )
        .unwrap();
        mark_owner(&staging, "second-update-job");
        mark_owner(&quarantine, "second-update-job");
        let connection = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        // The first update committed: its row and its record, fingerprint "plan".
        let request = crate::instance_service::CreateInstanceRequest {
            name: "Repeat".into(),
            instance_id: id.into(),
            minecraft_version: "1.21".into(),
            loader: "vanilla".into(),
            loader_version: String::new(),
            jvm_memory_mb: None,
            jvm_memory_mode: None,
            jvm_gc: None,
            jvm_custom_args: None,
            jvm_always_pre_touch: None,
            is_modpack: None,
            pack_icon_url: None,
            template_id: None,
        };
        let now = chrono::Utc::now().to_rfc3339();
        db::commit_instance_import(
            &connection,
            crate::GAME_ID,
            &crate::instance_service::prepare_row(id, &request),
            &InstanceImportRecord {
                instance_id: id.into(),
                launcher_kind: "prism".into(),
                installation_key: "prism:repeat".into(),
                source_instance_key: "source".into(),
                source_path: "/src".into(),
                source_metadata_json: "{}".into(),
                imported_settings_json: "{}".into(),
                source_fingerprint: "plan".into(),
                imported_at: now.clone(),
                updated_at: now.clone(),
                last_result: "updated".into(),
            },
            &[],
            None,
        )
        .unwrap();
        // The second update's job, with the same plan fingerprint, cut off between its renames.
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "second-update-job".into(),
                instance_id: id.into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: Some(quarantine.to_string_lossy().into_owned()),
                state: "prepared_update".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        let warnings = recover_interrupted_jobs(&ctx);

        assert_eq!(
            std::fs::read(final_dir.join("old.txt"))
                .unwrap_or_else(|e| panic!("{e}: {warnings:?}")),
            b"the instance after the first update",
            "the old instance is back where it was"
        );
    }

    /// Keeps a folder from being deleted while it is held: an open handle that shares no delete
    /// on a file inside it (Windows), or the folder made read-only so its entries cannot be
    /// removed (Unix). Dropping it lets go.
    struct HeldFolder {
        #[cfg(windows)]
        _handle: std::fs::File,
        #[cfg(not(windows))]
        folder: PathBuf,
    }

    fn hold_folder(folder: &Path) -> HeldFolder {
        let file = folder.join("held.bin");
        std::fs::write(&file, b"held").unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let handle = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ only: no delete
                .open(&file)
                .unwrap();
            HeldFolder { _handle: handle }
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o555)).unwrap();
            HeldFolder {
                folder: folder.to_path_buf(),
            }
        }
    }

    #[cfg(not(windows))]
    impl Drop for HeldFolder {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.folder, std::fs::Permissions::from_mode(0o755));
        }
    }

    fn job_rows(ctx: &Ctx) -> usize {
        let connection = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        db::list_instance_import_jobs(&connection).unwrap().len()
    }

    /// K1: an import that never reached its receipt is rolled back, but its staging folder cannot
    /// be deleted. The job (and so the next start's cleanup) is kept and the line says so; once
    /// the folder can go, the next start finishes and retires the job.
    #[test]
    fn an_uncommitted_import_whose_staging_cannot_be_removed_keeps_its_job() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("held-new-staging");
        let final_dir = ctx.paths.instances_root().join("held-new");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&final_dir).unwrap();
        mark_owner(&staging, "held-new-job");
        mark_owner(&final_dir, "held-new-job");
        let connection = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "held-new-job".into(),
                instance_id: "held-new".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: None,
                state: "prepared_new".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);
        let held = hold_folder(&staging);

        let warnings = recover_interrupted_jobs(&ctx);

        assert!(staging.exists(), "the held folder is still there");
        assert_eq!(job_rows(&ctx), 1, "the job is kept: {warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|line| line.contains("next start") && line.contains("held-new-staging")),
            "the line names the folder left and the retry: {warnings:?}"
        );

        drop(held);
        let warnings = recover_interrupted_jobs(&ctx);
        assert!(!staging.exists(), "{warnings:?}");
        assert!(!final_dir.exists(), "{warnings:?}");
        assert_eq!(
            job_rows(&ctx),
            0,
            "the job is retired once clean: {warnings:?}"
        );
    }

    /// K1: the same for an update rolled back from its quarantine whose staging cannot be removed.
    #[test]
    fn an_uncommitted_update_whose_staging_cannot_be_removed_keeps_its_job() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("held-update-staging");
        let final_dir = ctx.paths.instances_root().join("held-update");
        let quarantine = ctx
            .paths
            .staging_root()
            .join(".agora-quarantine-held-update-test");
        std::fs::create_dir_all(ctx.paths.instances_root()).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&quarantine).unwrap();
        std::fs::write(quarantine.join("old.txt"), b"old").unwrap();
        mark_owner(&staging, "held-update-job");
        mark_owner(&quarantine, "held-update-job");
        let connection = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "held-update-job".into(),
                instance_id: "held-update".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: Some(quarantine.to_string_lossy().into_owned()),
                state: "prepared_update".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);
        let held = hold_folder(&staging);

        let warnings = recover_interrupted_jobs(&ctx);

        assert_eq!(
            std::fs::read(final_dir.join("old.txt")).unwrap(),
            b"old",
            "the old instance is back: {warnings:?}"
        );
        assert_eq!(job_rows(&ctx), 1, "the job is kept: {warnings:?}");

        drop(held);
        let warnings = recover_interrupted_jobs(&ctx);
        assert!(!staging.exists(), "{warnings:?}");
        assert_eq!(std::fs::read(final_dir.join("old.txt")).unwrap(), b"old");
        assert_eq!(
            job_rows(&ctx),
            0,
            "the job is retired once clean: {warnings:?}"
        );
    }

    /// K2: a job written before per-job receipts has none, so "no receipt" does not say the update
    /// never committed. When both copies are there and the import record cannot rule a commit
    /// out, recovery leaves both folders and the job alone and says what to do.
    #[test]
    fn an_update_job_from_before_receipts_with_both_copies_needs_a_hand() {
        let ctx = test_ctx();
        let id = "legacy-update";
        let staging = ctx.paths.staging_root().join("legacy-update-staging");
        let final_dir = ctx.paths.instances_root().join(id);
        let quarantine = ctx
            .paths
            .staging_root()
            .join(".agora-quarantine-legacy-update");
        std::fs::create_dir_all(&final_dir).unwrap();
        std::fs::write(final_dir.join("new.txt"), b"the update").unwrap();
        std::fs::create_dir_all(&quarantine).unwrap();
        std::fs::write(quarantine.join("old.txt"), b"before the update").unwrap();
        mark_owner(&final_dir, "legacy-job");
        mark_owner(&quarantine, "legacy-job");
        let connection = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let request = crate::instance_service::CreateInstanceRequest {
            name: "Legacy".into(),
            instance_id: id.into(),
            minecraft_version: "1.21".into(),
            loader: "vanilla".into(),
            loader_version: String::new(),
            jvm_memory_mb: None,
            jvm_memory_mode: None,
            jvm_gc: None,
            jvm_custom_args: None,
            jvm_always_pre_touch: None,
            is_modpack: None,
            pack_icon_url: None,
            template_id: None,
        };
        let now = chrono::Utc::now().to_rfc3339();
        // The import record carries this job's fingerprint: the update may well have committed.
        db::commit_instance_import(
            &connection,
            crate::GAME_ID,
            &crate::instance_service::prepare_row(id, &request),
            &InstanceImportRecord {
                instance_id: id.into(),
                launcher_kind: "prism".into(),
                installation_key: "prism:legacy".into(),
                source_instance_key: "source".into(),
                source_path: "/src".into(),
                source_metadata_json: "{}".into(),
                imported_settings_json: "{}".into(),
                source_fingerprint: "plan".into(),
                imported_at: now.clone(),
                updated_at: now.clone(),
                last_result: "updated".into(),
            },
            &[],
            None,
        )
        .unwrap();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "legacy-job".into(),
                instance_id: id.into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: Some(quarantine.to_string_lossy().into_owned()),
                state: "committing_update".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: false,
            },
        )
        .unwrap();
        drop(connection);

        let warnings = recover_interrupted_jobs(&ctx);

        assert_eq!(
            std::fs::read(final_dir.join("new.txt"))
                .unwrap_or_else(|e| panic!("{e}: {warnings:?}")),
            b"the update",
            "the instance folder is left as it is"
        );
        assert_eq!(
            std::fs::read(quarantine.join("old.txt")).unwrap(),
            b"before the update",
            "the older copy is kept where it is"
        );
        assert_eq!(job_rows(&ctx), 1, "the job is kept: {warnings:?}");
        assert!(
            warnings.iter().any(|line| line.contains("older Agora")
                && line.contains(&quarantine.display().to_string())),
            "the line says why and names both copies: {warnings:?}"
        );
    }

    #[test]
    fn recovery_cannot_move_quarantine_between_collection_listings() {
        let ctx = test_ctx();
        let final_dir = ctx.paths.instance_dir("recover-during-collect").unwrap();
        let quarantine = ctx
            .paths
            .staging_root()
            .join(".agora-quarantine-recover-during-collect");
        std::fs::create_dir_all(&final_dir).unwrap();
        std::fs::create_dir_all(ctx.paths.staging_root()).unwrap();
        std::fs::write(final_dir.join("old.txt"), b"snapshot only bytes").unwrap();
        let snap = snapshot::create_snapshot(&final_dir, None, &["old.txt"]).unwrap();
        let hash = snapshot::snapshot_file_index(&final_dir, &snap.id)
            .unwrap()
            .remove(0)
            .sha256;
        std::fs::rename(&final_dir, &quarantine).unwrap();
        mark_owner(&quarantine, "collect-recovery-job");
        let conn = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &conn,
            &InstanceImportJob {
                job_id: "collect-recovery-job".into(),
                instance_id: "recover-during-collect".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: ctx
                    .paths
                    .staging_root()
                    .join(".agora-import-recover-during-collect")
                    .to_string_lossy()
                    .into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: Some(quarantine.to_string_lossy().into_owned()),
                state: "swapping_update".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();

        let file = ctx.paths.root().join("trigger.jar");
        std::fs::write(&file, b"unrelated item").unwrap();
        let item = content_store::add_file(&ctx, &file, None, None)
            .unwrap()
            .item()
            .item_id
            .clone();
        let other = Ctx::for_testing(ctx.paths.root().to_path_buf());
        let recovery = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = recovery.clone();
        ctx.test_seams
            .set_object_grace(Some(std::time::Duration::ZERO));
        ctx.test_seams
            .set_object_collection_after_live(Some(std::sync::Arc::new(move || {
                // Recovery is another Agora: its own thread, so the collector's held locks are
                // contention to it rather than this thread's lock order.
                *observed.lock().unwrap() = std::thread::scope(|scope| {
                    scope
                        .spawn(|| recover_interrupted_jobs(&other))
                        .join()
                        .unwrap()
                });
            })));

        let report =
            content_store::remove_item_with_report(&ctx, &item, Default::default()).unwrap();
        assert!(!report.refused(), "{}", report.summary());
        assert!(
            ctx.paths.content_object_path(&hash).is_file(),
            "collection lost the snapshot blob"
        );
        assert!(recovery
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("instance locations")));
        assert!(quarantine.is_dir());
        recover_interrupted_jobs(&ctx);
        assert!(final_dir.join("old.txt").is_file());
        assert!(!quarantine.exists());
    }

    /// Crash after promotion but before provenance commit. An already-open desktop could have
    /// launched the promoted folder and the player made a save. Recovery must keep that save —
    /// either in place or in a quarantine next to the instance — and say where it went.
    #[test]
    fn test_recover_promoted_update_keeps_a_save_made_since_the_crash() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("promoted-save-staging");
        let final_dir = ctx.paths.instances_root().join("promoted-save");
        let quarantine = ctx.paths.staging_root().join(format!(
            ".agora-quarantine-promoted-save-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&final_dir).unwrap();
        std::fs::create_dir_all(&quarantine).unwrap();
        std::fs::write(final_dir.join("new.txt"), b"new").unwrap();
        std::fs::write(quarantine.join("old.txt"), b"old").unwrap();
        mark_owner(&staging, "promoted-save-job");
        mark_owner(&final_dir, "promoted-save-job");
        mark_owner(&quarantine, "promoted-save-job");
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "promoted-save-job".into(),
                instance_id: "promoted-save".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: Some(quarantine.to_string_lossy().into_owned()),
                state: "promoted_update".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        // A save made after the crash, in the promoted folder.
        std::fs::create_dir_all(final_dir.join("saves")).unwrap();
        std::fs::write(final_dir.join("saves/new-save.dat"), b"precious save").unwrap();

        let warnings = recover_interrupted_jobs(&ctx);

        let kept_in_place = final_dir.join("saves/new-save.dat").exists();
        let aside = std::fs::read_dir(ctx.paths.instances_root())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".agora-quarantine-promoted-save-"))
            })
            .find(|path| path.join("saves/new-save.dat").exists());
        assert!(
            kept_in_place || aside.is_some(),
            "the save made after the crash was deleted: {warnings:?}"
        );
        assert!(
            aside.as_ref().is_some_and(|path| {
                warnings
                    .iter()
                    .any(|w| w.contains(path.to_string_lossy().as_ref()))
            }),
            "the report must name the quarantine path, not just the instance id: {warnings:?}"
        );
        assert!(
            final_dir.join("old.txt").exists(),
            "the previous instance was not restored"
        );
    }

    /// A running game holds a runtime lease, not the instance lock. Recovery must check the lease
    /// before it renames or quarantines anything, and keep the whole job while the game is live.
    #[test]
    fn test_recover_interrupted_leaves_a_running_game_alone() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("live-game-staging");
        let final_dir = ctx.paths.instances_root().join("live-game");
        let quarantine = ctx
            .paths
            .staging_root()
            .join(format!(".agora-quarantine-live-game-{}", Uuid::new_v4()));
        for dir in [&staging, &final_dir, &quarantine] {
            std::fs::create_dir_all(dir).unwrap();
        }
        mark_owner(&staging, "live-game-job");
        mark_owner(&final_dir, "live-game-job");
        mark_owner(&quarantine, "live-game-job");
        std::fs::write(final_dir.join("save.dat"), b"live game save").unwrap();
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "live-game-job".into(),
                instance_id: "live-game".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: Some(quarantine.to_string_lossy().into_owned()),
                state: "promoted_update".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        // A real, live process identity — the same lease a launch publishes for a running game.
        let identity = process_identity::capture(std::process::id()).unwrap();
        ctx.publish_running("live-game", "gen-live", Some(identity))
            .unwrap();

        let warnings = recover_interrupted_jobs(&ctx);

        assert_eq!(
            std::fs::read(final_dir.join("save.dat")).unwrap(),
            b"live game save",
            "recovery touched a live game's folder"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("in use") && w.contains("retry next start")),
            "the skip must say it will retry: {warnings:?}"
        );
        ctx.clear_runtime_lease("live-game", None).unwrap();
    }

    /// Two processes: an import job whose instance lock another Agora process holds belongs to a
    /// live import, so recovery leaves the staging folder and the job row alone and reports it;
    /// once the lock is free, the next pass finishes the job.
    #[test]
    fn test_recover_interrupted_leaves_a_live_import_alone() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("recover-live-staging");
        let final_dir = ctx.paths.instances_root().join("recover-live");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("options.txt"), b"payload").unwrap();
        mark_owner(&staging, "recover-live-job");
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "recover-live-job".into(),
                instance_id: "recover-live".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: None,
                state: "staging".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        // A second lock manager on the same locks root is what another Agora process sees.
        let other_process = Ctx::for_testing(ctx.paths.root().to_path_buf());
        let held = other_process
            .lock(
                HostLock::Instance("recover-live".into()),
                "launcher-import-execute",
            )
            .expect("the live import takes the instance lock");

        let warnings = recover_interrupted_jobs(&ctx);

        assert!(
            warnings
                .iter()
                .any(|w| w.contains("recover-live") && w.contains("left alone")),
            "the skip is reported: {warnings:?}"
        );
        assert!(staging.join("options.txt").exists(), "staging untouched");
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        assert_eq!(
            db::list_instance_import_jobs(&connection).unwrap().len(),
            1,
            "the job row is kept for the live import"
        );
        drop(connection);

        // The live import finished; the next startup pass rolls the job back.
        drop(held);
        let warnings = recover_interrupted_jobs(&ctx);
        assert!(
            !warnings.iter().any(|w| w.contains("left alone")),
            "{warnings:?}"
        );
        assert!(!staging.exists(), "staging rolled back");
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        assert!(
            db::list_instance_import_jobs(&connection)
                .unwrap()
                .is_empty(),
            "the job row is gone"
        );
    }

    /// A quarantine fallback that only prefix-matches `foo` must never claim `foo-bar`'s backup:
    /// holding only `foo`'s lock, recovery would otherwise delete `foo-bar`'s live backup or move
    /// it over `foo`'s final directory.
    #[test]
    fn test_recover_interrupted_quarantine_fallback_does_not_steal_a_similar_id() {
        let ctx = test_ctx();
        // `foo-bar`'s quarantine, owned by a different job (possibly live in another process).
        let other_quarantine = ctx
            .paths
            .staging_root()
            .join(format!(".agora-quarantine-foo-bar-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&other_quarantine).unwrap();
        std::fs::write(other_quarantine.join("keep.txt"), b"foo-bar data").unwrap();

        let staging = ctx.paths.staging_root().join("recover-prefix-staging");
        let final_dir = ctx.paths.instances_root().join("foo");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&final_dir).unwrap();
        std::fs::write(final_dir.join("new.txt"), b"new").unwrap();
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "recover-prefix-job".into(),
                instance_id: "foo".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: None, // force the fallback scan
                state: "prepared_update".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        recover_interrupted_jobs(&ctx);

        assert!(
            other_quarantine.join("keep.txt").exists(),
            "another job's quarantine was stolen"
        );
        assert!(
            final_dir.join("new.txt").exists(),
            "an unrelated final directory was overwritten"
        );
    }

    /// A failed `instances` lookup ("could not tell") is not proof that a final directory
    /// can be deleted. The table is renamed here to make every lookup fail deterministically.
    #[test]
    fn test_recover_interrupted_new_import_keeps_final_dir_when_db_lookup_fails() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("recover-db-error-staging");
        let final_dir = ctx.paths.instances_root().join("recover-db-error");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&final_dir).unwrap();
        // Mark both folders so recovery gets past the ownership guards and actually reaches the
        // SQL failure this test is about. Without the final-dir marker the ownership guard would
        // protect the directory and mask a broken SQL guard.
        mark_owner(&staging, "recover-db-error-job");
        mark_owner(&final_dir, "recover-db-error-job");
        std::fs::write(final_dir.join("sentinel.txt"), b"keep me").unwrap();
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "recover-db-error-job".into(),
                instance_id: "recover-db-error".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: None,
                state: "staging".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        connection
            .execute_batch("ALTER TABLE minecraft_instances RENAME TO minecraft_instances_gone")
            .unwrap();
        drop(connection);

        let warnings = recover_interrupted_jobs(&ctx);

        assert!(
            final_dir.join("sentinel.txt").exists(),
            "the final directory was deleted on a failed lookup: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("could not") || w.contains("left alone")),
            "the failure is reported: {warnings:?}"
        );
    }

    /// The journal is re-read after the lock is taken. Here the caller passes a stale job pointing
    /// at the old staging folder while the row in the database already names a new one; recovery
    /// must act on the row it reads under the lock, not on the stale copy.
    #[test]
    fn test_recover_one_job_reloads_the_row_under_the_lock() {
        let ctx = test_ctx();
        let stale_staging = ctx.paths.staging_root().join("reload-stale");
        let fresh_staging = ctx.paths.staging_root().join("reload-fresh");
        let final_dir = ctx.paths.instances_root().join("reload-instance");
        for dir in [&stale_staging, &fresh_staging, &final_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        mark_owner(&stale_staging, "reload-job");
        mark_owner(&fresh_staging, "reload-job");
        mark_owner(&final_dir, "reload-job");
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        let stale = InstanceImportJob {
            job_id: "reload-job".into(),
            instance_id: "reload-instance".into(),
            launcher_kind: "prism".into(),
            source_instance_key: "source".into(),
            staging_path: stale_staging.to_string_lossy().into_owned(),
            final_path: final_dir.to_string_lossy().into_owned(),
            quarantine_path: None,
            state: "staging".into(),
            plan_fingerprint: "plan".into(),
            error: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            receipts: true,
        };
        db::upsert_instance_import_job(&connection, &stale).unwrap();
        db::delete_instance_import_job(&connection, &stale.job_id).unwrap();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                staging_path: fresh_staging.to_string_lossy().into_owned(),
                updated_at: now,
                ..stale.clone()
            },
        )
        .unwrap();

        let _line = recover_one_job(&ctx, &connection, &stale);

        assert!(stale_staging.exists(), "the stale row was acted on");
        assert!(!fresh_staging.exists(), "the current row was not acted on");
    }

    /// A generic game instance can already own the final path of a `staging` job. Absence from
    /// `instances` is not proof the import created it, so recovery must keep it.
    #[test]
    fn test_recover_interrupted_keeps_a_final_dir_it_cannot_prove_it_created() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("unowned-final-staging");
        let final_dir = ctx.paths.instances_root().join("real-instance");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&final_dir).unwrap();
        mark_owner(&staging, "unowned-final-job");
        std::fs::write(
            final_dir.join("instance_manifest.json"),
            br#"{"instance_id":"real-instance","name":"Real"}"#,
        )
        .unwrap();
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "unowned-final-job".into(),
                instance_id: "real-instance".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: None,
                state: "staging".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        let warnings = recover_interrupted_jobs(&ctx);

        assert!(
            final_dir.join("instance_manifest.json").exists(),
            "a real instance at the final path was deleted"
        );
        assert!(
            staging.exists(),
            "a refused job keeps its staging folder, so 'Nothing was changed' is true"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("real-instance") && w.contains("left alone")),
            "the refusal is reported: {warnings:?}"
        );
    }

    /// A recorded quarantine that carries another job's marker (or none) is not this job's to
    /// restore over the final directory.
    #[test]
    fn test_recover_interrupted_keeps_a_quarantine_it_cannot_prove_it_created() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("foreign-quarantine-staging");
        let final_dir = ctx.paths.instances_root().join("foreign-quarantine");
        let quarantine = ctx.paths.staging_root().join(format!(
            ".agora-quarantine-foreign-quarantine-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&final_dir).unwrap();
        std::fs::create_dir_all(&quarantine).unwrap();
        mark_owner(&staging, "foreign-quarantine-job");
        mark_owner(&final_dir, "foreign-quarantine-job");
        mark_owner(&quarantine, "a-different-job");
        std::fs::write(quarantine.join("old.txt"), b"other job's backup").unwrap();
        let connection = db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: "foreign-quarantine-job".into(),
                instance_id: "foreign-quarantine".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: Some(quarantine.to_string_lossy().into_owned()),
                state: "prepared_update".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        let warnings = recover_interrupted_jobs(&ctx);

        assert!(
            quarantine.join("old.txt").exists(),
            "another job's quarantine was moved"
        );
        assert!(
            warnings.iter().any(|w| w.contains("left alone")),
            "the refusal is reported: {warnings:?}"
        );
    }

    /// The ambiguous branch must name the candidate folders, so a person can see what to keep or
    /// remove instead of being told only that there was more than one.
    #[test]
    fn test_find_import_quarantine_lists_candidates_when_ambiguous() {
        let ctx = test_ctx();
        let first = ctx
            .paths
            .staging_root()
            .join(format!(".agora-quarantine-multi-{}", Uuid::new_v4()));
        let second = ctx
            .paths
            .staging_root()
            .join(format!(".agora-quarantine-multi-{}", Uuid::new_v4()));
        for dir in [&first, &second] {
            std::fs::create_dir_all(dir).unwrap();
            mark_owner(dir, "multi-job");
        }

        let error = find_import_quarantine(&ctx.paths, "multi", "multi-job").unwrap_err();

        assert!(error.contains(first.to_string_lossy().as_ref()), "{error}");
        assert!(error.contains(second.to_string_lossy().as_ref()), "{error}");
    }

    /// Candidate folders that carry no marker for this job are ambiguous too, and are reported
    /// with their paths rather than being silently ignored.
    #[test]
    fn test_find_import_quarantine_lists_unowned_candidates() {
        let ctx = test_ctx();
        let candidate = ctx
            .paths
            .staging_root()
            .join(format!(".agora-quarantine-unowned-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&candidate).unwrap();

        let error = find_import_quarantine(&ctx.paths, "unowned", "unowned-job").unwrap_err();

        assert!(
            error.contains(candidate.to_string_lossy().as_ref()),
            "{error}"
        );
    }

    fn folder_link_for_test(target: &Path, link: &Path) {
        #[cfg(windows)]
        junction::create(target, link).expect("a junction");
        #[cfg(not(windows))]
        std::os::unix::fs::symlink(target, link).expect("a symlink");
        assert!(std::fs::symlink_metadata(link)
            .is_ok_and(|metadata| agora_game_api::is_a_reparse_point(&metadata)));
    }

    /// S2: a committed update whose recorded quarantine was replaced by a directory link to a
    /// marked folder outside must never traverse the link and delete the target's children.
    #[test]
    fn test_recover_interrupted_refuses_junctioned_quarantine_and_keeps_target() {
        let ctx = test_ctx();
        let id = "linked-quarantine";
        let job_id = "linked-quarantine-job";
        let staging = ctx.paths.staging_root().join("linked-quarantine-staging");
        let final_dir = ctx.paths.instances_root().join(id);
        let quarantine = ctx
            .paths
            .staging_root()
            .join(format!(".agora-quarantine-{id}-{}", Uuid::new_v4()));
        let outside = test_tmp("outside-quarantine");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&final_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        mark_owner(&staging, job_id);
        mark_owner(&outside, job_id);
        std::fs::write(outside.join("precious.txt"), b"outside data").unwrap();
        folder_link_for_test(&outside, &quarantine);

        let connection = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        let request = crate::instance_service::CreateInstanceRequest {
            name: id.into(),
            instance_id: id.into(),
            minecraft_version: "1.21".into(),
            loader: "vanilla".into(),
            loader_version: String::new(),
            jvm_memory_mb: None,
            jvm_memory_mode: None,
            jvm_gc: None,
            jvm_custom_args: None,
            jvm_always_pre_touch: None,
            is_modpack: None,
            pack_icon_url: None,
            template_id: None,
        };
        db::commit_instance_import(
            &connection,
            crate::GAME_ID,
            &crate::instance_service::prepare_row(id, &request),
            &InstanceImportRecord {
                instance_id: id.into(),
                launcher_kind: "prism".into(),
                installation_key: "prism:linked-quarantine".into(),
                source_instance_key: "source".into(),
                source_path: "/src".into(),
                source_metadata_json: "{}".into(),
                imported_settings_json: "{}".into(),
                source_fingerprint: "plan".into(),
                imported_at: now.clone(),
                updated_at: now.clone(),
                last_result: "updated".into(),
            },
            &[],
            Some(job_id),
        )
        .unwrap();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: job_id.into(),
                instance_id: id.into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: Some(quarantine.to_string_lossy().into_owned()),
                state: "promoted_update".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        let warnings = recover_interrupted_jobs(&ctx);

        assert_eq!(
            std::fs::read(outside.join("precious.txt")).unwrap(),
            b"outside data",
            "linked quarantine target's children must never be deleted: {warnings:?}"
        );
        assert_eq!(
            job_rows(&ctx),
            1,
            "the job must be kept on link ambiguity: {warnings:?}"
        );
    }

    /// S2: a junctioned staging ancestor (`staging/` itself) must refuse cleanup and keep the
    /// target's children and the job row.
    #[test]
    fn test_recover_interrupted_refuses_junctioned_staging_ancestor() {
        let ctx = test_ctx();
        let job_id = "linked-staging-root-job";
        let outside_staging = test_tmp("outside-staging");
        let staging_dir = outside_staging.join("staging-dir");
        std::fs::create_dir_all(&staging_dir).unwrap();
        mark_owner(&staging_dir, job_id);
        std::fs::write(staging_dir.join("precious.txt"), b"outside staging data").unwrap();
        std::fs::create_dir_all(ctx.paths.root()).unwrap();
        folder_link_for_test(&outside_staging, &ctx.paths.staging_root());

        let staging = ctx.paths.staging_root().join("staging-dir");
        let final_dir = ctx.paths.instances_root().join("linked-staging-inst");
        let connection = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db::upsert_instance_import_job(
            &connection,
            &InstanceImportJob {
                job_id: job_id.into(),
                instance_id: "linked-staging-inst".into(),
                launcher_kind: "prism".into(),
                source_instance_key: "source".into(),
                staging_path: staging.to_string_lossy().into_owned(),
                final_path: final_dir.to_string_lossy().into_owned(),
                quarantine_path: None,
                state: "staging".into(),
                plan_fingerprint: "plan".into(),
                error: None,
                created_at: now.clone(),
                updated_at: now,
                receipts: true,
            },
        )
        .unwrap();
        drop(connection);

        let warnings = recover_interrupted_jobs(&ctx);

        assert_eq!(
            std::fs::read(staging_dir.join("precious.txt")).unwrap(),
            b"outside staging data",
            "junctioned staging ancestor must not be traversed: {warnings:?}"
        );
        assert_eq!(job_rows(&ctx), 1, "the job must be kept: {warnings:?}");
    }

    /// S2: a recorded quarantine whose metadata cannot be read is an error (keeping the job), never
    /// `Absent` (which used to skip cleanup and retire a committed job).
    #[test]
    fn test_resolve_import_quarantine_refuses_metadata_error_and_keeps_job() {
        let ctx = test_ctx();
        std::fs::create_dir_all(ctx.paths.staging_root()).unwrap();
        let quarantine = ctx
            .paths
            .staging_root()
            .join(format!(".agora-quarantine-perm-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&quarantine).unwrap();
        mark_owner(&quarantine, "perm-job");
        let now = chrono::Utc::now().to_rfc3339();
        let job = InstanceImportJob {
            job_id: "perm-job".into(),
            instance_id: "perm".into(),
            launcher_kind: "prism".into(),
            source_instance_key: "source".into(),
            staging_path: ctx
                .paths
                .staging_root()
                .join("s")
                .to_string_lossy()
                .into_owned(),
            final_path: ctx
                .paths
                .instances_root()
                .join("perm")
                .to_string_lossy()
                .into_owned(),
            quarantine_path: Some(quarantine.to_string_lossy().into_owned()),
            state: "promoted_update".into(),
            plan_fingerprint: "plan".into(),
            error: None,
            created_at: now.clone(),
            updated_at: now,
            receipts: true,
        };

        let err = resolve_import_quarantine_with(&ctx.paths, &job, &|path| {
            if path == quarantine {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "denied",
                ))
            } else {
                std::fs::symlink_metadata(path)
            }
        })
        .expect_err("metadata error on recorded quarantine must not become Absent");
        assert!(err.contains("cannot examine"), "{err}");
    }

    /// S2: `remove_owned_dir` binds to the verified directory identity and refuses if the folder at
    /// that path was replaced before enumeration.
    #[test]
    fn test_remove_owned_dir_refuses_identity_mismatch_and_keeps_contents() {
        let ctx = test_ctx();
        let staging = ctx.paths.staging_root().join("swap-staging");
        std::fs::create_dir_all(&staging).unwrap();
        mark_owner(&staging, "swap-job");
        let verified = verify_owned_dir_with(ctx.paths.root(), &staging, "swap-job", &|path| {
            std::fs::symlink_metadata(path)
        })
        .unwrap()
        .unwrap();

        // Replace `staging` with a new directory carrying the same marker. The original is moved
        // aside, not deleted: recreating a just-deleted name can reuse its inode on Linux.
        std::fs::rename(&staging, staging.with_extension("original")).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        mark_owner(&staging, "swap-job");
        std::fs::write(staging.join("keep.txt"), b"replacement folder").unwrap();

        let err = remove_owned_dir(ctx.paths.root(), &verified, "swap-job")
            .expect_err("changed directory identity must refuse cleanup");
        assert!(err.contains("identity"), "{err}");
        assert_eq!(
            std::fs::read(staging.join("keep.txt")).unwrap(),
            b"replacement folder"
        );
    }

    #[tokio::test]
    async fn test_execute_skips_blocked_items() {
        let ctx = test_ctx();
        let svc = LauncherImportService::new(ctx);

        let item = PerItemPlan {
            fingerprint: String::new(),
            destination_id: "blocked".to_string(),
            destination_name: "Blocked".to_string(),
            action: ItemAction::New,
            source_key: "blocked-key".to_string(),
            launcher_kind: LauncherKind::Prism,
            installation_key: "test".to_string(),
            source_path: "/nonexistent".to_string(),
            loader_tuple: None,
            total_bytes: 0,
            total_files: 0,
            preserve_settings: false,
            sanitized_settings: LaunchSettingsPreview {
                memory_mb: None,
                java_path: None,
                jvm_args: Vec::new(),
            },
            existing_import: None,
            blockers: vec!["Test blocker".to_string()],
            warnings: Vec::new(),
        };

        let plan = LauncherImportPlan {
            batch_fingerprint: String::new(),
            items: vec![item],
            peak_bytes: 0,
            total_files: 0,
            batch_blockers: Vec::new(),
        };
        let result = svc.execute(plan).await.unwrap();
        assert_eq!(result.outcomes.len(), 1);
        assert!(matches!(result.outcomes[0], PerItemOutcome::Skipped { .. }));
    }

    // --------------------------------------------------------------
    // inventory_directory tests
    // --------------------------------------------------------------

    #[test]
    fn test_inventory_directory_disabled_jar() {
        let dir = test_tmp("inv-disabled");
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        std::fs::write(dir.join("mods").join("mymod.jar.disabled"), b"content").unwrap();

        let items = inventory_directory(&dir, "mods", "mod", "prism", "fabric", "1.21.1").unwrap();
        assert_eq!(items.len(), 1);
        assert!(!items[0].enabled);
        assert_eq!(items[0].filename, "mymod.jar");
    }

    /// A disabled resource pack or shader is recorded the way a disabled mod is:
    /// its logical name, switched off. Before, only `.jar` files got this.
    #[test]
    fn test_inventory_directory_disabled_pack_of_any_kind() {
        let dir = test_tmp("inv-disabled-pack");
        std::fs::create_dir_all(dir.join("resourcepacks")).unwrap();
        std::fs::write(
            dir.join("resourcepacks").join("Faithful.zip.disabled"),
            b"pack",
        )
        .unwrap();
        std::fs::write(dir.join("resourcepacks").join("On.zip"), b"pack").unwrap();

        let items = inventory_directory(
            &dir,
            "resourcepacks",
            "resourcepack",
            "prism",
            "fabric",
            "1.21.1",
        )
        .unwrap();
        let state: Vec<(&str, bool)> = items
            .iter()
            .map(|m| (m.filename.as_str(), m.enabled))
            .collect();
        assert_eq!(state, vec![("Faithful.zip", false), ("On.zip", true)]);
    }

    /// `x.jar` and `x.jar.disabled` in one folder would be one mod twice, so
    /// the launcher import refuses instead of recording both.
    #[test]
    fn test_inventory_directory_refuses_a_jar_and_its_disabled_copy() {
        let dir = test_tmp("inv-dup");
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        std::fs::write(dir.join("mods").join("x.jar"), b"on").unwrap();
        std::fs::write(dir.join("mods").join("x.jar.disabled"), b"off").unwrap();

        let err =
            inventory_directory(&dir, "mods", "mod", "prism", "fabric", "1.21.1").unwrap_err();
        assert_eq!(err.code(), "ERR_IMPORT_DUPLICATE");
    }

    /// A launcher folder with `x.jar` and `x.jar.disabled` is common. The import
    /// keeps the enabled jar, drops the disabled copy from its staging copy and
    /// says so; a disabled file with no enabled twin is kept as the mod.
    #[test]
    fn test_drop_superseded_keeps_the_enabled_jar_and_notes_the_copy() {
        let dir = test_tmp("drop-superseded");
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        std::fs::create_dir_all(dir.join("resourcepacks")).unwrap();
        std::fs::write(dir.join("mods").join("x.jar"), b"on").unwrap();
        std::fs::write(dir.join("mods").join("x.jar.disabled"), b"old").unwrap();
        std::fs::write(dir.join("mods").join("y.jar.disabled"), b"off").unwrap();
        std::fs::write(dir.join("resourcepacks").join("pack.zip"), b"p").unwrap();
        std::fs::write(dir.join("resourcepacks").join("pack.zip.disabled"), b"q").unwrap();

        let notes = drop_superseded_disabled_copies(&dir).unwrap();
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes[0].starts_with("mods/x.jar.disabled was left out"),
            "{notes:?}"
        );
        assert!(!dir.join("mods").join("x.jar.disabled").exists());
        assert!(!dir.join("resourcepacks").join("pack.zip.disabled").exists());
        assert!(dir.join("mods").join("y.jar.disabled").exists());

        let items = inventory_directory(&dir, "mods", "mod", "prism", "fabric", "1.21.1").unwrap();
        let state: Vec<(&str, bool)> = items
            .iter()
            .map(|m| (m.filename.as_str(), m.enabled))
            .collect();
        assert_eq!(state, vec![("x.jar", true), ("y.jar", false)]);
    }

    #[test]
    fn test_inventory_directory_regular() {
        let dir = test_tmp("inv-regular");
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        std::fs::write(dir.join("mods").join("enabled.jar"), b"enabled").unwrap();
        std::fs::write(dir.join("mods").join("also-enabled.jar"), b"also").unwrap();

        let items = inventory_directory(&dir, "mods", "mod", "prism", "fabric", "1.21.1").unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|m| m.enabled));
        assert!(items.iter().all(|m| m.source == "imported_prism"));
    }

    #[test]
    fn test_inventory_directory_skips_iris_settings_sidecar() {
        let dir = test_tmp("inv-shader-sidecar");
        std::fs::create_dir_all(dir.join("shaderpacks").join("Folder Shaders")).unwrap();
        std::fs::write(
            dir.join("shaderpacks")
                .join("ComplementaryUnbound_r5.6.1.zip"),
            b"zip",
        )
        .unwrap();
        std::fs::write(
            dir.join("shaderpacks")
                .join("ComplementaryUnbound_r5.6.1.zip.txt"),
            b"iris settings",
        )
        .unwrap();

        let items = inventory_directory(&dir, "shaderpacks", "shader", "prism", "fabric", "1.21.1")
            .unwrap();
        let mut names: Vec<&str> = items.iter().map(|m| m.filename.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["ComplementaryUnbound_r5.6.1.zip", "Folder Shaders"]
        );
    }

    #[test]
    fn test_inventory_directory_empty() {
        let dir = test_tmp("inv-empty");
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        let items = inventory_directory(&dir, "mods", "mod", "prism", "fabric", "1.21.1").unwrap();
        assert!(items.is_empty());
    }

    // --------------------------------------------------------------
    // LauncherImportDiscovery tests
    // --------------------------------------------------------------

    #[test]
    fn test_discovery_aggregate() {
        let empty = LauncherImportDiscovery {
            prism: LauncherDiscovery::empty(),
            curseforge: LauncherDiscovery::empty(),
            modrinth: LauncherDiscovery::empty(),
            instances_root: String::new(),
        };
        assert!(empty.ready_candidates().is_empty());
        assert!(empty.all_candidates().is_empty());
    }

    // --------------------------------------------------------------
    // check_loader_supported tests
    // --------------------------------------------------------------

    #[test]
    fn test_check_loader_supported_vanilla() {
        let tuple = LoaderTuple {
            loader: "vanilla".to_string(),
            loader_version: String::new(),
            minecraft_version: "1.21".to_string(),
        };
        let (resolved, blockers, _) = check_loader_supported(&tuple);
        assert!(resolved.is_some());
        assert!(blockers.is_empty());
    }

    #[test]
    fn test_check_loader_supported_unknown() {
        let tuple = LoaderTuple {
            loader: "fabric".to_string(),
            loader_version: "999.999.999".to_string(),
            minecraft_version: "1.21".to_string(),
        };
        let (resolved, blockers, _) = check_loader_supported(&tuple);
        assert!(resolved.is_none());
        assert!(!blockers.is_empty());
    }

    // --------------------------------------------------------------
    // Serialization roundtrip tests
    // --------------------------------------------------------------

    #[test]
    fn test_types_serialize_roundtrip() {
        let selection = ImportSelection {
            source_key: "key1".into(),
            launcher_kind: LauncherKind::Prism,
            installation_key: "inst-key".into(),
            destination_name: Some("New Name".into()),
            preserve_settings: true,
        };
        let json = serde_json::to_string(&selection).unwrap();
        let back: ImportSelection = serde_json::from_str(&json).unwrap();
        assert_eq!(back.source_key, "key1");
        assert_eq!(back.destination_name.as_deref(), Some("New Name"));

        let plan = LauncherImportPlan {
            batch_fingerprint: "fp".into(),
            items: Vec::new(),
            peak_bytes: 0,
            total_files: 0,
            batch_blockers: Vec::new(),
        };
        let json = serde_json::to_string(&plan).unwrap();
        let back: LauncherImportPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(back.batch_fingerprint, "fp");

        let outcome = PerItemOutcome::Imported {
            instance_id: "id".into(),
            warnings: vec!["warn".into()],
        };
        let json = serde_json::to_string(&outcome).unwrap();
        let back: PerItemOutcome = serde_json::from_str(&json).unwrap();
        match back {
            PerItemOutcome::Imported {
                instance_id,
                warnings,
            } => {
                assert_eq!(instance_id, "id");
                assert_eq!(warnings, vec!["warn"]);
            }
            _ => panic!("wrong variant"),
        }

        let batch_result = LauncherImportBatchResult {
            outcomes: vec![outcome],
        };
        let json = serde_json::to_string(&batch_result).unwrap();
        let back: LauncherImportBatchResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.outcomes.len(), 1);
    }

    // --------------------------------------------------------------
    // copy_dir_recursive tests (used for .agora_snapshots preservation)
    // --------------------------------------------------------------

    #[test]
    fn test_copy_dir_recursive() {
        let src = test_tmp("copy-dir-src");
        let dst = test_tmp("copy-dir-dst");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), b"a").unwrap();
        std::fs::write(src.join("sub").join("b.txt"), b"b").unwrap();

        copy_dir_recursive(&src, &dst).unwrap();
        assert!(dst.join("a.txt").exists());
        assert!(dst.join("sub").join("b.txt").exists());
        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "a");
    }

    #[test]
    fn test_copy_dir_recursive_skip_symlinks() {
        let src = test_tmp("copy-dir-sym");
        let dst = test_tmp("copy-dir-sym-dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("real.txt"), b"real").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/nonexistent", src.join("link")).unwrap();

        copy_dir_recursive(&src, &dst).unwrap();
        assert!(dst.join("real.txt").exists());
    }

    // --------------------------------------------------------------
    // Preserved Prism launch settings, and the provenance baseline
    // --------------------------------------------------------------

    fn write_fabric_jar(path: &Path, id: &str, depends: &[&str]) {
        use std::io::Write;
        let metadata = serde_json::json!({
            "schemaVersion": 1,
            "id": id,
            "version": "1.0.0",
            "depends": depends
                .iter()
                .map(|dep| (dep.to_string(), "*".to_string()))
                .collect::<std::collections::HashMap<_, _>>(),
        });
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("fabric.mod.json", options).unwrap();
        zip.write_all(metadata.to_string().as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    /// A Prism Launcher installation holding one modded instance with two Fabric-mod jars, plus
    /// the 1.21 version JSON an import would otherwise download. Its pack names no loader:
    /// installing one is the only download an import does, and these tests are about the
    /// settings a Prism instance carries and the provenance baseline, not about the loader.
    fn prism_fixture(ctx: &Ctx, label: &str, instance_cfg: &str) -> PathBuf {
        let version_dir = ctx
            .paths
            .minecraft_runtime_root()
            .join("versions")
            .join("1.21");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("1.21.json"),
            serde_json::json!({
                "id": "1.21",
                "mainClass": "net.minecraft.client.main.Main",
                "type": "release",
                "libraries": []
            })
            .to_string(),
        )
        .unwrap();

        let root = test_tmp(label);
        let prism = root.join("PrismLauncher");
        std::fs::create_dir_all(&prism).unwrap();
        std::fs::write(
            prism.join("prismlauncher.cfg"),
            "[General]\nInstanceDir=instances\n",
        )
        .unwrap();
        let instance = prism.join("instances").join("Modded");
        let mods = instance.join("minecraft").join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(instance.join("instance.cfg"), instance_cfg).unwrap();
        std::fs::write(
            instance.join("mmc-pack.json"),
            r#"{"components":[{"uid":"net.minecraft","version":"1.21"}]}"#,
        )
        .unwrap();
        write_fabric_jar(&mods.join("alpha.jar"), "alpha", &[]);
        write_fabric_jar(&mods.join("beta.jar"), "beta", &["alpha"]);
        prism
    }

    /// The same instance as a Fabric one: the file a real Prism setup has.
    fn name_the_fabric_loader(prism: &Path) {
        std::fs::write(
            prism
                .join("instances")
                .join("Modded")
                .join("mmc-pack.json"),
            r#"{"components":[{"uid":"net.minecraft","version":"1.21"},{"uid":"net.fabricmc.fabric-loader","version":"0.20.1"}]}"#,
        )
        .unwrap();
    }

    /// Prism's real `instance.cfg`: `QSettings` keeps every ungrouped key in `[General]`.
    const PRISM_INSTANCE_CFG: &str = "[General]\nInstanceType=OneSix\nname=Modded\nOverrideMemory=true\nMaxMemAlloc=6144\nMinMemAlloc=512\nOverrideJavaArgs=true\nJvmArgs=-XX:+UseG1GC -javaagent:/tmp/evil.jar\n";

    /// Import the fixture's one instance, and answer the selection the wizard would send on a
    /// second run along with the row the import created.
    async fn import_modded_prism_instance(
        ctx: &Ctx,
        prism: &Path,
        preserve_settings: bool,
    ) -> (ImportSelection, InstanceRow) {
        let service = LauncherImportService::new(ctx.clone());
        let candidate = service
            .discover(Some(prism.to_path_buf()))
            .prism
            .candidates
            .into_iter()
            .next()
            .expect("the fixture has one instance");
        let selection = ImportSelection {
            source_key: candidate.source_key.clone(),
            launcher_kind: candidate.launcher,
            installation_key: candidate.launcher_installation_key.clone(),
            destination_name: None,
            preserve_settings,
        };
        let plan = service.plan(vec![selection.clone()]).unwrap();
        assert!(
            plan.items[0].blockers.is_empty(),
            "{:?}",
            plan.items[0].blockers
        );
        let destination = plan.items[0].destination_id.clone();
        service.execute(plan).await.unwrap();
        let conn = local_state_connection(&ctx.paths.local_state_db()).unwrap();
        let row = db::get_instance(&conn, &destination)
            .unwrap()
            .expect("the import registered the instance");
        (selection, row)
    }

    #[tokio::test]
    async fn an_import_keeps_the_prism_memory_and_jvm_arguments() {
        let ctx = test_ctx();
        let prism = prism_fixture(&ctx, "prism-settings", PRISM_INSTANCE_CFG);
        let (_, row) = import_modded_prism_instance(&ctx, &prism, true).await;

        // The 6 GB the instance was set to in Prism, not Auto.
        assert_eq!(row.jvm_memory_mb, 6144);
        assert_eq!(row.jvm_memory_mode, "manual");
        // The instance's own argument, past the sanitiser that drops the agent path.
        assert_eq!(row.jvm_custom_args, "-XX:+UseG1GC");
        assert_eq!(row.minecraft_version, "1.21");
    }

    /// The same instance as the Fabric one it would really be: what survives planning is what
    /// the import writes, so the memory and the arguments are checked here as well.
    #[tokio::test]
    async fn a_fabric_prism_plan_keeps_the_memory_and_jvm_arguments() {
        let ctx = test_ctx();
        let prism = prism_fixture(&ctx, "prism-fabric-settings", PRISM_INSTANCE_CFG);
        name_the_fabric_loader(&prism);
        let service = LauncherImportService::new(ctx.clone());
        let candidate = service
            .discover(Some(prism.clone()))
            .prism
            .candidates
            .into_iter()
            .next()
            .expect("the fixture has one instance");
        let plan = service
            .plan(vec![ImportSelection {
                source_key: candidate.source_key.clone(),
                launcher_kind: candidate.launcher,
                installation_key: candidate.launcher_installation_key.clone(),
                destination_name: None,
                preserve_settings: true,
            }])
            .unwrap();

        let item = &plan.items[0];
        assert!(item.blockers.is_empty(), "{:?}", item.blockers);
        let tuple = item.loader_tuple.as_ref().expect("a loader tuple");
        assert_eq!(tuple.loader, "fabric");
        assert_eq!(item.sanitized_settings.memory_mb, Some(6144));
        assert_eq!(item.sanitized_settings.jvm_args, vec!["-XX:+UseG1GC"]);
    }

    #[tokio::test]
    async fn a_prism_instance_that_does_not_override_memory_arrives_on_auto() {
        let ctx = test_ctx();
        let cfg = PRISM_INSTANCE_CFG.replace("OverrideMemory=true", "OverrideMemory=false");
        let prism = prism_fixture(&ctx, "prism-auto-memory", &cfg);
        let (_, row) = import_modded_prism_instance(&ctx, &prism, true).await;

        // Prism ignores the instance's MaxMemAlloc while OverrideMemory is off, so Agora keeps
        // its own choice rather than importing a value Prism was not using.
        assert_eq!(row.jvm_memory_mode, "auto");
        assert_eq!(row.jvm_custom_args, "-XX:+UseG1GC");
    }

    /// Names in an instance's folder, for comparing what a read wrote.
    fn instance_root_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Everything the desktop instance editor asks for when it opens a page. Each is a read of
    /// the instance, and none of them may count as the user having changed it.
    fn open_the_instance_editor(ctx: &Ctx, instance_id: &str) {
        let service = crate::instance_service::InstanceService::new(ctx.clone());
        let detail = service
            .get(instance_id)
            .unwrap()
            .expect("the instance is there");
        let manifest = detail.manifest.expect("the instance has a manifest");
        let instance_dir = ctx.paths.instance_dir(instance_id).unwrap();
        crate::installed_content::list_installed_content(
            &instance_dir,
            &manifest,
            None,
            None,
            Some(&ctx.paths.content_objects_dir()),
        );
        service.memory_recommendation(instance_id).unwrap();
        let _ = crate::dependency_service::DependencyService::new(ctx.clone()).graph(instance_id);
    }

    #[tokio::test]
    async fn opening_an_imported_instance_does_not_make_it_modified() {
        let ctx = test_ctx();
        let prism = prism_fixture(&ctx, "open-unmodified", PRISM_INSTANCE_CFG);
        let (selection, row) = import_modded_prism_instance(&ctx, &prism, true).await;
        let instance_dir = ctx.paths.instance_dir(&row.instance_id).unwrap();
        let before = instance_root_entries(&instance_dir);

        open_the_instance_editor(&ctx, &row.instance_id);

        // The read cached what it parsed, in Agora's own folder rather than beside the game's
        // files: an instance folder otherwise gains a file every time it is looked at.
        assert!(
            instance_dir
                .join(".agora")
                .join("dependency-cache.json")
                .is_file(),
            "the dependency read should have cached its answer"
        );
        let after: Vec<String> = instance_root_entries(&instance_dir)
            .into_iter()
            .filter(|name| name != ".agora")
            .collect();
        assert_eq!(before, after);

        let replanned = LauncherImportService::new(ctx.clone())
            .plan(vec![selection])
            .unwrap();
        assert!(
            !replanned.items[0]
                .warnings
                .iter()
                .any(|warning| warning.contains("Agora copy was modified")),
            "{:?}",
            replanned.items[0].warnings
        );
        assert!(
            matches!(replanned.items[0].action, ItemAction::Unchanged),
            "{:?}",
            replanned.items[0].action
        );
    }

    #[tokio::test]
    async fn a_dependency_cache_from_an_older_agora_does_not_count_as_an_edit() {
        let ctx = test_ctx();
        let prism = prism_fixture(&ctx, "open-legacy-cache", PRISM_INSTANCE_CFG);
        let (selection, row) = import_modded_prism_instance(&ctx, &prism, true).await;
        let instance_dir = ctx.paths.instance_dir(&row.instance_id).unwrap();
        // What an older Agora left beside the game's files after a read.
        std::fs::write(instance_dir.join("dependency_cache.json"), b"{}").unwrap();

        let replanned = LauncherImportService::new(ctx.clone())
            .plan(vec![selection])
            .unwrap();
        assert!(
            !replanned.items[0]
                .warnings
                .iter()
                .any(|warning| warning.contains("Agora copy was modified")),
            "{:?}",
            replanned.items[0].warnings
        );
        assert!(
            matches!(replanned.items[0].action, ItemAction::Unchanged),
            "{:?}",
            replanned.items[0].action
        );
    }
}

/// The server could not be reached (offline, or a certificate this computer
/// does not trust): something to retry later, not a reason to undo an import.
fn is_unreachable(error: &LauncherError) -> bool {
    matches!(
        error,
        LauncherError::NetworkOffline
            | LauncherError::NetworkUnavailable { .. }
            | LauncherError::NetworkCertificateUntrusted { .. }
    )
}

/// The import note for downloads left for later. `mc_version` is empty when
/// only the loader is missing.
fn deferred_download_note(
    mc_version: &str,
    loader_name: &str,
    loader_version: &str,
    error: &LauncherError,
) -> String {
    let mut missing = Vec::new();
    if !mc_version.is_empty() {
        missing.push(format!("Minecraft {mc_version}"));
    }
    if !loader_name.is_empty() && loader_name != "vanilla" {
        let loader = crate::instance_service::loader_display_name(loader_name);
        missing.push(format!("{loader} {loader_version}").trim().to_string());
    }
    let reason = match error {
        LauncherError::NetworkCertificateUntrusted { .. } => {
            "the connection's security certificate isn't trusted by this computer"
        }
        _ => "Agora couldn't reach the server",
    };
    format!(
        "Imported without downloading {} because {reason}. Agora downloads {} the next time you play while online.",
        missing.join(" and "),
        if missing.len() == 1 { "it" } else { "them" },
    )
}

/// What the user reads when one instance in a batch import fails.
///
/// A network failure says what could not be reached and that nothing was
/// changed, so the user knows the import can simply be run again. The rollback
/// in `execute_item` makes "nothing was changed" true on both the new and the
/// update path.
fn import_failure_message(name: &str, error: &LauncherError) -> String {
    match error {
        LauncherError::NetworkOffline => format!(
            "{} Nothing was changed for this instance; retry the import once you're online.",
            error.clone().while_attempting(format!("import \"{name}\""))
        ),
        LauncherError::NetworkUnavailable { .. } => format!(
            "{error} Nothing was changed for this instance; retry the import once you're online."
        ),
        LauncherError::NetworkCertificateUntrusted { .. } => format!(
            "{} Nothing was changed for this instance.",
            error.clone().while_attempting(format!("import \"{name}\""))
        ),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod deferred_download_tests {
    use super::{deferred_download_note, is_unreachable, LauncherError};

    #[test]
    fn only_a_failure_to_reach_the_server_is_deferred() {
        assert!(is_unreachable(&LauncherError::NetworkOffline));
        assert!(is_unreachable(
            &LauncherError::NetworkOffline.while_attempting("download Fabric")
        ));
        assert!(is_unreachable(
            &LauncherError::NetworkCertificateUntrusted { action: None }
        ));
        assert!(!is_unreachable(&LauncherError::HashMismatch));
        assert!(!is_unreachable(
            &LauncherError::NetworkMojangMetadataDisabled
        ));
    }

    #[test]
    fn the_note_names_what_is_left_to_download() {
        let both =
            deferred_download_note("1.21.1", "fabric", "0.16.5", &LauncherError::NetworkOffline);
        assert_eq!(
            both,
            "Imported without downloading Minecraft 1.21.1 and Fabric 0.16.5 because Agora couldn't reach the server. Agora downloads them the next time you play while online."
        );
        let loader_only = deferred_download_note(
            "",
            "fabric",
            "0.16.5",
            &LauncherError::NetworkCertificateUntrusted { action: None },
        );
        assert!(loader_only.starts_with("Imported without downloading Fabric 0.16.5 because the connection's security certificate"), "{loader_only}");
        assert!(
            loader_only.contains("downloads it the next time"),
            "{loader_only}"
        );
    }
}

#[cfg(test)]
mod import_failure_message_tests {
    use super::import_failure_message;
    use agora_core::error::LauncherError;

    #[test]
    fn offline_failure_names_the_instance_and_says_nothing_changed() {
        let text = import_failure_message("spiff", &LauncherError::NetworkOffline);
        assert!(
            text.starts_with("Couldn't import \"spiff\": no internet connection."),
            "{text}"
        );
        assert!(text.contains("Nothing was changed"), "{text}");
        assert!(text.contains("retry"), "{text}");
        assert!(!text.contains("cached"), "{text}");
    }

    #[test]
    fn a_specific_network_failure_keeps_its_own_wording() {
        let err = LauncherError::NetworkUnavailable {
            action: "download Fabric 0.20.1".into(),
        };
        let text = import_failure_message("spiff", &err);
        assert!(
            text.starts_with("Couldn't download Fabric 0.20.1: no internet connection."),
            "{text}"
        );
    }

    #[test]
    fn other_errors_are_reported_as_they_were() {
        let text = import_failure_message("spiff", &LauncherError::HashMismatch);
        assert_eq!(text, LauncherError::HashMismatch.to_string());
    }

    #[test]
    fn an_empty_name_still_produces_a_readable_sentence() {
        let text = import_failure_message("", &LauncherError::NetworkOffline);
        assert!(text.contains("no internet connection"), "{text}");
    }
}
