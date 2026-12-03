//! Durable pack membership and per-member file baselines.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::Path;

use agora_game_api::RelPath;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::db::{list_instance_pack_files, InstancePackFile};
use crate::error::{LauncherError, LauncherResult};
use crate::instance_runtime::InstanceGuard;
use crate::models::{PackOrigin, PackPlatform};
use crate::staged_apply::{Expect, Stage};

pub const FILE_NAME: &str = "agora-packs.json";
pub const DISPLACED_DIR: &str = ".agora-displaced";
pub const FORMAT_VERSION: u32 = 1;
pub const ERR_PACK_STATE_INVALID: &str = "ERR_PACK_STATE_INVALID";
pub const ERR_PACK_STATE_UNSUPPORTED: &str = "ERR_PACK_STATE_UNSUPPORTED";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackState {
    pub format_version: u32,
    pub members: Vec<PackMember>,
    pub overrides: BTreeMap<String, PlayerOverride>,
    pub user_wanted: BTreeSet<String>,
    pub same_mod: Vec<SameModAnswer>,
    pub layers: BTreeMap<String, Vec<FileLayer>>,
    /// Player claims added only to release ownership cleanly when the last
    /// member wanting the artifact leaves.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub temporary_claims: BTreeSet<String>,
    /// Preserve manifest provenance when a different identity takes the path.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub displaced_player_entries: BTreeMap<String, Vec<crate::models::InstalledMod>>,
    /// The player's version before a member deployed a different version of
    /// the same content identity, including its original placement.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub displaced_player_versions: BTreeMap<String, Vec<crate::models::InstalledMod>>,
    /// A previously pack-free instance can return to its absent sidecar.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remove_when_empty: bool,
}

impl Default for PackState {
    fn default() -> Self {
        Self {
            format_version: FORMAT_VERSION,
            members: Vec::new(),
            overrides: BTreeMap::new(),
            user_wanted: BTreeSet::new(),
            same_mod: Vec::new(),
            layers: BTreeMap::new(),
            temporary_claims: BTreeSet::new(),
            displaced_player_entries: BTreeMap::new(),
            displaced_player_versions: BTreeMap::new(),
            remove_when_empty: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackMember {
    pub member_id: String,
    pub role: PackRole,
    pub kit: bool,
    pub source: PackSource,
    pub revision: PackRevision,
    pub pins: PackPins,
    pub adapted_to: Option<PackPins>,
    pub installed_at: String,
    pub baseline: Vec<BaselineFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackRole {
    Base,
    Merged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackSource {
    pub provider: String,
    pub project: Option<String>,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackRevision {
    pub version_id: Option<String>,
    pub version_number: Option<String>,
    pub archive_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackPins {
    pub minecraft: Option<String>,
    pub loader: Option<String>,
    pub loader_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineFile {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Namespace of `project`. Older baselines may omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerOverride {
    pub version_id: String,
    pub declined_members: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentIdentity {
    /// An Agora registry ID, or the unqualified project in an older answer.
    Project(String),
    Sha256(String),
    ProviderProject {
        provider: String,
        project: String,
    },
}

impl ContentIdentity {
    /// Keep the v1 string-keyed player records readable. Qualify external IDs
    /// and hashes so identical strings from different namespaces never alias.
    pub fn record_key(&self) -> String {
        match self {
            Self::Project(project) => project.clone(),
            _ => serde_json::to_string(self).expect("content identity is serializable"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SameModAnswer {
    pub first: ContentIdentity,
    pub second: ContentIdentity,
    pub same: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileLayer {
    pub source: LayerSource,
    pub sha256: String,
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn v1_baselines_accept_unqualified_project_ids_and_write_qualified_ids() {
        let legacy = r#"{"path":"mods/example.jar","sha256":"hash","size":1,"project":"example","version_id":"1"}"#;
        let mut baseline: BaselineFile = serde_json::from_str(legacy).unwrap();
        assert_eq!(baseline.provider, None);
        assert_eq!(serde_json::to_string(&baseline).unwrap(), legacy);
        baseline.provider = Some("example-provider".into());
        let bytes = serde_json::to_vec(&baseline).unwrap();
        assert_eq!(
            serde_json::from_slice::<BaselineFile>(&bytes).unwrap(),
            baseline
        );
    }

    #[test]
    fn player_record_keys_keep_provider_ids_and_hashes_distinct() {
        let registry = ContentIdentity::Project("example".into());
        let external = ContentIdentity::ProviderProject {
            provider: "example-provider".into(),
            project: "example".into(),
        };
        let hash = ContentIdentity::Sha256("example".into());
        assert_eq!(registry.record_key(), "example");
        assert_ne!(external.record_key(), registry.record_key());
        assert_ne!(external.record_key(), hash.record_key());
        assert_eq!(
            serde_json::from_str::<ContentIdentity>(&external.record_key()).unwrap(),
            external
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerSource {
    Member(String),
    Player,
}

impl From<InstancePackFile> for BaselineFile {
    fn from(file: InstancePackFile) -> Self {
        Self {
            path: file.relative_path,
            sha256: file.sha256,
            size: file.size,
            project: None,
            provider: None,
            version_id: None,
        }
    }
}

impl PackMember {
    pub fn inventory(&self) -> Vec<InstancePackFile> {
        self.baseline
            .iter()
            .map(|file| InstancePackFile {
                relative_path: file.path.clone(),
                sha256: file.sha256.clone(),
                size: file.size,
            })
            .collect()
    }

    fn from_origin(member_id: String, origin: &PackOrigin) -> Self {
        let provider = match origin.platform {
            PackPlatform::Modrinth => "modrinth",
            PackPlatform::TechnicSolder => "technic_solder",
            PackPlatform::TechnicZip => "technic_zip",
            PackPlatform::AgoraCurated => "agora_curated",
            PackPlatform::Launcher => "launcher",
            PackPlatform::LocalFile => "local_file",
            PackPlatform::Provider => origin.source_key.as_deref().unwrap_or("provider"),
            PackPlatform::Unknown => "unknown",
        };
        Self {
            member_id,
            role: PackRole::Base,
            kit: false,
            source: PackSource {
                provider: provider.into(),
                project: origin.project_id.clone(),
                display_name: origin.pack_name.clone(),
            },
            revision: PackRevision {
                version_id: origin.version_id.clone(),
                version_number: origin.version_number.clone(),
                archive_sha256: None,
            },
            pins: PackPins {
                minecraft: origin.pack_minecraft_version.clone(),
                loader: origin.pack_loader.clone(),
                loader_version: origin.pack_loader_version.clone(),
            },
            adapted_to: None,
            installed_at: origin.installed_at.clone(),
            baseline: Vec::new(),
        }
    }
}

impl PackState {
    pub fn normalize_hashes(&mut self) {
        fn hash_record(key: &str) -> String {
            key.strip_prefix("sha256:").map_or_else(
                || key.to_owned(),
                |hash| format!("sha256:{}", hash.to_ascii_lowercase()),
            )
        }
        for member in &mut self.members {
            if let Some(hash) = &mut member.revision.archive_sha256 {
                hash.make_ascii_lowercase();
            }
            for file in &mut member.baseline {
                file.sha256.make_ascii_lowercase();
            }
        }
        for layer in self.layers.values_mut().flatten() {
            layer.sha256.make_ascii_lowercase();
        }
        for entry in self
            .displaced_player_entries
            .values_mut()
            .flatten()
            .chain(self.displaced_player_versions.values_mut().flatten())
        {
            entry.sha256.make_ascii_lowercase();
            if let Some(hash) = &mut entry.object_sha256 {
                hash.make_ascii_lowercase();
            }
        }
        for answer in &mut self.same_mod {
            for identity in [&mut answer.first, &mut answer.second] {
                if let ContentIdentity::Sha256(hash) = identity {
                    hash.make_ascii_lowercase();
                }
            }
        }
        self.user_wanted = self
            .user_wanted
            .iter()
            .map(|key| hash_record(key))
            .collect();
        self.temporary_claims = self
            .temporary_claims
            .iter()
            .map(|key| hash_record(key))
            .collect();
        self.overrides = std::mem::take(&mut self.overrides)
            .into_iter()
            .map(|(key, mut value)| {
                value.version_id = hash_record(&value.version_id);
                (hash_record(&key), value)
            })
            .collect();
        self.displaced_player_versions = std::mem::take(&mut self.displaced_player_versions)
            .into_iter()
            .map(|(key, entry)| (hash_record(&key), entry))
            .collect();
    }

    pub fn displaced_hashes(&self) -> impl Iterator<Item = &str> {
        self.layers
            .values()
            .flatten()
            .map(|layer| layer.sha256.as_str())
            .chain(
                self.displaced_player_versions
                    .values()
                    .flatten()
                    .map(|entry| entry.sha256.as_str()),
            )
    }

    pub fn base(&self) -> Option<&PackMember> {
        self.members
            .iter()
            .find(|member| member.role == PackRole::Base)
    }

    pub fn base_mut(&mut self) -> Option<&mut PackMember> {
        self.members
            .iter_mut()
            .find(|member| member.role == PackRole::Base)
    }

    /// Update just the base, retaining its member ID, kit flag and adaptation.
    pub fn set_base(
        &mut self,
        origin: &PackOrigin,
        baseline: Vec<BaselineFile>,
        archive_sha256: Option<String>,
    ) {
        let mut base = PackMember::from_origin(uuid::Uuid::new_v4().to_string(), origin);
        base.baseline = baseline;
        base.revision.archive_sha256 = archive_sha256;
        if let Some(existing) = self.base_mut() {
            base.member_id.clone_from(&existing.member_id);
            base.kit = existing.kit;
            base.adapted_to.clone_from(&existing.adapted_to);
            *existing = base;
        } else {
            self.members.push(base);
        }
    }
}

fn error(code: &str, path: &Path, detail: impl std::fmt::Display) -> LauncherError {
    LauncherError::Generic {
        code: code.into(),
        message: format!("{code}: pack state at '{}' {detail}", path.display()),
    }
}

fn file_present(path: &Path) -> LauncherResult<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !crate::helpers::unsafe_filesystem_entry(path) => Ok(true),
        Ok(_) => Err(error(ERR_PACK_STATE_INVALID, path, "is not a regular file")),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(error(
            ERR_PACK_STATE_INVALID,
            path,
            format_args!("cannot be inspected: {err}"),
        )),
    }
}

fn read_bytes(path: &Path) -> LauncherResult<Option<Vec<u8>>> {
    if !file_present(path)? {
        return Ok(None);
    }
    std::fs::read(path).map(Some).map_err(|err| {
        error(
            ERR_PACK_STATE_INVALID,
            path,
            format_args!("cannot be read: {err}"),
        )
    })
}

/// Read the sidecar. Only an absent file allows callers to consult the legacy baseline.
pub fn read_existing(instance_dir: &Path) -> LauncherResult<Option<PackState>> {
    let path = instance_dir.join(FILE_NAME);
    let Some(bytes) = read_bytes(&path)? else {
        return Ok(None);
    };
    let invalid = |err: serde_json::Error| {
        error(
            ERR_PACK_STATE_INVALID,
            &path,
            format_args!("cannot be parsed: {err}"),
        )
    };
    // Check the version before decoding the shape, which may change in later formats.
    #[derive(Deserialize)]
    struct Version {
        format_version: u64,
    }
    let version = serde_json::from_slice::<Version>(&bytes)
        .map_err(invalid)?
        .format_version;
    if version > u64::from(FORMAT_VERSION) {
        return Err(error(
            ERR_PACK_STATE_UNSUPPORTED,
            &path,
            format_args!(
                "uses format version {version}; this Agora supports version {FORMAT_VERSION}",
            ),
        ));
    }
    let state: PackState = serde_json::from_slice(&bytes).map_err(invalid)?;
    let mut canonical = state.clone();
    canonical.normalize_hashes();
    if canonical != state {
        return Err(error(
            ERR_PACK_STATE_INVALID,
            &path,
            "contains a non-lowercase content hash",
        ));
    }
    validate(&path, &state)?;
    Ok(Some(state))
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate(path: &Path, state: &PackState) -> LauncherResult<()> {
    let mut ids = BTreeSet::new();
    let mut roles = 0;
    if state.format_version != FORMAT_VERSION {
        return Err(error(
            ERR_PACK_STATE_INVALID,
            path,
            format_args!("has an invalid format version {}", state.format_version),
        ));
    }
    for member in &state.members {
        roles += usize::from(member.role == PackRole::Base);
        if roles > 1 || member.member_id.is_empty() || !ids.insert(member.member_id.as_str()) {
            return Err(error(
                ERR_PACK_STATE_INVALID,
                path,
                format_args!(
                    "has invalid or duplicate member identity '{}'",
                    member.member_id
                ),
            ));
        }
        let mut paths = BTreeSet::new();
        for file in &member.baseline {
            let relative = RelPath::strict(file.path.as_str())
                .map_err(|err| error(ERR_PACK_STATE_INVALID, path, err))?;
            if !paths.insert(relative.as_str().to_owned()) {
                return Err(error(
                    ERR_PACK_STATE_INVALID,
                    path,
                    format_args!("has duplicate baseline path '{}'", relative.as_str()),
                ));
            }
        }
    }
    let mut layer_paths = BTreeSet::new();
    for (raw_path, stack) in &state.layers {
        let relative = RelPath::strict(raw_path.as_str())
            .map_err(|err| error(ERR_PACK_STATE_INVALID, path, err))?;
        if !layer_paths.insert(relative.as_str().to_owned()) {
            return Err(error(
                ERR_PACK_STATE_INVALID,
                path,
                format_args!("has duplicate layer path '{}'", relative.as_str()),
            ));
        }
        if stack.is_empty() {
            return Err(error(
                ERR_PACK_STATE_INVALID,
                path,
                format_args!("has empty layer stack for '{}'", relative.as_str()),
            ));
        }
        for layer in stack {
            if !is_sha256_hex(&layer.sha256) {
                return Err(error(
                    ERR_PACK_STATE_INVALID,
                    path,
                    format_args!(
                        "has invalid layer sha256 '{}' for '{}'",
                        layer.sha256,
                        relative.as_str()
                    ),
                ));
            }
            if let LayerSource::Member(member_id) = &layer.source {
                if !ids.contains(member_id.as_str()) {
                    return Err(error(
                        ERR_PACK_STATE_INVALID,
                        path,
                        format_args!(
                            "layer for '{}' references unknown member '{member_id}'",
                            relative.as_str()
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn legacy_state(
    instance_dir: &Path,
    conn: &Connection,
    instance_id: &str,
) -> LauncherResult<PackState> {
    let manifest_path = instance_dir.join("instance_manifest.json");
    match std::fs::symlink_metadata(&manifest_path) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(PackState::default()),
        Err(err) => return Err(error(ERR_PACK_STATE_INVALID, &manifest_path, err)),
    }
    let manifest = crate::helpers::read_manifest(&manifest_path)?;
    let mut state = PackState::default();
    if let Some(origin) = manifest.pack_origin {
        let files =
            list_instance_pack_files(conn, instance_id).map_err(|err| LauncherError::Generic {
                code: "ERR_LOCAL_STATE_FAILED".into(),
                message: format!("Cannot read the legacy pack baseline for '{instance_id}': {err}"),
            })?;
        let mut base = PackMember::from_origin("base".into(), &origin);
        base.baseline = files.into_iter().map(BaselineFile::from).collect();
        state.members.push(base);
    }
    state.normalize_hashes();
    Ok(state)
}

/// Read a pack state, deriving the pre-file representation in memory when needed.
pub fn read_instance(
    instance_dir: &Path,
    conn: &Connection,
    instance_id: &str,
) -> LauncherResult<PackState> {
    match read_existing(instance_dir)? {
        Some(state) => Ok(state),
        None => legacy_state(instance_dir, conn, instance_id),
    }
}

fn encode(path: &Path, state: &PackState) -> LauncherResult<Vec<u8>> {
    let mut state = state.clone();
    state.normalize_hashes();
    validate(path, &state)?;
    serde_json::to_vec_pretty(&state).map_err(|err| error("ERR_PACK_STATE_WRITE", path, err))
}

/// Add pack state to the same staged apply as its files and manifest.
pub fn stage_write(
    stage: &mut Stage,
    instance_dir: &Path,
    state: &PackState,
) -> LauncherResult<()> {
    let path = instance_dir.join(FILE_NAME);
    let bytes = encode(&path, state)?;
    let expect = match read_bytes(&path)? {
        Some(old) if old == bytes => return Ok(()),
        Some(old) => Expect::Agora(format!("{:x}", Sha256::digest(old))),
        None => Expect::Absent,
    };
    let relative =
        RelPath::strict(FILE_NAME).map_err(|err| error("ERR_PACK_STATE_WRITE", &path, err))?;
    stage.write(&relative, &bytes, expect)
}

/// Write to a caller-owned, unpublished directory that travels with its publication journal.
pub fn write_unpublished(dir: &Path, state: &PackState) -> LauncherResult<()> {
    let path = dir.join(FILE_NAME);
    crate::snapshot::atomic_write_pub(&path, &encode(&path, state)?)
        .map_err(|err| error("ERR_PACK_STATE_WRITE", &path, err))
}

/// Before capturing a legacy pack, publish its baseline under the same instance guard.
pub fn materialize_for_snapshot(
    guard: &InstanceGuard,
    instance_dir: &Path,
    conn: &Connection,
    instance_id: &str,
) -> LauncherResult<PackState> {
    if let Some(state) = read_existing(instance_dir)? {
        return Ok(state);
    }
    let state = legacy_state(instance_dir, conn, instance_id)?;
    if state.members.is_empty() {
        return Ok(state);
    }
    let mut stage = Stage::begin(guard, instance_dir)?;
    stage_write(&mut stage, instance_dir, &state)?;
    stage.commit().map_err(|failure| failure.error)?;
    Ok(state)
}

/// Other snapshot writers only need to migrate an actual legacy baseline. In
/// particular, a snapshot can still capture a malformed old manifest for repair
/// when there is no inventory to migrate.
pub fn materialize_legacy_baseline(
    ctx: &crate::ctx::Ctx,
    guard: &InstanceGuard,
    instance_dir: &Path,
) -> LauncherResult<()> {
    let path = instance_dir.join(FILE_NAME);
    if file_present(&path)? {
        return Ok(());
    }
    let instance_id = guard.instance_id();
    let conn = ctx.db().map_err(|_| LauncherError::LocalStateFailed)?;
    if !list_instance_pack_files(&conn, instance_id)
        .map_err(|_| LauncherError::LocalStateFailed)?
        .is_empty()
    {
        materialize_for_snapshot(guard, instance_dir, &conn, instance_id)?;
    }
    Ok(())
}
