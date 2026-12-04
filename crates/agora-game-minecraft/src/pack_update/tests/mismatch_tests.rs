use super::*;
use crate::migration_report::{ModrinthChecker, SupportInfo, TargetBuildInfo};
use crate::pack_planner::{Issue, PinMismatchChoice};
use crate::version_migration::{ArtifactFetcher, LoaderProvisioner};
use agora_game_api::GameHost;
use std::sync::{Arc, Mutex};

pub(super) const TARGET_MC: &str = "1.21.4";
pub(super) const NEW_MOD: &[u8] = b"resolved target build";

#[derive(Default)]
pub(super) struct OfflineMigration {
    pub checks: Mutex<Vec<(String, String, String)>>,
    pub provisions: Mutex<Vec<(String, String, String)>>,
}

#[async_trait::async_trait]
impl ModrinthChecker for OfflineMigration {
    async fn check_target_support(
        &self,
        project: &str,
        minecraft: &str,
        loader: &str,
        _: &str,
    ) -> Result<SupportInfo, LauncherError> {
        self.checks
            .lock()
            .unwrap()
            .push((project.into(), minecraft.into(), loader.into()));
        let target_build = (project != "unavailable").then(|| TargetBuildInfo {
            version_id: format!("{project}-{minecraft}"),
            version_number: minecraft.into(),
            filename: format!("{project}-{minecraft}.jar"),
            download_url: format!("https://cdn.modrinth.com/{project}.jar"),
            sha1: Some(sha1_hex(NEW_MOD)),
            sha512: Some(sha512_hex(NEW_MOD)),
            size: Some(NEW_MOD.len() as u64),
            is_prerelease: false,
        });
        Ok(SupportInfo {
            has_target_build: target_build.is_some(),
            last_updated: None,
            target_build,
        })
    }
}

#[async_trait::async_trait]
impl ArtifactFetcher for OfflineMigration {
    async fn fetch(&self, _: &str) -> Result<Vec<u8>, LauncherError> {
        Ok(NEW_MOD.to_vec())
    }
}

#[async_trait::async_trait]
impl LoaderProvisioner for OfflineMigration {
    async fn ensure_loader(
        &self,
        loader: &str,
        minecraft: &str,
        version: &str,
    ) -> Result<(), LauncherError> {
        self.provisions
            .lock()
            .unwrap()
            .push((loader.into(), minecraft.into(), version.into()));
        Ok(())
    }
}

pub(super) fn offline_service(ctx: &Ctx, offline: &Arc<OfflineMigration>) -> PackService {
    PackService::new(ctx.clone()).with_migration_services(
        offline.clone(),
        offline.clone(),
        offline.clone(),
    )
}

pub(super) fn pinned_archive(root: &Path, name: &str, loader: &str) -> PathBuf {
    build_mrpack_with_dependencies(
        root,
        name,
        vec![],
        vec![("overrides/config/merged.toml", b"pack")],
        Some(serde_json::json!({ "minecraft": TARGET_MC, "fabric-loader": loader })),
    )
}

fn adaptable_archive(root: &Path, name: &str, minecraft: &str, body: &[u8]) -> PathBuf {
    let sha1 = sha1_hex(body);
    let sha512 = sha512_hex(body);
    build_mrpack_with_dependencies(
        root,
        name,
        vec![
            (
                "mods/portable.jar",
                &sha1,
                &sha512,
                r#"["https://cdn.modrinth.com/data/portable/versions/v/portable.jar"]"#,
            ),
            (
                "mods/missing.jar",
                &sha1,
                &sha512,
                r#"["https://cdn.modrinth.com/data/unavailable/versions/v/missing.jar"]"#,
            ),
        ],
        vec![
            ("mods/portable.jar", body),
            ("mods/missing.jar", body),
            ("overrides/config/merged.toml", body),
        ],
        Some(serde_json::json!({ "minecraft": minecraft, "fabric-loader": "0.15.0" })),
    )
}

#[test]
fn adapt_and_update_resolve_for_adapted_to_and_report_unavailable_mods() {
    let (root, ctx, dir) = fixture();
    let offline = Arc::new(OfflineMigration::default());
    let service = offline_service(&ctx, &offline);
    let archive = adaptable_archive(root.path(), "original", TARGET_MC, b"original jars");
    let unresolved = service.plan("inst", PackOperation::Add(archive)).unwrap();
    assert!(!unresolved.preview().applicable);
    assert!(offline.checks.lock().unwrap().is_empty());
    let adapted = service
        .replan(
            &unresolved,
            &ReviewChoices {
                pin_mismatch: Some(PinMismatchChoice::Adapt),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        adapted.preview().applicable,
        "{:?}",
        adapted.preview().issues
    );
    assert!(adapted.preview().issues.iter().any(|issue| matches!(
        issue, Issue::AdaptationUnavailable { path, .. } if path == "mods/missing.jar"
    )));
    assert!(!adapted.preview().files.contains_key("mods/missing.jar"));
    service.apply(&adapted).unwrap();
    assert_eq!(
        fs::read(dir.join("mods/portable-1.21.jar")).unwrap(),
        NEW_MOD
    );
    assert!(!dir.join("mods/portable.jar").exists());
    assert!(!dir.join("mods/missing.jar").exists());
    let member = read_state(&dir).members.remove(0);
    assert_eq!(member.pins.minecraft.as_deref(), Some(TARGET_MC));
    assert_eq!(
        member.adapted_to.as_ref().unwrap().minecraft.as_deref(),
        Some("1.21")
    );

    offline.checks.lock().unwrap().clear();
    let archive = adaptable_archive(root.path(), "update", "1.21.5", b"updated jars");
    let reviewed = service
        .plan(
            "inst",
            PackOperation::UpdateFromFile {
                member_id: member.member_id,
                archive,
            },
        )
        .unwrap();
    assert!(
        reviewed.preview().applicable,
        "{:?}",
        reviewed.preview().issues
    );
    service.apply(&reviewed).unwrap();
    let updated = read_state(&dir).members.remove(0);
    assert_eq!(updated.pins.minecraft.as_deref(), Some("1.21.5"));
    assert_eq!(updated.adapted_to, member.adapted_to);
    assert!(offline
        .checks
        .lock()
        .unwrap()
        .iter()
        .any(|(project, mc, loader)| {
            project == "portable" && mc == "1.21" && loader == "fabric"
        }));
    assert!(offline
        .checks
        .lock()
        .unwrap()
        .iter()
        .all(|(_, mc, _)| mc == "1.21"));
}

pub(super) fn migration_review(
    service: &PackService,
    archive: PathBuf,
    allow_broken: bool,
) -> service::ReviewedPackPlan {
    let unresolved = service.plan("inst", PackOperation::Add(archive)).unwrap();
    service
        .replan(
            &unresolved,
            &ReviewChoices {
                pin_mismatch: Some(PinMismatchChoice::Migrate),
                apply_anyway: allow_broken,
                ..Default::default()
            },
        )
        .unwrap()
}

pub(super) fn target_loader() -> String {
    crate::loader_manifests::list_versions("fabric", TARGET_MC)[0]
        .loader_version
        .clone()
}

pub(super) fn assert_runtime(ctx: &Ctx, dir: &Path, minecraft: &str, loader_build: &str) {
    let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
    let row = core_db::get_instance(&ctx.db().unwrap(), "inst")
        .unwrap()
        .unwrap();
    assert_eq!(manifest.minecraft_version, minecraft);
    assert_eq!(manifest.loader_version, loader_build);
    assert_eq!(row.minecraft_version, minecraft);
    assert_eq!(row.loader_version, loader_build);
}

#[test]
fn migrate_reviews_other_pack_pins_and_personal_mods_and_always_takes_snapshot() {
    let (root, ctx, dir) = fixture_with_base();
    ctx.set_setting(
        "snapshot_before_pack_changes",
        &serde_json::Value::Bool(false),
    )
    .unwrap();
    let base = read_state(&dir).members.remove(0);
    write(&dir, JAR, b"personal");
    let mut personal = crate::pack_planner::entry_for_artifact(JAR, &sha2_256_hex(b"personal"));
    personal.modrinth_id = Some("personal".into());
    let manifest_path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    manifest.mods.push(personal);
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();

    let offline = Arc::new(OfflineMigration::default());
    let service = offline_service(&ctx, &offline);
    let loader_build = target_loader();
    let archive = pinned_archive(root.path(), "newer", &loader_build);
    let reviewed = migration_review(&service, archive.clone(), false);
    assert!(!reviewed.preview().applicable);
    assert!(reviewed.preview().issues.iter().any(|issue| matches!(
        issue, Issue::PackPinNotMet { member_id, expected, .. }
            if member_id == &base.member_id && expected == "minecraft=1.21"
    )));
    assert!(offline
        .checks
        .lock()
        .unwrap()
        .iter()
        .any(|(project, mc, _)| { project == "personal" && mc == TARGET_MC }));
    assert_runtime(&ctx, &dir, "1.21", "0.15.0");

    let reviewed = migration_review(&service, archive, true);
    assert!(
        reviewed.preview().applicable,
        "{:?}",
        reviewed.preview().issues
    );
    // The review lists what the whole change writes, the move's own jar swap included: the
    // merge itself is planned on the instance as the move leaves it, which hides that swap.
    let listed: Vec<_> = reviewed
        .preview()
        .changes
        .iter()
        .map(|change| (change.path.as_str(), change.kind))
        .collect();
    use crate::pack_planner::ChangeKind;
    assert!(listed.contains(&(JAR, ChangeKind::Removed)), "{listed:?}");
    assert!(
        listed.contains(&("mods/personal-1.21.4.jar", ChangeKind::Added)),
        "{listed:?}"
    );
    let outcome = service.apply(&reviewed).unwrap();
    assert!(snapshot::snapshot_present(&dir, &outcome.snapshot_id.unwrap()).unwrap());
    assert_runtime(&ctx, &dir, TARGET_MC, &loader_build);
    assert_eq!(read_state(&dir).members.len(), 2);
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"pack");
    assert_eq!(
        fs::read(dir.join("mods/personal-1.21.4.jar")).unwrap(),
        NEW_MOD
    );
    assert!(!dir.join(JAR).exists());
    assert!(offline.provisions.lock().unwrap().contains(&(
        "fabric".into(),
        TARGET_MC.into(),
        loader_build,
    )));
}

#[test]
fn migrate_and_merge_failure_restores_snapshot_and_crash_recovers_at_startup() {
    use super::super::super::test_seams::PackMigrationInterruption;
    for interruption in [
        PackMigrationInterruption::FailMerge,
        PackMigrationInterruption::Crash,
    ] {
        let (root, ctx, dir) = fixture_with_base();
        let offline = Arc::new(OfflineMigration::default());
        let service = offline_service(&ctx, &offline);
        let contested = "config/contested.toml";
        write(&dir, contested, b"personal config");
        let plan = service
            .plan(
                "inst",
                PackOperation::Add(archive(root.path(), "kit", &[(contested, b"kit config")])),
            )
            .unwrap();
        let mut take = ReviewChoices::default();
        take.files
            .insert(contested.into(), Some(sha2_256_hex(b"kit config")));
        service
            .apply(&service.replan(&plan, &take).unwrap())
            .unwrap();
        let displaced = dir
            .join(pack_state::DISPLACED_DIR)
            .join(sha2_256_hex(b"personal config"));
        assert_eq!(fs::read(displaced).unwrap(), b"personal config");
        let contents = InstanceContents::read(&ctx, &dir);
        let snapshots_before = snapshot::list_snapshots(&dir).unwrap().len();
        let loader_build = target_loader();
        let archive = pinned_archive(root.path(), "newer", &loader_build);
        let reviewed = migration_review(&service, archive, true);
        assert!(
            reviewed.preview().applicable,
            "{:?}",
            reviewed.preview().issues
        );
        ctx.test_seams.set_pack_migration_interruption(interruption);
        assert!(service.apply(&reviewed).is_err());
        assert_eq!(ctx.test_seams.pack_migration_interruptions(), 1);
        drop(reviewed);
        drop(service);
        if interruption == PackMigrationInterruption::Crash {
            assert_runtime(&ctx, &dir, TARGET_MC, &loader_build);
        }
        drop(ctx);
        let reopened = crate::testing_context(root.path().to_owned());
        if interruption == PackMigrationInterruption::Crash {
            let recovery = startup_recovery::run_at_startup(&reopened);
            assert!(recovery.warnings.is_empty(), "{:?}", recovery.warnings);
            assert!(!recovery.actions.is_empty());
        }
        assert_eq!(InstanceContents::read(&reopened, &dir), contents);
        assert_eq!(
            snapshot::list_snapshots(&dir).unwrap().len(),
            snapshots_before + 1
        );
    }
}
