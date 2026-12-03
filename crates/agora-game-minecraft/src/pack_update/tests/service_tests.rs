use super::*;
use crate::pack_planner::{Decision, ReviewChoices};
use crate::pack_service::{PackOperation, PackService};

#[path = "mismatch_tests.rs"]
mod mismatch_tests;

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

pub(super) fn fixture_with_base() -> (TempDir, Ctx, PathBuf) {
    let (root, ctx, dir) = fixture();
    let base = archive(
        root.path(),
        "fixture-base",
        &[("config/base.toml", b"base")],
    );
    apply(&PackService::new(ctx.clone()), PackOperation::Add(base));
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
    service.apply(&plan).unwrap()
}

pub(super) fn read_state(dir: &Path) -> pack_state::PackState {
    pack_state::read_existing(dir).unwrap().unwrap()
}

#[test]
fn add_reload_remove_round_trips_personal_content_and_edited_config() {
    for after_merge in [false, true] {
        let (root, ctx, dir) = fixture_with_base();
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
        service.apply(&reviewed).unwrap();
        assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"pack config");
        let member = read_state(&dir).members[1].member_id.clone();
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
        reopened.apply(&plan).unwrap();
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
    let error = service.apply(&plan).unwrap_err();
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
    service
        .apply(&service.replan(&plan, &take).unwrap())
        .unwrap();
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
    service.apply(&reviewed).unwrap();
    assert_eq!(fs::read(dir.join(existing)).unwrap(), b"player");
}

#[test]
fn case_only_config_replacement_keeps_the_installed_spelling() {
    let (root, ctx, dir) = fixture();
    let existing = "config/Merged.toml";
    write(&dir, existing, b"player");
    let service = PackService::new(ctx);
    let plan = service
        .plan(
            "inst",
            PackOperation::Add(archive(root.path(), "kit", &[(CONFIG, b"pack")])),
        )
        .unwrap();
    let mut take = ReviewChoices::default();
    for decision in &plan.preview().decisions {
        if let Decision::File {
            path,
            incoming: Some(incoming),
            ..
        } = decision
        {
            assert_eq!(path, existing);
            take.files.insert(path.clone(), incoming.clone());
        }
    }
    assert_eq!(take.files.len(), 1);
    service
        .apply(&service.replan(&plan, &take).unwrap())
        .unwrap();
    assert_eq!(fs::read(dir.join(existing)).unwrap(), b"pack");
    assert_eq!(
        fs::read_dir(dir.join("config"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name(),
        "Merged.toml"
    );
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
            let (root, ctx, dir) = fixture_with_base();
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
            let members = read_state(&dir).members.split_off(1);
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
            service
                .apply(&service.replan(&plan, &choices).unwrap())
                .unwrap();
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
            let members = read_state(&dir).members.split_off(1);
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
    let (root, ctx, dir) = fixture_with_base();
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
    service
        .apply(&service.replan(&plan, &take).unwrap())
        .unwrap();
    let remove = PackOperation::Remove(read_state(&dir).members.remove(1).member_id);
    let before = service.plan("inst", remove.clone()).unwrap();
    let snapshot = service.apply(&before).unwrap().snapshot_id.unwrap();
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
        let (root, ctx, dir) = fixture_with_base();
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
        assert!(
            service
                .apply(&service.replan(&plan, &choices).unwrap())
                .is_err(),
            "{boundary:?}"
        );
        assert!(PACK_UPDATE_TEST_CRASH.with(|slot| slot.get().is_none()));
        let recovered = recover_with_receipts(&ctx.lock_manager, "inst", &dir, &ctx.db().unwrap());
        assert_eq!(recovered.len(), 1, "{boundary:?}: {recovered:?}");
        if committed {
            assert!(
                matches!(recovered[0], StagedRecovery::Finished { .. }),
                "{boundary:?}"
            );
            assert_eq!(read_state(&dir).members.len(), 2);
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
    let (root, ctx, dir) = fixture_with_base();
    let service = PackService::new(ctx);
    for (name, bytes) in [("a", b"a".as_slice()), ("b", b"b".as_slice())] {
        apply(
            &service,
            PackOperation::Add(archive(root.path(), name, &[(CONFIG, bytes)])),
        );
    }
    let old = read_state(&dir).members.split_off(1);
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
    assert_eq!(updated.members[1].baseline[0].sha256, sha2_256_hex(b"a2"));
    assert_eq!(updated.members[2].baseline[0].sha256, sha2_256_hex(b"b2"));
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"a2");
    apply(&service, PackOperation::Remove(old[0].member_id.clone()));
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"b2");
}

#[test]
fn first_add_registers_a_base_and_requires_detach() {
    let (root, ctx, dir) = fixture();
    fs::remove_file(dir.join(pack_state::FILE_NAME)).unwrap();
    let service = PackService::new(ctx);
    apply(
        &service,
        PackOperation::Add(archive(root.path(), "a", &[(CONFIG, b"a")])),
    );
    let member = read_state(&dir).members.remove(0);
    assert_eq!(member.role, pack_state::PackRole::Base);
    let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
    assert_eq!(manifest.pack_origin.unwrap().pack_name, "a");
    assert!(service
        .plan("inst", PackOperation::Remove(member.member_id.clone()))
        .is_err());
    apply(&service, PackOperation::Detach(member.member_id));
    assert!(read_state(&dir).members.is_empty());
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"a");
}

#[test]
fn slow_fetch_does_not_hold_the_instance_lock() {
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    struct SlowFetch {
        started: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }
    impl PackFileFetcher for SlowFetch {
        fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
            self.started.send(()).unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20))
                .map_err(|e| e.to_string())?;
            Ok(b"slow jar".to_vec())
        }
    }
    let (root, ctx, dir) = fixture();
    let (started_tx, started_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let (other_tx, other_rx) = mpsc::channel();
    let slow = build_mrpack(
        root.path(),
        "slow",
        vec![(
            JAR,
            &sha1_hex(b"slow jar"),
            &sha512_hex(b"slow jar"),
            "[\"https://cdn.modrinth.com/data/project/versions/slow/slow.jar\"]",
        )],
        vec![],
    );
    let fast = archive(root.path(), "fast", &[(CONFIG, b"fast config")]);
    let worker = PackService::new(ctx.clone());
    let pending = std::thread::spawn(move || {
        worker
            .plan_with_fetcher(
                "inst",
                PackOperation::Add(slow),
                &SlowFetch {
                    started: started_tx,
                    resume: Mutex::new(resume_rx),
                },
            )
            .map(|_| ())
            .map_err(|e| e.code())
    });
    started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let other = std::thread::spawn(move || {
        let service = PackService::new(ctx);
        let result = service
            .plan("inst", PackOperation::Add(fast))
            .and_then(|plan| service.apply(&plan));
        other_tx.send(result).unwrap();
    });
    let completed_during_fetch = other_rx.recv_timeout(Duration::from_secs(10));
    resume_tx.send(()).unwrap();
    other.join().unwrap();
    let outcome = completed_during_fetch.expect("another pack operation can complete during fetch");
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(
        pending.join().unwrap().unwrap_err(),
        "ERR_PACK_REVIEW_STALE"
    );
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"fast config");
}

#[test]
fn removing_a_members_version_restores_the_personal_mod_and_manifest() {
    let (root, ctx, dir) = fixture_with_base();
    let old_path = "mods/player-build.jar";
    let new_path = "mods/pack-build.jar";
    write(&dir, old_path, b"player");
    let manifest_path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    let mut entry = crate::pack_planner::entry_for_artifact(old_path, &sha2_256_hex(b"player"));
    entry.modrinth_id = Some("project".into());
    manifest.mods.push(entry);
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();
    let original_manifest = fs::read(&manifest_path).unwrap();
    let service = PackService::new(ctx.clone());
    let pending = service
        .plan(
            "inst",
            PackOperation::Add(mod_archive(root.path(), "replacement", new_path, b"pack")),
        )
        .unwrap();
    let mut take = ReviewChoices::default();
    for decision in &pending.preview().decisions {
        if let Decision::Version {
            identity,
            incoming: Some(incoming),
            ..
        } = decision
        {
            take.versions.insert(identity.clone(), incoming.clone());
        }
    }
    service
        .apply(&service.replan(&pending, &take).unwrap())
        .unwrap();
    assert!(!dir.join(old_path).is_file());
    assert_eq!(fs::read(dir.join(new_path)).unwrap(), b"pack");
    let member = read_state(&dir).members.remove(1);
    let root_path = root.path().to_owned();
    drop(service);
    let reopened = PackService::new(crate::testing_context(root_path));
    apply(&reopened, PackOperation::Remove(member.member_id));
    assert_eq!(fs::read(dir.join(old_path)).unwrap(), b"player");
    assert!(!dir.join(new_path).is_file());
    assert_eq!(fs::read(manifest_path).unwrap(), original_manifest);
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
