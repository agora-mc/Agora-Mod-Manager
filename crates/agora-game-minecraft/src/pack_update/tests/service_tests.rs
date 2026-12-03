use super::*;
use crate::pack_planner::{Decision, ReviewChoices};
use crate::pack_service::{PackOperation, PackService};

const CONFIG: &str = "config/merged.toml";
const JAR: &str = "mods/personal.jar";

pub(super) fn fixture() -> (TempDir, Ctx, PathBuf) {
    let root = TempDir::new().unwrap();
    let ctx = crate::testing_context(root.path().to_path_buf());
    init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    seed_instance_row(&ctx.db().unwrap(), "inst");
    let dir = ctx.paths.instance_dir("inst").unwrap();
    write_manifest(&dir, "inst");
    pack_state::write_unpublished(&dir, &pack_state::PackState::default()).unwrap();
    (root, ctx, dir)
}

pub(super) fn archive(root: &Path, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
    let paths: Vec<_> = files
        .iter()
        .map(|(p, _)| format!("overrides/{p}"))
        .collect();
    let overrides = paths
        .iter()
        .zip(files)
        .map(|(p, (_, b))| (p.as_str(), *b))
        .collect();
    build_mrpack(root, name, vec![], overrides)
}

pub(super) fn apply(service: &PackService, operation: PackOperation) -> service::PackApplyOutcome {
    let plan = service.plan("inst", operation).unwrap();
    service.apply(&plan, &ReviewChoices::default()).unwrap()
}

pub(super) fn read_state(dir: &Path) -> pack_state::PackState {
    pack_state::read_existing(dir).unwrap().unwrap()
}

#[test]
fn add_reload_remove_round_trips_personal_content_and_edited_config() {
    for after_merge in [false, true] {
        let (root, ctx, dir) = fixture();
        write(&dir, JAR, b"personal jar");
        write(&dir, CONFIG, b"player config");
        let mut manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
        manifest.mods.push(crate::pack_planner::entry_for_artifact(
            JAR,
            &sha2_256_hex(b"personal jar"),
        ));
        helpers::atomic_write_manifest(&dir.join("instance_manifest.json"), &manifest).unwrap();
        let starting_manifest = fs::read(dir.join("instance_manifest.json")).unwrap();
        let starting_state = fs::read(dir.join(pack_state::FILE_NAME)).unwrap();
        let source = archive(
            root.path(),
            "kit",
            &[(JAR, b"personal jar"), (CONFIG, b"pack config")],
        );
        let service = PackService::new(ctx);
        let plan = service.plan("inst", PackOperation::Add(source)).unwrap();
        assert!(plan
            .preview()
            .decisions
            .iter()
            .any(|d| matches!(d, Decision::File { path, .. } if path == CONFIG)));
        let mut choices = ReviewChoices::default();
        choices
            .files
            .insert(CONFIG.into(), Some(sha2_256_hex(b"pack config")));
        let reviewed = service.replan(&plan, &choices).unwrap();
        service.apply(&reviewed, &choices).unwrap();
        assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"pack config");
        let member = read_state(&dir).members[0].member_id.clone();
        if after_merge {
            write(&dir, CONFIG, b"edit after merge");
        }
        drop(service);
        let reopened = PackService::new(crate::testing_context(root.path().to_path_buf()));
        let plan = reopened
            .plan("inst", PackOperation::Remove(member))
            .unwrap();
        if after_merge {
            assert!(plan.preview().decisions.iter().any(|d| matches!(d, Decision::File { path, options, .. } if path == CONFIG && options.contains(&Some(sha2_256_hex(b"player config"))))));
        }
        reopened.apply(&plan, &ReviewChoices::default()).unwrap();
        assert_eq!(fs::read(dir.join(JAR)).unwrap(), b"personal jar");
        let expected: &[u8] = if after_merge {
            b"edit after merge"
        } else {
            b"player config"
        };
        assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), expected);
        assert_eq!(
            fs::read(dir.join("instance_manifest.json")).unwrap(),
            starting_manifest
        );
        assert_eq!(
            fs::read(dir.join(pack_state::FILE_NAME)).unwrap(),
            starting_state
        );
    }
}

#[test]
fn stale_review_refuses_and_new_review_observes_edit() {
    let (root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
    let source = archive(root.path(), "kit", &[(CONFIG, b"pack")]);
    let operation = PackOperation::Add(source);
    let plan = service.plan("inst", operation.clone()).unwrap();
    write(&dir, CONFIG, b"new edit");
    let error = service.apply(&plan, &ReviewChoices::default()).unwrap_err();
    assert_eq!(error.code(), "ERR_PACK_REVIEW_STALE");
    assert_eq!(read_state(&dir).members.len(), 0);
    let plan = service.plan("inst", operation).unwrap();
    assert!(plan.preview().decisions.iter().any(|d| matches!(d, Decision::File { path, default: Some(hash), .. } if path == CONFIG && hash == &sha2_256_hex(b"new edit"))));
}

#[test]
fn local_archive_updates_named_member() {
    let (root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
    apply(
        &service,
        PackOperation::Add(archive(root.path(), "one", &[(CONFIG, b"one")])),
    );
    let original = read_state(&dir).members.remove(0);
    apply(
        &service,
        PackOperation::UpdateFromFile {
            member_id: original.member_id.clone(),
            archive: archive(root.path(), "two", &[(CONFIG, b"two")]),
        },
    );
    let state = read_state(&dir);
    assert_eq!(state.members.len(), 1);
    assert_eq!(state.members[0].member_id, original.member_id);
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"two");
}

#[test]
fn same_path_offers_take_theirs_through_the_service() {
    let (root, ctx, dir) = fixture();
    fs::remove_file(dir.join(pack_state::FILE_NAME)).unwrap();
    stamp_legacy_origin(&dir);
    write(&dir, JAR, b"installed jar");
    let service = PackService::new(ctx);
    let plan = service
        .plan(
            "inst",
            PackOperation::UpdateFromFile {
                member_id: "base".into(),
                archive: archive(root.path(), "next", &[(JAR, b"incoming jar")]),
            },
        )
        .unwrap();
    let installed = sha2_256_hex(b"installed jar");
    let incoming = sha2_256_hex(b"incoming jar");
    assert!(plan.preview().applicable);
    assert!(plan.preview().decisions.iter().any(|d| matches!(d, Decision::PathCollision { path, default: Some(version), options, .. } if path == JAR && version.sha256 == installed && options.iter().any(|option| option.as_ref().is_some_and(|option| option.sha256 == incoming)))));
    let mut leave_absent = ReviewChoices::default();
    leave_absent.paths.insert(JAR.into(), None);
    let absent = service.replan(&plan, &leave_absent).unwrap();
    assert!(absent.preview().applicable);
    assert!(!absent.preview().files.contains_key(JAR));
    let mut take = ReviewChoices::default();
    take.files.insert(JAR.into(), Some(incoming));
    service.apply(&plan, &take).unwrap();
    assert_eq!(fs::read(dir.join(JAR)).unwrap(), b"incoming jar");
}

#[cfg(windows)]
#[test]
fn case_only_path_collision_defaults_to_the_installed_file() {
    let (root, ctx, dir) = fixture();
    let existing = "mods/Personal.jar";
    write(&dir, existing, b"player");
    let path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&path).unwrap();
    manifest.mods.push(crate::pack_planner::entry_for_artifact(
        existing,
        &sha2_256_hex(b"player"),
    ));
    helpers::atomic_write_manifest(&path, &manifest).unwrap();
    let service = PackService::new(ctx);
    let operation = PackOperation::Add(archive(root.path(), "kit", &[(JAR, b"pack")]));
    let reviewed = service.plan("inst", operation).unwrap();
    assert!(reviewed.preview().decisions.iter().any(|decision| matches!(
        decision, Decision::PathCollision { path, default: Some(version), .. }
        if path == existing && version.sha256 == sha2_256_hex(b"player")
    )));
    service.apply(&reviewed, &ReviewChoices::default()).unwrap();
    assert_eq!(fs::read(dir.join(existing)).unwrap(), b"player");
}

pub(super) fn mod_archive(root: &Path, name: &str, path: &str, bytes: &[u8]) -> PathBuf {
    let sha1 = sha1_hex(bytes);
    let sha512 = sha512_hex(bytes);
    let url = serde_json::json!([format!(
        "https://cdn.modrinth.com/data/project/versions/{name}/artifact.jar"
    )])
    .to_string();
    build_mrpack(
        root,
        name,
        vec![(path, &sha1, &sha512, &url)],
        vec![(path, bytes)],
    )
}

#[test]
fn shared_and_differing_mods_and_files_survive_until_their_last_member() {
    for same in [false, true] {
        for first in [0, 1] {
            let (root, ctx, dir) = fixture();
            let service = PackService::new(ctx);
            let bytes: [&[u8]; 2] = if same {
                [b"first", b"first"]
            } else {
                [b"first", b"second"]
            };
            for (index, bytes) in bytes.iter().enumerate() {
                let name = format!("member-{index}");
                let archive = mod_archive(root.path(), &name, JAR, bytes);
                apply(&service, PackOperation::Add(archive));
            }
            let members = read_state(&dir).members;
            let survivor = 1 - first;
            let plan = service
                .plan(
                    "inst",
                    PackOperation::Remove(members[first].member_id.clone()),
                )
                .unwrap();
            let mut choices = ReviewChoices::default();
            for decision in &plan.preview().decisions {
                if let Decision::Version {
                    identity, options, ..
                } = decision
                {
                    let desired = Some(sha2_256_hex(bytes[survivor]));
                    assert!(options.contains(&desired));
                    choices.versions.insert(identity.clone(), desired);
                }
            }
            service.apply(&plan, &choices).unwrap();
            assert_eq!(fs::read(dir.join(JAR)).unwrap(), bytes[survivor]);
            apply(
                &service,
                PackOperation::Remove(members[survivor].member_id.clone()),
            );
            assert!(!dir.join(JAR).is_file());

            for (index, bytes) in bytes.iter().enumerate() {
                let name = format!("files-{index}");
                apply(
                    &service,
                    PackOperation::Add(archive(root.path(), &name, &[(CONFIG, bytes)])),
                );
            }
            let members = read_state(&dir).members;
            apply(
                &service,
                PackOperation::Remove(members[first].member_id.clone()),
            );
            assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), bytes[survivor]);
            apply(
                &service,
                PackOperation::Remove(members[survivor].member_id.clone()),
            );
            assert!(!dir.join(CONFIG).is_file());
            assert!(displaced_paths_for_test(&dir).is_empty());
        }
    }
}

fn displaced_paths_for_test(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir.join(pack_state::DISPLACED_DIR))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .collect()
}

#[test]
fn member_update_keeps_a_deletion_or_disable() {
    for disabled in [false, true] {
        let (root, ctx, dir) = fixture();
        let service = PackService::new(ctx);
        apply(
            &service,
            PackOperation::Add(mod_archive(root.path(), "old", JAR, b"old")),
        );
        let member = read_state(&dir).members.remove(0);
        if disabled {
            fs::rename(dir.join(JAR), dir.join(format!("{JAR}.disabled"))).unwrap();
        } else {
            fs::remove_file(dir.join(JAR)).unwrap();
        }
        let renamed = "mods/renamed.jar";
        apply(
            &service,
            PackOperation::UpdateFromFile {
                member_id: member.member_id,
                archive: mod_archive(root.path(), "new", renamed, b"new"),
            },
        );
        assert!(!dir.join(JAR).is_file());
        assert!(!dir.join(renamed).is_file());
        if disabled {
            assert_eq!(
                fs::read(dir.join(format!("{renamed}.disabled"))).unwrap(),
                b"new"
            );
        } else {
            assert!(!dir.join(format!("{renamed}.disabled")).is_file());
        }
    }
}

#[test]
fn removing_then_restoring_snapshot_restores_the_preview() {
    let (root, ctx, dir) = fixture();
    write(&dir, CONFIG, b"player");
    let service = PackService::new(ctx.clone());
    let plan = service
        .plan(
            "inst",
            PackOperation::Add(archive(root.path(), "kit", &[(CONFIG, b"kit")])),
        )
        .unwrap();
    let mut take = ReviewChoices::default();
    take.files.insert(CONFIG.into(), Some(sha2_256_hex(b"kit")));
    service.apply(&plan, &take).unwrap();
    let remove = PackOperation::Remove(read_state(&dir).members.remove(0).member_id);
    let before = service.plan("inst", remove.clone()).unwrap();
    let snapshot = service
        .apply(&before, &ReviewChoices::default())
        .unwrap()
        .snapshot_id
        .unwrap();
    SnapshotService::new(ctx)
        .restore("inst", &snapshot)
        .unwrap();
    let after = service.plan("inst", remove).unwrap();
    assert_eq!(before.preview().decisions, after.preview().decisions);
    assert_eq!(before.preview().issues, after.preview().issues);
    assert_eq!(before.preview().files, after.preview().files);
}

#[test]
fn base_removal_requires_detach_and_detach_retains_files() {
    let (_root, ctx, dir) = fixture();
    fs::remove_file(dir.join(pack_state::FILE_NAME)).unwrap();
    stamp_legacy_origin(&dir);
    write(&dir, CONFIG, b"base");
    let files = crate::pack_inventory::collect_pack_inventory(&dir).unwrap();
    replace_instance_pack_files(&ctx.db().unwrap(), "inst", &files).unwrap();
    let service = PackService::new(ctx);
    assert!(service
        .plan("inst", PackOperation::Remove("base".into()))
        .is_err());
    apply(&service, PackOperation::Detach("base".into()));
    assert!(service
        .plan("inst", PackOperation::Remove("base".into()))
        .is_err());
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"base");
    assert!(helpers::read_manifest(&dir.join("instance_manifest.json"))
        .unwrap()
        .pack_origin
        .is_none());
}

#[test]
fn pack_change_recovers_at_every_commit_boundary() {
    let mut boundaries = vec![(Boundary::BeforePlan, false), (Boundary::AfterPlan, false)];
    boundaries.extend((1..=7).map(|n| (Boundary::AfterMove(n), false)));
    boundaries.extend([
        (Boundary::AfterReceipt, true),
        (Boundary::AfterCommit, true),
    ]);
    boundaries.extend((1..=3).map(|n| (Boundary::AfterCleanup(n), true)));
    for (boundary, committed) in boundaries {
        let (root, ctx, dir) = fixture();
        write(&dir, JAR, b"personal jar");
        write(&dir, CONFIG, b"player config");
        let path = dir.join("instance_manifest.json");
        let mut manifest = helpers::read_manifest(&path).unwrap();
        manifest.mods.push(crate::pack_planner::entry_for_artifact(
            JAR,
            &sha2_256_hex(b"personal jar"),
        ));
        helpers::atomic_write_manifest(&path, &manifest).unwrap();
        let old = fs::read(&path).unwrap();
        let sidecar = fs::read(dir.join(pack_state::FILE_NAME)).unwrap();
        let service = PackService::new(ctx.clone());
        let source = archive(
            root.path(),
            "kit",
            &[(JAR, b"personal jar"), (CONFIG, b"pack config")],
        );
        let plan = service.plan("inst", PackOperation::Add(source)).unwrap();
        let mut choices = ReviewChoices::default();
        choices
            .files
            .insert(CONFIG.into(), Some(sha2_256_hex(b"pack config")));
        PACK_UPDATE_TEST_CRASH.with(|slot| slot.set(Some(boundary)));
        assert!(service.apply(&plan, &choices).is_err(), "{boundary:?}");
        assert!(PACK_UPDATE_TEST_CRASH.with(|slot| slot.get().is_none()));
        let recovered = recover_with_receipts(&ctx.lock_manager, "inst", &dir, &ctx.db().unwrap());
        assert_eq!(recovered.len(), 1, "{boundary:?}: {recovered:?}");
        if committed {
            assert!(
                matches!(recovered[0], StagedRecovery::Finished { .. }),
                "{boundary:?}"
            );
            assert_eq!(read_state(&dir).members.len(), 1);
            assert!(helpers::read_manifest(&path).unwrap().mods[0].pack_managed);
            assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"pack config");
            assert_eq!(
                fs::read(
                    dir.join(pack_state::DISPLACED_DIR)
                        .join(sha2_256_hex(b"player config"))
                )
                .unwrap(),
                b"player config"
            );
        } else {
            assert!(
                matches!(recovered[0], StagedRecovery::RolledBack { .. }),
                "{boundary:?}"
            );
            assert_eq!(fs::read(&path).unwrap(), old);
            assert_eq!(fs::read(dir.join(pack_state::FILE_NAME)).unwrap(), sidecar);
            assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"player config");
            assert!(displaced_paths_for_test(&dir).is_empty());
        }
    }
}

#[test]
fn update_all_replaces_deployed_and_shadowed_member_files_together() {
    let (root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
    for (name, bytes) in [("a", b"a".as_slice()), ("b", b"b".as_slice())] {
        apply(
            &service,
            PackOperation::Add(archive(root.path(), name, &[(CONFIG, bytes)])),
        );
    }
    let old = read_state(&dir).members;
    apply(
        &service,
        PackOperation::Update(vec![
            service::MemberUpdate {
                member_id: old[0].member_id.clone(),
                archive: archive(root.path(), "a2", &[(CONFIG, b"a2")]),
            },
            service::MemberUpdate {
                member_id: old[1].member_id.clone(),
                archive: archive(root.path(), "b2", &[(CONFIG, b"b2")]),
            },
        ]),
    );
    let updated = read_state(&dir);
    assert_eq!(updated.members[0].baseline[0].sha256, sha2_256_hex(b"a2"));
    assert_eq!(updated.members[1].baseline[0].sha256, sha2_256_hex(b"b2"));
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"a2");
    apply(&service, PackOperation::Remove(old[0].member_id.clone()));
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"b2");
}

#[test]
fn an_initially_absent_sidecar_is_removed_when_pack_free_again() {
    let (root, ctx, dir) = fixture();
    fs::remove_file(dir.join(pack_state::FILE_NAME)).unwrap();
    let service = PackService::new(ctx);
    apply(
        &service,
        PackOperation::Add(archive(root.path(), "a", &[(CONFIG, b"a")])),
    );
    let id = read_state(&dir).members.remove(0).member_id;
    apply(&service, PackOperation::Remove(id));
    assert!(!dir.join(pack_state::FILE_NAME).is_file());
    assert!(!dir.join(CONFIG).is_file());
}

#[test]
fn snapshot_setting_skips_the_undo_point() {
    use agora_game_api::GameHost;
    let (root, ctx, dir) = fixture();
    ctx.set_setting(
        "snapshot_before_pack_changes",
        &serde_json::Value::Bool(false),
    )
    .unwrap();
    let service = PackService::new(ctx);
    let result = apply(
        &service,
        PackOperation::Add(archive(root.path(), "a", &[(CONFIG, b"a")])),
    );
    assert!(result.snapshot_id.is_none());
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"a");
}

#[tokio::test]
async fn export_includes_displaced_bytes_only_on_request() {
    use crate::export_service::{export_instance_pack_with_options, PackExportOptions};
    let (root, _ctx, dir) = fixture();
    let hash = sha2_256_hex(b"player bytes");
    let entry = format!("{}/{hash}", pack_state::DISPLACED_DIR);
    write(&dir, &entry, b"player bytes");
    let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
    for include_displaced in [false, true] {
        let output = root.path().join("test.mrpack");
        export_instance_pack_with_options(
            &dir,
            &manifest,
            &output,
            "mrpack",
            &Default::default(),
            PackExportOptions { include_displaced },
        )
        .await
        .unwrap();
        let mut zip = zip::ZipArchive::new(fs::File::open(output).unwrap()).unwrap();
        assert_eq!(zip.by_name(&entry).is_ok(), include_displaced);
    }
}
