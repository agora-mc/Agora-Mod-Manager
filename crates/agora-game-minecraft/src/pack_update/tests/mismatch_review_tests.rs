use super::mismatch_tests::{
    assert_runtime, migration_review, offline_service, pinned_archive, target_loader,
    OfflineMigration, NEW_MOD, TARGET_MC,
};
use super::*;
use crate::pack_planner::PinMismatchChoice;
use crate::pack_service::ReviewedPackPlan;
use backup::{run_backup_retention, BackupRetentionPolicy};
use std::sync::Arc;
use std::time::Duration;

#[test]
fn migrate_and_merge_snapshot_must_be_preserved_and_survive_retention_while_pending() {
    use super::super::super::test_seams::PackMigrationInterruption;

    let (root, ctx, dir) = fixture();
    let offline = Arc::new(OfflineMigration::default());
    let service = offline_service(&ctx, &offline);
    let loader_build = target_loader();
    let archive = pinned_archive(root.path(), "newer", &loader_build);
    let reviewed = migration_review(&service, archive, false);
    assert!(
        reviewed.preview().applicable,
        "{:?}",
        reviewed.preview().issues
    );

    ctx.test_seams
        .set_pack_migration_interruption(PackMigrationInterruption::Crash);
    assert!(service.apply(&reviewed).is_err());
    assert_runtime(&ctx, &dir, TARGET_MC, &loader_build);

    let snapshots = snapshot::list_snapshots(&dir).unwrap();
    assert_eq!(snapshots.len(), 1);
    let recovery_snap = &snapshots[0];

    // Simulate automatic retention and backup retention running while `.agora-pack-migration.json`
    // is still pending on disk.
    for _ in 0..lkg::KEEP_AUTOMATIC_SNAPSHOTS {
        std::thread::sleep(Duration::from_millis(2));
        snapshot::create_snapshot(
            &dir,
            Some("pre-launch"),
            crate::snapshot_scope::prelaunch_tracked_entries(),
        )
        .unwrap();
    }
    lkg::run_retention(&dir).unwrap();
    run_backup_retention(&dir, &BackupRetentionPolicy::keep_last(1)).unwrap();

    assert!(
        snapshot::snapshot_present(&dir, &recovery_snap.id).unwrap(),
        "retention must not evict the pending pack-migrate-merge rollback snapshot"
    );

    let reopened = crate::testing_context(root.path().to_owned());
    let recovery = super::super::super::startup_recovery::run_at_startup(&reopened);
    assert!(recovery.warnings.is_empty(), "{:?}", recovery.warnings);
    assert_runtime(&reopened, &dir, "1.21", "0.15.0");
}

#[test]
fn snapshot_parent_recovery_must_refuse_record_for_another_instance() {
    use super::super::super::test_seams::PackMigrationInterruption;

    let (root, ctx, dir) = fixture();
    write(&dir, "config/inst.toml", b"inst-keep");
    let inst_manifest = fs::read(dir.join("instance_manifest.json")).unwrap();

    // Seed a second instance "other" in the same app root and interrupt a migrate+merge on it.
    seed_instance_row(&ctx.db().unwrap(), "other");
    let other_dir = ctx.paths.instance_dir("other").unwrap();
    write_manifest(&other_dir, "other");
    pack_state::write_unpublished(&other_dir, &pack_state::PackState::default()).unwrap();
    write(&other_dir, "config/other.toml", b"other-only");

    let offline = Arc::new(OfflineMigration::default());
    let service = offline_service(&ctx, &offline);
    let loader_build = target_loader();
    let archive = pinned_archive(root.path(), "newer", &loader_build);
    let unresolved = service.plan("other", PackOperation::Add(archive)).unwrap();
    let reviewed = service
        .replan(
            &unresolved,
            &ReviewChoices {
                pin_mismatch: Some(PinMismatchChoice::Migrate),
                ..Default::default()
            },
        )
        .unwrap();
    ctx.test_seams
        .set_pack_migration_interruption(PackMigrationInterruption::Crash);
    assert!(service.apply(&reviewed).is_err());

    // Copy "other"'s parent record and snapshot manifest into "inst".
    let other_snap = snapshot::list_snapshots(&other_dir).unwrap().remove(0);
    let snap_file = format!("{}.json", other_snap.id);
    fs::create_dir_all(dir.join(".agora_snapshots")).unwrap();
    fs::copy(
        other_dir.join(".agora_snapshots").join(&snap_file),
        dir.join(".agora_snapshots").join(&snap_file),
    )
    .unwrap();
    fs::copy(
        other_dir.join(".agora-pack-migration.json"),
        dir.join(".agora-pack-migration.json"),
    )
    .unwrap();

    let reopened = crate::testing_context(root.path().to_owned());
    let recovery = super::super::super::startup_recovery::run_at_startup(&reopened);

    assert!(
        !recovery.warnings.is_empty(),
        "recovery must refuse a .agora-pack-migration.json record from another instance; actions={:?}",
        recovery.actions
    );
    assert_eq!(
        fs::read(dir.join("config/inst.toml")).unwrap(),
        b"inst-keep",
        "foreign parent record must not wipe out this instance's files"
    );
    assert!(
        !dir.join("config/other.toml").exists(),
        "foreign snapshot must not be restored onto this instance"
    );
    assert_eq!(
        fs::read(dir.join("instance_manifest.json")).unwrap(),
        inst_manifest
    );

    // A record missing `instance_id` (older/incomplete format) must also be refused.
    fs::write(
        dir.join(".agora-pack-migration.json"),
        serde_json::to_vec(&serde_json::json!({ "snapshot_id": other_snap.id })).unwrap(),
    )
    .unwrap();
    let recovery = super::super::super::startup_recovery::run_at_startup(&reopened);
    assert!(
        !recovery.warnings.is_empty(),
        "recovery must refuse a .agora-pack-migration.json record without instance_id"
    );
    assert_eq!(
        fs::read(dir.join("config/inst.toml")).unwrap(),
        b"inst-keep"
    );
    assert!(!dir.join("config/other.toml").exists());
}

fn setup_kept_aside_personal_mod() -> (
    tempfile::TempDir,
    Ctx,
    PathBuf,
    String,
    PackService,
    ReviewedPackPlan,
) {
    let (root, ctx, dir) = fixture_with_base();
    write(&dir, JAR, b"personal-disk");
    let manifest_path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    let mut personal =
        crate::pack_planner::entry_for_artifact(JAR, &sha2_256_hex(b"personal-recorded"));
    personal.modrinth_id = Some("personal".into());
    manifest.mods.push(personal);
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();

    let offline = Arc::new(OfflineMigration::default());
    let service = offline_service(&ctx, &offline);
    let loader_build = target_loader();
    let archive = pinned_archive(root.path(), "newer", &loader_build);
    let reviewed = migration_review(&service, archive, true);
    assert!(
        reviewed.preview().applicable,
        "{:?}",
        reviewed.preview().issues
    );
    (root, ctx, dir, loader_build, service, reviewed)
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found
}

fn recorded_kept_aside_paths(dir: &Path) -> Vec<String> {
    let raw = fs::read(dir.join(".agora-pack-migration.json")).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    value["kept_aside"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["path"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn migrate_and_merge_rollback_must_not_leave_kept_aside_or_manifest_backup_outside_snapshot_scope()
{
    use super::super::super::test_seams::PackMigrationInterruption;

    // 1. A manifest upgrade backup (`instance_manifest.json.v1.bak`) is covered by the snapshot
    //    scope as an absent root and removed on rollback.
    let (root, ctx, dir) = fixture_with_base();
    let manifest_path = dir.join("instance_manifest.json");
    let manifest = helpers::read_manifest(&manifest_path).unwrap();
    let mut value = serde_json::to_value(&manifest).unwrap();
    value["manifest_version"] = serde_json::json!(1);
    fs::write(&manifest_path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

    let offline = Arc::new(OfflineMigration::default());
    let service = offline_service(&ctx, &offline);
    let loader_build = target_loader();
    let archive = pinned_archive(root.path(), "newer", &loader_build);
    let reviewed = migration_review(&service, archive, true);
    assert!(
        reviewed.preview().applicable,
        "{:?}",
        reviewed.preview().issues
    );

    ctx.test_seams
        .set_pack_migration_interruption(PackMigrationInterruption::FailMerge);
    assert!(service.apply(&reviewed).is_err());

    assert_runtime(&ctx, &dir, "1.21", "0.15.0");
    assert!(
        !dir.join("instance_manifest.json.v1.bak").exists(),
        "rolled-back migration must not leave instance_manifest.json.v1.bak behind outside snapshot scope"
    );

    // 2. Migrate+merge with a kept-aside personal mod succeeds when nothing fails.
    let (_root, ctx, dir, loader_build, service, reviewed) = setup_kept_aside_personal_mod();
    let outcome = service.apply(&reviewed).unwrap();
    assert_runtime(&ctx, &dir, TARGET_MC, &loader_build);
    assert!(!dir.join(JAR).exists());
    assert_eq!(
        fs::read(dir.join("mods/personal-1.21.4.jar")).unwrap(),
        NEW_MOD
    );
    assert_eq!(outcome.kept_aside.len(), 1, "{:?}", outcome.kept_aside);
    let aside = &outcome.kept_aside[0];
    assert!(
        aside.starts_with(dir.join(".agora/moved-aside")),
        "{aside:?}"
    );
    assert_eq!(fs::read(aside).unwrap(), b"personal-disk");

    // 3. On FailMerge rollback, the jar is restored in mods/ with its original bytes and no
    //    kept-aside copy is left behind.
    let (_root, ctx, dir, _loader_build, service, reviewed) = setup_kept_aside_personal_mod();
    ctx.test_seams
        .set_pack_migration_interruption(PackMigrationInterruption::FailMerge);
    assert!(service.apply(&reviewed).is_err());
    assert_runtime(&ctx, &dir, "1.21", "0.15.0");
    assert_eq!(fs::read(dir.join(JAR)).unwrap(), b"personal-disk");
    assert!(!dir.join("mods/personal-1.21.4.jar").exists());
    assert!(files_under(&dir.join(".agora/moved-aside")).is_empty());
    assert!(!dir.join(".agora-pack-migration.json").exists());

    // 4. Coverage refuses any uncovered write upfront.
    let ok_writes = vec![JAR.to_string(), "instance_manifest.json".to_string()];
    assert!(PackService::migration_recovery_scope(&ok_writes, [], []).is_ok());
    let extra_uncovered = vec![JAR.to_string(), ".agora/other.json".to_string()];
    assert!(PackService::migration_recovery_scope(&extra_uncovered, [], []).is_err());
    assert!(PackService::migration_recovery_scope(
        &ok_writes,
        [],
        [".agora/moved-aside/mods/personal.jar"],
    )
    .is_err());
}

#[test]
fn migrate_and_merge_startup_recovery_cleans_unmodified_kept_aside_and_warns_when_modified() {
    use super::super::super::test_seams::PackMigrationInterruption;

    // Startup recovery after Crash removes an unmodified kept-aside copy recorded on SnapshotParent.
    let (root, ctx, dir, _loader_build, service, reviewed) = setup_kept_aside_personal_mod();
    ctx.test_seams
        .set_pack_migration_interruption(PackMigrationInterruption::Crash);
    assert!(service.apply(&reviewed).is_err());
    let recorded = recorded_kept_aside_paths(&dir);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    let aside = dir.join(&recorded[0]);
    assert_eq!(fs::read(&aside).unwrap(), b"personal-disk");

    let reopened = crate::testing_context(root.path().to_owned());
    let recovery = super::super::super::startup_recovery::run_at_startup(&reopened);
    assert!(recovery.warnings.is_empty(), "{:?}", recovery.warnings);
    assert_runtime(&reopened, &dir, "1.21", "0.15.0");
    assert_eq!(fs::read(dir.join(JAR)).unwrap(), b"personal-disk");
    assert!(!dir.join("mods/personal-1.21.4.jar").exists());
    assert!(!aside.exists());
    assert!(files_under(&dir.join(".agora/moved-aside")).is_empty());
    assert!(!dir.join(".agora-pack-migration.json").exists());

    // Startup recovery after Crash leaves a modified kept-aside copy in place and emits a warning.
    let (root, ctx, dir, _loader_build, service, reviewed) = setup_kept_aside_personal_mod();
    ctx.test_seams
        .set_pack_migration_interruption(PackMigrationInterruption::Crash);
    assert!(service.apply(&reviewed).is_err());
    let recorded = recorded_kept_aside_paths(&dir);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    let aside = dir.join(&recorded[0]);
    assert_eq!(fs::read(&aside).unwrap(), b"personal-disk");
    fs::write(&aside, b"edited-kept-aside").unwrap();

    let reopened = crate::testing_context(root.path().to_owned());
    let recovery = super::super::super::startup_recovery::run_at_startup(&reopened);
    assert!(
        recovery
            .warnings
            .iter()
            .any(|warning| warning.contains(&recorded[0])),
        "{:?}",
        recovery.warnings
    );
    assert_runtime(&reopened, &dir, "1.21", "0.15.0");
    assert_eq!(fs::read(dir.join(JAR)).unwrap(), b"personal-disk");
    assert!(!dir.join("mods/personal-1.21.4.jar").exists());
    assert_eq!(fs::read(&aside).unwrap(), b"edited-kept-aside");
    assert!(!dir.join(".agora-pack-migration.json").exists());
}
