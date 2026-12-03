//! Snapshot-backed recovery across two receipt stages under one instance guard.

use super::*;
use crate::{ctx::Ctx, db, helpers, snapshot};
use agora_game_api::RelPath;

const RECORD: &str = ".agora-pack-migration.json";

/// A kept-aside file created by the first child, removed on rollback only while its bytes match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeptAsideRecord {
    pub path: String,
    pub sha256: String,
}

/// The first child publishes this record with its receipt. The last child removes it
/// with its receipt. Recovery settles the child's receipt before looking for the record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotParent {
    instance_id: String,
    snapshot_id: String,
    kept_aside: Vec<KeptAsideRecord>,
}

pub(super) struct ParentRecovery {
    pub(super) snapshot_id: String,
    pub(super) warnings: Vec<String>,
}

impl SnapshotParent {
    pub fn new(instance_id: impl Into<String>, snapshot_id: String) -> Self {
        Self {
            instance_id: instance_id.into(),
            snapshot_id,
            kept_aside: Vec::new(),
        }
    }

    pub(super) fn set_kept_aside(&mut self, kept_aside: Vec<KeptAsideRecord>) {
        self.kept_aside = kept_aside;
    }

    pub fn stage_begin(&self, stage: &mut Stage<'_>) -> LauncherResult<()> {
        stage.attach_parent(self.clone())
    }

    pub fn stage_finish(&self, stage: &mut Stage<'_>) -> LauncherResult<()> {
        let bytes = serde_json::to_vec(self).map_err(|error| refused(error.to_string()))?;
        remove_record(stage, &bytes)
    }

    /// Reverse a failed operation under the guard that committed the first child.
    pub fn rollback(ctx: &Ctx, guard: &InstanceGuard) -> LauncherResult<bool> {
        settle_under_new_guard(ctx, guard).map(|settled| settled.snapshot_parent.is_some())
    }

    pub(super) fn pending(root: &Path) -> bool {
        !matches!(
            agora_game_api::probe(root.join(RECORD)),
            agora_game_api::Probe::Absent
        )
    }

    /// Snapshot ID named by a pending pack-migration parent record, or `None` when absent.
    /// Fails closed on unreadable or malformed records so retention will not evict anything
    /// while a migration record exists.
    pub(crate) fn pending_snapshot_id(root: &Path) -> Result<Option<String>, String> {
        let path = root.join(RECORD);
        match agora_game_api::probe(&path) {
            agora_game_api::Probe::Absent => Ok(None),
            agora_game_api::Probe::CantTell(error) => Err(format!(
                "cannot inspect pack migration record {}: {error}",
                path.display()
            )),
            agora_game_api::Probe::Present(_) => {
                let kind = std::fs::symlink_metadata(&path)
                    .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
                if !kind.is_file() || agora_game_api::is_a_reparse_point(&kind) {
                    return Err(format!("{} is not a plain file", path.display()));
                }
                let bytes = std::fs::read(&path)
                    .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
                let parent: Self = serde_json::from_slice(&bytes).map_err(|error| {
                    format!(
                        "cannot read pack migration record {}: {error}",
                        path.display()
                    )
                })?;
                Ok(Some(parent.snapshot_id))
            }
        }
    }

    pub(super) fn recover(
        guard: &InstanceGuard,
        root: &Path,
        conn: Option<rusqlite::Connection>,
    ) -> LauncherResult<ParentRecovery> {
        let mut conn = conn.ok_or(LauncherError::LocalStateFailed)?;
        let path = root.join(RECORD);
        let kind = std::fs::symlink_metadata(&path).map_err(|error| io(&path, error))?;
        if !kind.is_file() || agora_game_api::is_a_reparse_point(&kind) {
            return Err(refused(format!("{} is not a plain file", path.display())));
        }
        let bytes = std::fs::read(&path).map_err(|error| io(&path, error))?;
        let parent: Self = serde_json::from_slice(&bytes).map_err(|error| {
            refused(format!("Could not read the pack migration record: {error}"))
        })?;
        if parent.instance_id != guard.instance_id() {
            return Err(refused(format!(
                "Pack migration record belongs to instance '{}', not '{}'",
                parent.instance_id,
                guard.instance_id()
            )));
        }
        let scope = snapshot::restore_scope(root, &parent.snapshot_id).map_err(refused)?;
        let scope: Vec<_> = scope.iter().map(String::as_str).collect();
        let outcome =
            snapshot::restore_snapshot(root, &parent.snapshot_id, &scope).map_err(refused)?;
        for note in outcome.notices.iter().chain(outcome.cleanup_warning.iter()) {
            eprintln!("[pack-migration] {note}");
        }

        let manifest = helpers::read_manifest(&root.join("instance_manifest.json"))?;
        let mut stage = Stage::begin_with_receipts(guard, root, &conn)?;
        remove_record(&mut stage, &bytes)?;
        for entry in &parent.kept_aside {
            let aside = RelPath::strict(&entry.path).map_err(|error| refused(error.to_string()))?;
            stage.remove_kept_aside(&aside, &entry.sha256)?;
        }
        let report = stage
            .commit_with_receipt(&mut conn, |tx| {
                let id = guard.instance_id();
                let row = db::get_instance(tx, id)
                    .map_err(|error| refused(error.to_string()))?
                    .ok_or_else(|| {
                        refused(format!("Instance '{id}' is missing from local state"))
                    })?;
                if row.loader != manifest.loader {
                    return Err(refused(format!(
                        "The loader for '{id}' changed during pack migration"
                    )));
                }
                let updated = db::update_instance_versions(
                    tx,
                    id,
                    &row.loader,
                    &row.minecraft_version,
                    &row.loader_version,
                    &manifest.minecraft_version,
                    &manifest.loader_version,
                )
                .map_err(|error| refused(error.to_string()))?;
                if updated != 1 {
                    return Err(refused(format!(
                        "The local state of '{id}' changed during pack migration recovery"
                    )));
                }
                Ok(())
            })
            .map_err(|failure| failure.error)?;
        Ok(ParentRecovery {
            snapshot_id: parent.snapshot_id,
            warnings: report.warnings,
        })
    }
}

pub(super) fn record_path() -> StrictRelPath {
    RelPath::strict(RECORD).expect("fixed pack migration record path")
}

fn remove_record(stage: &mut Stage<'_>, bytes: &[u8]) -> LauncherResult<()> {
    let path = record_path();
    let hash = hex::encode(Sha256::digest(bytes));
    stage.require_reviewed(&path, Some(hash.clone()));
    stage.remove(&path, Expect::Agora(hash))
}
