use super::*;
use crate::pack_planner::{Decision, LocalArchiveChoice, ReviewChoices};
use crate::pack_service::{PackOperation, PackService};

#[path = "catalog_provider_tests.rs"]
mod catalog_provider_tests;
#[path = "catalog_review_tests.rs"]
mod catalog_review_tests;
#[path = "catalog_tests.rs"]
mod catalog_tests;
#[path = "mismatch_review_tests.rs"]
mod mismatch_review_tests;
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
    // An instance created from a pack records its base through the import path
    // (`pack_state::set_base`, `import::finalize_import`), never through
    // `pack add`: a pack added to an existing instance is a merged member.
    let path = "config/base.toml";
    write(&dir, path, b"base");
    let baseline = pack_state::BaselineFile {
        path: path.into(),
        sha256: sha2_256_hex(b"base"),
        size: b"base".len() as u64,
        project: None,
        provider: None,
        version_id: None,
    };
    let manifest_path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    manifest.pack_origin = Some(agora_core::models::PackOrigin {
        platform: agora_core::models::PackPlatform::Modrinth,
        pack_name: "fixture-base".into(),
        project_id: None,
        version_id: None,
        version_number: None,
        origin_url: None,
        pack_content_hash: Some(crate::pack_inventory::pack_content_hash(&[
            agora_core::db::InstancePackFile {
                relative_path: path.into(),
                sha256: baseline.sha256.clone(),
                size: baseline.size,
            },
        ])),
        pack_minecraft_version: Some("1.21".into()),
        pack_loader: Some("fabric".into()),
        pack_loader_version: Some("0.15.0".into()),
        launcher_kind: None,
        installation_key: None,
        source_key: None,
        cloned_from: None,
        installed_at: String::new(),
    });
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();
    let mut state = read_state(&dir);
    state.set_base(
        manifest.pack_origin.as_ref().expect("origin was set"),
        vec![baseline],
        None,
    );
    pack_state::write_unpublished(&dir, &state).unwrap();
    let _ = root;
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

#[derive(Debug, PartialEq, Eq)]
struct InstanceContents {
    files: BTreeMap<PathBuf, Vec<u8>>,
    manifest: serde_json::Value,
    row: serde_json::Value,
}

impl InstanceContents {
    fn read(ctx: &Ctx, dir: &Path) -> Self {
        let mut files = BTreeMap::new();
        let mut pending = vec![dir.to_owned()];
        while let Some(folder) = pending.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let relative = path.strip_prefix(dir).unwrap();
                if relative == Path::new(".agora_snapshots")
                    || relative == Path::new("instance_manifest.json")
                {
                    continue;
                }
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files.insert(relative.to_owned(), fs::read(path).unwrap());
                }
            }
        }
        let row = core_db::get_instance(&ctx.db().unwrap(), "inst")
            .unwrap()
            .unwrap();
        Self {
            files,
            manifest: serde_json::to_value(
                helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap(),
            )
            .unwrap(),
            row: serde_json::to_value(row).unwrap(),
        }
    }
}

fn install_personal_mod(dir: &Path, path: &str, bytes: &[u8]) {
    write(dir, path, bytes);
    let manifest_path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    manifest.mods.push(crate::pack_planner::entry_for_artifact(
        path,
        &sha2_256_hex(bytes),
    ));
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();
}

#[test]
fn add_reload_remove_round_trips_personal_content_and_edited_config() {
    for after_merge in [false, true] {
        let (root, ctx, dir) = fixture_with_base();
        install_personal_mod(&dir, JAR, b"personal jar");
        write(&dir, CONFIG, b"player config");
        write(&dir, "options.txt", b"unrelated settings");
        let mut expected = InstanceContents::read(&ctx, &dir);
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
        let state = read_state(&dir);
        assert_eq!(state.members.len(), 2);
        let kit = &state.members[1];
        assert!(kit.baseline.iter().any(|file| file.path == JAR));
        assert!(
            helpers::read_manifest(&dir.join("instance_manifest.json"))
                .unwrap()
                .mods[0]
                .pack_managed
        );
        assert_eq!(
            fs::read(
                dir.join(pack_state::DISPLACED_DIR)
                    .join(sha2_256_hex(b"player config"))
            )
            .unwrap(),
            b"player config"
        );
        if after_merge {
            write(&dir, CONFIG, b"edit after merge");
            expected
                .files
                .insert(CONFIG.into(), b"edit after merge".to_vec());
        }
        drop(reviewed);
        drop(plan);
        drop(service);
        let ctx = crate::testing_context(root.path().to_path_buf());
        let reopened = PackService::new(ctx.clone());
        let plan = reopened
            .plan("inst", PackOperation::Remove(kit.member_id.clone()))
            .unwrap();
        if after_merge {
            assert!(plan.preview().decisions.iter().any(|d| matches!(d, Decision::File { path, options, .. } if path == CONFIG && options.contains(&Some(sha2_256_hex(b"player config"))))));
        }
        reopened.apply(&plan).unwrap();
        assert_eq!(
            InstanceContents::read(&ctx, &dir),
            expected,
            "edit after merge: {after_merge}"
        );
    }
}

#[test]
fn stale_review_refuses_and_new_review_observes_edit() {
    let (root, ctx, dir) = fixture();
    let service = PackService::new(ctx.clone());
    let source = archive(root.path(), "kit", &[(CONFIG, b"pack")]);
    let operation = PackOperation::Add(source);
    let plan = service.plan("inst", operation.clone()).unwrap();
    write(&dir, CONFIG, b"new edit");
    let before = InstanceContents::read(&ctx, &dir);
    let error = service.apply(&plan).unwrap_err();
    assert_eq!(error.code(), "ERR_PACK_REVIEW_STALE");
    assert_eq!(InstanceContents::read(&ctx, &dir), before);
    let plan = service.plan("inst", operation).unwrap();
    assert!(plan.preview().decisions.iter().any(|d| matches!(d, Decision::File { path, default: Some(hash), .. } if path == CONFIG && hash == &sha2_256_hex(b"new edit"))));
    assert_eq!(InstanceContents::read(&ctx, &dir), before);
    service.apply(&plan).unwrap();
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"new edit");
    let state = read_state(&dir);
    assert_eq!(state.members.len(), 1);
    assert_eq!(state.members[0].baseline[0].sha256, sha2_256_hex(b"pack"));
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

/// The review lists each file the change writes or removes, so the player sees "adds 1, updates
/// 1, removes 1" before anything changes. The kept-aside store is bookkeeping and never listed.
#[test]
fn the_review_lists_what_the_change_adds_updates_and_removes() {
    use crate::pack_planner::ChangeKind::{Added, Removed, Updated};
    fn listed(
        reviewed: &service::ReviewedPackPlan,
    ) -> Vec<(String, crate::pack_planner::ChangeKind)> {
        reviewed
            .preview()
            .changes
            .iter()
            .map(|change| (change.path.clone(), change.kind))
            .collect()
    }
    let (root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
    let first = service
        .plan(
            "inst",
            PackOperation::Add(archive(
                root.path(),
                "one",
                &[(CONFIG, b"one"), ("config/old.toml", b"old")],
            )),
        )
        .unwrap();
    assert_eq!(
        listed(&first),
        [
            (CONFIG.to_string(), Added),
            ("config/old.toml".to_string(), Added)
        ]
    );
    service.apply(&first).unwrap();
    let member = read_state(&dir).members.remove(0);

    let update = service
        .plan(
            "inst",
            PackOperation::UpdateFromFile {
                member_id: member.member_id,
                archive: archive(
                    root.path(),
                    "two",
                    &[(CONFIG, b"two"), ("config/new.toml", b"new")],
                ),
            },
        )
        .unwrap();
    assert_eq!(
        listed(&update),
        [
            (CONFIG.to_string(), Updated),
            ("config/new.toml".to_string(), Added),
            ("config/old.toml".to_string(), Removed),
        ]
    );
}

#[test]
fn readding_local_archive_requires_a_membership_answer() {
    for update in [true, false] {
        let (root, ctx, dir) = fixture_with_base();
        let service = PackService::new(ctx.clone());
        let first = archive(root.path(), "Example Kit", &[(CONFIG, b"first")]);
        apply(&service, PackOperation::Add(first.clone()));
        let original = read_state(&dir).members[1].clone();
        let before = InstanceContents::read(&ctx, &dir);
        let repeated = service.plan("inst", PackOperation::Add(first)).unwrap();
        assert!(repeated.preview().already_installed);
        service.apply(&repeated).unwrap();
        assert_eq!(InstanceContents::read(&ctx, &dir), before);

        // Put the second archive under a different filename. The declared name is the match.
        let second = archive(root.path(), " example kit ", &[(CONFIG, b"second")]);
        let renamed = root.path().join("download.mrpack");
        fs::rename(second, &renamed).unwrap();
        let plan = service.plan("inst", PackOperation::Add(renamed)).unwrap();
        assert!(
            matches!(&plan.preview().decisions[0], Decision::LocalArchive { candidates, selected: None }
            if candidates.len() == 1 && candidates[0].member_id == original.member_id)
        );
        assert!(!plan.preview().applicable);
        assert!(service.apply(&plan).is_err());
        assert_eq!(InstanceContents::read(&ctx, &dir), before);

        let answer = if update {
            LocalArchiveChoice::UpdateMember(original.member_id.clone())
        } else {
            LocalArchiveChoice::NewMember
        };
        let reviewed = service
            .replan(
                &plan,
                &ReviewChoices {
                    local_archive: Some(answer.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(
            matches!(&reviewed.preview().decisions[0], Decision::LocalArchive { selected: Some(selected), .. } if selected == &answer)
        );
        service.apply(&reviewed).unwrap();
        let state = read_state(&dir);
        let incoming = state.members.last().unwrap();
        assert_eq!(incoming.baseline[0].sha256, sha2_256_hex(b"second"));
        if update {
            assert_eq!(state.members.len(), 2);
            assert_eq!(incoming.member_id, original.member_id);
            assert_eq!(incoming.installed_at, original.installed_at);
            assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"second");
        } else {
            assert_eq!(state.members.len(), 3);
            assert_eq!(state.members[1], original);
            assert_ne!(incoming.member_id, original.member_id);
        }
    }
}

#[test]
fn agora_manifest_readd_matches_declared_name_or_id() {
    let (root, ctx, dir) = fixture_with_base();
    install_personal_mod(&dir, JAR, b"personal jar");
    let first = root.path().join("first.agora-pack.json");
    let mut document = serde_json::json!({
        "format": "agora-pack/v1",
        "instance": {
            "id": " Kit ", "name": "  ",
            "minecraft_version": "1.21", "loader": "fabric", "loader_version": "0.15.0"
        },
        "mods": [{ "filename": "personal.jar", "sha256": sha2_256_hex(b"personal jar") }]
    });
    fs::write(&first, serde_json::to_vec(&document).unwrap()).unwrap();
    let service = PackService::new(ctx.clone());
    apply(&service, PackOperation::Add(first.clone()));
    let member = read_state(&dir).members[1].clone();
    assert_eq!(member.source.display_name, "Kit");
    assert_eq!(member.source.provider, "local_file");
    assert_eq!(member.baseline[0].path, JAR);

    fs::remove_file(dir.join(JAR)).unwrap();
    let repeated = service.plan("inst", PackOperation::Add(first)).unwrap();
    assert!(repeated.preview().already_installed);
    service.apply(&repeated).unwrap();
    assert!(!dir.join(JAR).exists());
    write(&dir, JAR, b"personal jar");

    document["instance"]["id"] = "other-id".into();
    document["instance"]["name"] = "  kIT  ".into();
    let second = root.path().join("second.agora-pack.json");
    fs::write(&second, serde_json::to_vec(&document).unwrap()).unwrap();
    let reviewed = service.plan("inst", PackOperation::Add(second)).unwrap();
    assert!(
        matches!(&reviewed.preview().decisions[0], Decision::LocalArchive { candidates, selected: None }
        if candidates.len() == 1 && candidates[0].member_id == member.member_id)
    );
    let updated = service
        .replan(
            &reviewed,
            &ReviewChoices {
                local_archive: Some(LocalArchiveChoice::UpdateMember(member.member_id.clone())),
                ..Default::default()
            },
        )
        .unwrap();
    service.apply(&updated).unwrap();
    let state = read_state(&dir);
    assert_eq!(state.members.len(), 2);
    assert_eq!(state.members[1].member_id, member.member_id);
    assert_ne!(
        state.members[1].revision.archive_sha256,
        member.revision.archive_sha256
    );
}

#[test]
fn legacy_single_pack_matches_the_legacy_update_adapter() {
    let (root, ctx, dir) = fixture();
    let (legacy_root, legacy_ctx, legacy_dir) = fixture();
    fs::remove_file(dir.join(pack_state::FILE_NAME)).unwrap();
    fs::remove_file(legacy_dir.join(pack_state::FILE_NAME)).unwrap();
    stamp_legacy_origin(&dir);
    let edited = "config/edited.toml";
    write(&dir, CONFIG, b"old pack config");
    write(&dir, edited, b"old pack config");
    let baseline = crate::pack_inventory::collect_pack_inventory(&dir).unwrap();
    write(&dir, edited, b"player edit");
    let before = InstanceContents::read(&ctx, &dir);
    let row = core_db::get_instance(&ctx.db().unwrap(), "inst")
        .unwrap()
        .unwrap();
    let mut legacy_db = legacy_ctx.db().unwrap();
    core_db::delete_instance(&legacy_db, "inst").unwrap();
    core_db::upsert_instance(&legacy_db, crate::GAME_ID, &row).unwrap();
    for (path, bytes) in &before.files {
        write(&legacy_dir, path.to_str().unwrap(), bytes);
    }
    fs::copy(
        dir.join("instance_manifest.json"),
        legacy_dir.join("instance_manifest.json"),
    )
    .unwrap();
    for db in [&ctx.db().unwrap(), &legacy_db] {
        replace_instance_pack_files(db, "inst", &baseline).unwrap();
    }
    assert_eq!(InstanceContents::read(&legacy_ctx, &legacy_dir), before);
    let incoming = archive(
        root.path(),
        "revision",
        &[(CONFIG, b"new pack config"), (edited, b"incoming edit")],
    );
    let service = PackService::new(ctx.clone());
    let review = service
        .plan(
            "inst",
            PackOperation::UpdateFromFile {
                member_id: "base".into(),
                archive: incoming.clone(),
            },
        )
        .unwrap();
    assert!(review
        .preview()
        .decisions
        .iter()
        .any(|decision| matches!(decision, Decision::File { path, .. } if path == edited)));
    assert_eq!(InstanceContents::read(&ctx, &dir), before);
    service.apply(&review).unwrap();

    let guard = InstanceGuard::for_mutation(&legacy_ctx, "inst", "legacy update parity").unwrap();
    let outcome = update_pack(
        &guard,
        Some(&legacy_ctx),
        &mut legacy_db,
        "inst",
        &legacy_dir,
        &incoming,
        &legacy_root.path().join("legacy-staged"),
        &BTreeMap::from([(edited.to_string(), ConflictResolution::KeepOurs)]),
        &FakeFetcher::default(),
        true,
    );
    assert!(
        matches!(outcome, PackUpdateOutcome::Updated { .. }),
        "{outcome:?}"
    );
    let mut actual = InstanceContents::read(&ctx, &dir);
    let mut expected = InstanceContents::read(&legacy_ctx, &legacy_dir);
    assert!(actual
        .files
        .remove(Path::new(pack_state::FILE_NAME))
        .is_some());
    expected.files.remove(Path::new(pack_state::FILE_NAME));
    assert_eq!(actual, expected);
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"new pack config");
    assert_eq!(fs::read(dir.join(edited)).unwrap(), b"player edit");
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
            let service = PackService::new(ctx.clone());
            let before = InstanceContents::read(&ctx, &dir);
            let base = read_state(&dir).members.remove(0);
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
            assert_eq!(
                read_state(&dir).members,
                [base.clone(), members[survivor].clone()]
            );
            let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
            assert_eq!(manifest.mods.len(), 1);
            assert!(manifest.mods[0].pack_managed);
            assert_eq!(manifest.mods[0].sha256, sha2_256_hex(bytes[survivor]));
            apply(
                &service,
                PackOperation::Remove(members[survivor].member_id.clone()),
            );
            assert_eq!(
                InstanceContents::read(&ctx, &dir),
                before,
                "mods: same={same}, first={first}"
            );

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
            assert_eq!(read_state(&dir).members, [base, members[survivor].clone()]);
            apply(
                &service,
                PackOperation::Remove(members[survivor].member_id.clone()),
            );
            assert_eq!(
                InstanceContents::read(&ctx, &dir),
                before,
                "files: same={same}, first={first}"
            );
        }
    }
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
                member_id: member.member_id.clone(),
                archive: mod_archive(root.path(), "new", renamed, b"new"),
            },
        );
        assert!(!dir.join(JAR).is_file());
        assert!(!dir.join(renamed).is_file());
        assert!(!dir.join(format!("{JAR}.disabled")).is_file());
        let member_after = read_state(&dir).members.remove(0);
        assert_eq!(member_after.member_id, member.member_id);
        assert_eq!(member_after.baseline[0].path, renamed);
        assert_eq!(member_after.baseline[0].sha256, sha2_256_hex(b"new"));
        let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
        if disabled {
            assert_eq!(
                fs::read(dir.join(format!("{renamed}.disabled"))).unwrap(),
                b"new"
            );
            assert_eq!(manifest.mods.len(), 1);
            assert!(manifest.mods[0].pack_managed);
            assert!(!manifest.mods[0].enabled);
            assert_eq!(manifest.mods[0].sha256, sha2_256_hex(b"new"));
        } else {
            assert!(!dir.join(format!("{renamed}.disabled")).is_file());
            assert!(manifest.mods.is_empty());
        }
    }
}

#[test]
fn update_then_remove_keeps_a_player_edit_and_offers_the_original() {
    let (root, ctx, dir) = fixture_with_base();
    write(&dir, CONFIG, b"original player config");
    let mut expected = InstanceContents::read(&ctx, &dir);
    let service = PackService::new(ctx.clone());
    let plan = service
        .plan(
            "inst",
            PackOperation::Add(archive(root.path(), "kit-v1", &[(CONFIG, b"kit v1")])),
        )
        .unwrap();
    let mut take = ReviewChoices::default();
    take.files
        .insert(CONFIG.into(), Some(sha2_256_hex(b"kit v1")));
    service
        .apply(&service.replan(&plan, &take).unwrap())
        .unwrap();
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"kit v1");
    let member = read_state(&dir).members.remove(1);
    write(&dir, CONFIG, b"player edit");
    expected
        .files
        .insert(CONFIG.into(), b"player edit".to_vec());
    let update = service
        .plan(
            "inst",
            PackOperation::UpdateFromFile {
                member_id: member.member_id.clone(),
                archive: archive(root.path(), "kit-v2", &[(CONFIG, b"kit v2")]),
            },
        )
        .unwrap();
    let edit = Some(sha2_256_hex(b"player edit"));
    let incoming = sha2_256_hex(b"kit v2");
    let incoming_choice = Some(incoming.clone());
    assert!(update.preview().decisions.iter().any(
        |d| matches!(d, Decision::File { path, default, options, .. }
        if path == CONFIG && default == &edit && options.contains(&incoming_choice))
    ));
    service.apply(&update).unwrap();
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"player edit");
    assert_eq!(read_state(&dir).members[1].baseline[0].sha256, incoming);

    let remove = service
        .plan("inst", PackOperation::Remove(member.member_id))
        .unwrap();
    let original = Some(sha2_256_hex(b"original player config"));
    assert!(remove.preview().decisions.iter().any(
        |d| matches!(d, Decision::File { path, default, options, .. }
        if path == CONFIG && default == &edit && options.contains(&original))
    ));
    service.apply(&remove).unwrap();
    assert_eq!(InstanceContents::read(&ctx, &dir), expected);
}

#[test]
fn base_update_preserves_the_merged_members_baseline_through_the_service() {
    let (root, ctx, dir) = fixture_with_base();
    let service = PackService::new(ctx);
    apply(
        &service,
        PackOperation::Add(archive(root.path(), "kit", &[(CONFIG, b"kit")])),
    );
    let before = read_state(&dir);
    let base_path = "config/base.toml";
    apply(
        &service,
        PackOperation::UpdateFromFile {
            member_id: before.members[0].member_id.clone(),
            archive: archive(root.path(), "base-v2", &[(base_path, b"updated base")]),
        },
    );
    let after = read_state(&dir);
    assert_eq!(after.members.len(), 2);
    assert_eq!(after.members[0].member_id, before.members[0].member_id);
    assert_eq!(
        after.members[0].baseline[0].sha256,
        sha2_256_hex(b"updated base")
    );
    assert_eq!(after.members[1], before.members[1]);
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"kit");
    assert_eq!(fs::read(dir.join(base_path)).unwrap(), b"updated base");
    apply(
        &service,
        PackOperation::Remove(after.members[1].member_id.clone()),
    );
    assert!(!dir.join(CONFIG).exists());
    assert_eq!(read_state(&dir).members, [after.members[0].clone()]);
    assert_eq!(fs::read(dir.join(base_path)).unwrap(), b"updated base");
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
    let contents = InstanceContents::read(&ctx, &dir);
    let before = service.plan("inst", remove.clone()).unwrap();
    let snapshot = service.apply(&before).unwrap().snapshot_id.unwrap();
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"player");
    SnapshotService::new(ctx.clone())
        .restore("inst", &snapshot)
        .unwrap();
    assert_eq!(InstanceContents::read(&ctx, &dir), contents);
    let after = service.plan("inst", remove).unwrap();
    let before = before.preview();
    let after = after.preview();
    assert_eq!(before.decisions, after.decisions);
    assert_eq!(before.issues, after.issues);
    assert_eq!(before.files, after.files);
    assert_eq!(before.entries, after.entries);
    assert_eq!(before.pack_state, after.pack_state);
    assert_eq!(before.displace, after.displace);
    assert_eq!(before.fingerprint, after.fingerprint);
    assert_eq!(before.already_installed, after.already_installed);
    assert_eq!(before.broken, after.broken);
    assert_eq!(before.applicable, after.applicable);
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
        install_personal_mod(&dir, JAR, b"personal jar");
        write(&dir, CONFIG, b"player config");
        let mut expected = InstanceContents::read(&ctx, &dir);
        let mut expected_manifest =
            helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
        let service = PackService::new(ctx);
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
        let reviewed = service.replan(&plan, &choices).unwrap();
        let expected_state = reviewed.preview().pack_state.clone();
        let expected_entries = reviewed.preview().entries.clone();
        PACK_UPDATE_TEST_CRASH.with(|slot| slot.set(Some(boundary)));
        assert!(service.apply(&reviewed).is_err(), "{boundary:?}");
        assert!(PACK_UPDATE_TEST_CRASH.with(|slot| slot.get().is_none()));
        drop(reviewed);
        drop(plan);
        drop(service);
        let ctx = crate::testing_context(root.path().to_owned());
        let recovered = startup_recovery::run_at_startup(&ctx);
        assert!(
            recovered.warnings.is_empty(),
            "{boundary:?}: {:?}",
            recovered.warnings
        );
        assert!(!recovered.actions.is_empty(), "{boundary:?}");
        let mut actual = InstanceContents::read(&ctx, &dir);
        if committed {
            expected_manifest.mods = expected_entries;
            expected.manifest = serde_json::to_value(expected_manifest).unwrap();
            let state_path = Path::new(pack_state::FILE_NAME);
            expected.files.remove(state_path).unwrap();
            let actual_state: pack_state::PackState =
                serde_json::from_slice(&actual.files.remove(state_path).unwrap()).unwrap();
            assert_eq!(actual_state, expected_state, "{boundary:?}");
            expected
                .files
                .insert(CONFIG.into(), b"pack config".to_vec());
            expected.files.insert(
                Path::new(pack_state::DISPLACED_DIR).join(sha2_256_hex(b"player config")),
                b"player config".to_vec(),
            );
        }
        assert_eq!(actual, expected, "{boundary:?}");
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
fn a_pack_added_to_a_memberless_instance_is_merged_and_remove_takes_it_back() {
    let (root, ctx, dir) = fixture();
    install_personal_mod(&dir, JAR, b"player jar");
    let service = PackService::new(ctx);
    let source = archive(root.path(), "kit", &[(JAR, b"pack jar")]);
    let operation = PackOperation::Add(source);

    // Only the pack an instance was created from is its base, so a first
    // `pack add` is a merged member the player can remove.
    let plan = service.plan("inst", operation.clone()).unwrap();
    let member = plan.preview().pack_state.members[0].clone();
    assert_eq!(member.role, pack_state::PackRole::Merged);
    assert!(
        helpers::read_manifest(&dir.join("instance_manifest.json"))
            .unwrap()
            .pack_origin
            .is_none(),
        "no base member means no pack_origin to mirror"
    );
    assert!(
        plan.preview().decisions.iter().any(
            |decision| matches!(decision, Decision::PathCollision { path, .. } if path == JAR)
        ),
        "the pack's jar and the player's are one path"
    );

    let mut choices = ReviewChoices::default();
    choices
        .files
        .insert(JAR.into(), Some(sha2_256_hex(b"pack jar")));
    let reviewed = service.replan(&plan, &choices).unwrap();
    service.apply(&reviewed).unwrap();
    assert_eq!(fs::read(dir.join(JAR)).unwrap(), b"pack jar");
    assert_eq!(
        fs::read(
            dir.join(pack_state::DISPLACED_DIR)
                .join(sha2_256_hex(b"player jar"))
        )
        .unwrap(),
        b"player jar"
    );

    let removed = service
        .plan("inst", PackOperation::Remove(member.member_id.clone()))
        .unwrap();
    service.apply(&removed).unwrap();
    assert!(read_state(&dir).members.is_empty());
    assert_eq!(
        fs::read(dir.join(JAR)).unwrap(),
        b"player jar",
        "removing the pack puts back the mod it displaced"
    );
    assert!(helpers::read_manifest(&dir.join("instance_manifest.json"))
        .unwrap()
        .mods
        .iter()
        .any(|entry| entry.filename == "personal.jar" && !entry.pack_managed));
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
    let original_manifest =
        serde_json::to_value(helpers::read_manifest(&manifest_path).unwrap()).unwrap();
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
    assert_eq!(
        serde_json::to_value(helpers::read_manifest(&manifest_path).unwrap()).unwrap(),
        original_manifest
    );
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

/// The review's "Take a snapshot first" box answers for one change only: unticking it skips the
/// undo point although the setting asks for one, and the setting is left as it was.
#[test]
fn one_change_can_skip_the_undo_point_the_setting_asks_for() {
    use agora_game_api::GameHost;
    let (root, ctx, dir) = fixture();
    let service = PackService::new(ctx.clone()).with_undo_snapshot(Some(false));
    let result = apply(
        &service,
        PackOperation::Add(archive(root.path(), "a", &[(CONFIG, b"a")])),
    );
    assert!(result.snapshot_id.is_none());
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"a");
    assert!(ctx
        .get_bool_setting("snapshot_before_pack_changes", false)
        .unwrap());

    // Negative control: the same change with no answer follows the setting and takes one.
    let service = PackService::new(ctx);
    let result = apply(
        &service,
        PackOperation::Add(archive(root.path(), "b", &[("config/second.toml", b"b")])),
    );
    assert!(result.snapshot_id.is_some());
}

/// Ticking the box takes an undo point for this change although the setting turned them off.
#[test]
fn one_change_can_ask_for_an_undo_point_the_setting_turns_off() {
    use agora_game_api::GameHost;
    let (root, ctx, _dir) = fixture();
    ctx.set_setting(
        "snapshot_before_pack_changes",
        &serde_json::Value::Bool(false),
    )
    .unwrap();
    let service = PackService::new(ctx.clone()).with_undo_snapshot(Some(true));
    let result = apply(
        &service,
        PackOperation::Add(archive(root.path(), "a", &[(CONFIG, b"a")])),
    );
    assert!(result.snapshot_id.is_some());
    assert!(!ctx
        .get_bool_setting("snapshot_before_pack_changes", true)
        .unwrap());
}

#[tokio::test]
async fn sharing_exports_omit_pack_state_by_default_and_keep_full_state_with_displaced() {
    use crate::export_service::{export_instance_pack_with_options, PackExportOptions};
    use base64::Engine;
    use std::io::Read;

    let (root, ctx, dir) = fixture_with_base();
    write(&dir, CONFIG, b"player bytes");
    let service = PackService::new(ctx);
    let plan = service
        .plan(
            "inst",
            PackOperation::Add(archive(
                root.path(),
                "export-kit",
                &[(CONFIG, b"pack bytes")],
            )),
        )
        .unwrap();
    let mut take = ReviewChoices::default();
    take.files
        .insert(CONFIG.into(), Some(sha2_256_hex(b"pack bytes")));
    service
        .apply(&service.replan(&plan, &take).unwrap())
        .unwrap();
    let mut state = read_state(&dir);
    assert_eq!(state.members.len(), 2);
    let hash = sha2_256_hex(b"player bytes");
    let entry = format!("{}/{hash}", pack_state::DISPLACED_DIR);
    assert!(state.layers[CONFIG]
        .iter()
        .any(|layer| layer.source == pack_state::LayerSource::Player));
    state
        .user_wanted
        .extend(["wanted".into(), "temporary".into()]);
    state.temporary_claims.insert("temporary".into());
    state.overrides.insert(
        "wanted".into(),
        pack_state::PlayerOverride {
            version_id: "selected".into(),
            declined_members: BTreeSet::from([state.members[1].member_id.clone()]),
        },
    );
    state.same_mod.push(pack_state::SameModAnswer {
        first: pack_state::ContentIdentity::Project("first".into()),
        second: pack_state::ContentIdentity::Project("second".into()),
        same: false,
    });
    let displaced = crate::pack_planner::entry_for_artifact(JAR, &hash);
    state
        .displaced_player_entries
        .insert(JAR.into(), vec![displaced.clone()]);
    state
        .displaced_player_versions
        .insert("wanted".into(), vec![displaced]);
    pack_state::write_unpublished(&dir, &state).unwrap();
    let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
    for format in ["mrpack", "json"] {
        for include_displaced in [false, true] {
            let output = root
                .path()
                .join(format!("test-{include_displaced}.{format}"));
            export_instance_pack_with_options(
                &dir,
                &manifest,
                &output,
                format,
                &Default::default(),
                PackExportOptions { include_displaced },
            )
            .await
            .unwrap();
            let (exported, object): (Option<pack_state::PackState>, Option<Vec<u8>>) = if format
                == "mrpack"
            {
                let mut zip = zip::ZipArchive::new(fs::File::open(output).unwrap()).unwrap();
                let exported = zip
                    .by_name(pack_state::FILE_NAME)
                    .ok()
                    .map(|file| serde_json::from_reader(file).unwrap());
                let object = zip.by_name(&entry).ok().map(|mut file| {
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes).unwrap();
                    bytes
                });
                (exported, object)
            } else {
                let document: serde_json::Value =
                    serde_json::from_reader(fs::File::open(output).unwrap()).unwrap();
                let object = document[pack_state::DISPLACED_DIR][&hash]
                    .as_str()
                    .map(|encoded| {
                        base64::engine::general_purpose::STANDARD
                            .decode(encoded)
                            .unwrap()
                    });
                let exported = document
                    .get(pack_state::FILE_NAME)
                    .cloned()
                    .map(|value| serde_json::from_value(value).unwrap());
                (exported, object)
            };
            if include_displaced {
                assert_eq!(exported.as_ref(), Some(&state));
                assert_eq!(object.as_deref(), Some(b"player bytes".as_slice()));
            } else {
                assert!(exported.is_none());
                assert!(object.is_none());
            }
        }
    }
    assert_eq!(read_state(&dir), state);
}
