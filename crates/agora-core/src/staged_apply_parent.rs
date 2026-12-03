//! Snapshot-backed recovery across two receipt stages under one instance guard.

use super::*;
use crate::{ctx::Ctx, db, helpers, snapshot};
use agora_game_api::RelPath;

const RECORD: &str = ".agora-pack-migration.json";

/// The first child publishes this record with its receipt. The last child removes it
/// with its receipt. Recovery settles the child's receipt before looking for the record.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotParent {
    snapshot_id: String,
}

impl SnapshotParent {
    pub fn new(snapshot_id: String) -> Self {
        Self { snapshot_id }
    }

    pub fn stage_begin(&self, stage: &mut Stage<'_>) -> LauncherResult<()> {
        let bytes = serde_json::to_vec(self).map_err(|error| refused(error.to_string()))?;
        stage.write(&record_path(), &bytes, Expect::Absent)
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

    pub(super) fn recover(
        guard: &InstanceGuard,
        root: &Path,
        conn: Option<rusqlite::Connection>,
    ) -> LauncherResult<String> {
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
        stage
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
        Ok(parent.snapshot_id)
    }
}

fn record_path() -> StrictRelPath {
    RelPath::strict(RECORD).expect("fixed pack migration record path")
}

fn remove_record(stage: &mut Stage<'_>, bytes: &[u8]) -> LauncherResult<()> {
    let path = record_path();
    let hash = hex::encode(Sha256::digest(bytes));
    stage.require_reviewed(&path, Some(hash.clone()));
    stage.remove(&path, Expect::Agora(hash))
}
