use super::service_tests::{apply, archive, fixture, fixture_with_base, mod_archive, read_state};
use super::*;
use crate::instance_service::InstanceService;
use crate::pack_planner::{
    self, plan_pack_change, Change, CurrentState, Decision, Issue, ReviewChoices,
};
use crate::pack_service::{PackOperation, PackService};

const CONFIG: &str = "config/merged.toml";

fn fabric_jar(id: &str, depends_on: Option<&str>) -> Vec<u8> {
    fabric_jar_version(id, "1.0.0", depends_on)
}

fn fabric_jar_version(id: &str, version: &str, depends_on: Option<&str>) -> Vec<u8> {
    use zip::write::SimpleFileOptions;
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default();
        zip.start_file("fabric.mod.json", opts).unwrap();
        let mut meta = serde_json::json!({
            "schemaVersion": 1,
            "id": id,
            "version": version,
        });
        if let Some(dep) = depends_on {
            meta["depends"] = serde_json::json!({ dep: "*" });
        }
        std::io::Write::write_all(&mut zip, meta.to_string().as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

// ---------------------------------------------------------------------------
// Risk 1: Fingerprint & Capture coverage (jar metadata under mixed-case folder)
// ---------------------------------------------------------------------------

#[test]
fn mixed_case_mods_dir_parses_jar_metadata_for_dependencies() {
    let (root, ctx, dir) = fixture();
    let dep_bytes = fabric_jar("dep-lib", None);
    let dep_disk_path = "Mods/dep.jar";
    write(&dir, dep_disk_path, &dep_bytes);

    let manifest_path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    manifest.mods.push(pack_planner::entry_for_artifact(
        "mods/dep.jar",
        &sha2_256_hex(&dep_bytes),
    ));
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();

    let consumer_bytes = fabric_jar("consumer-mod", Some("dep-lib"));
    let kit = mod_archive(root.path(), "kit", "mods/consumer.jar", &consumer_bytes);
    let service = PackService::new(ctx);
    let reviewed = service.plan("inst", PackOperation::Add(kit)).unwrap();

    assert!(
        !reviewed
            .preview()
            .issues
            .iter()
            .any(|issue| matches!(issue, Issue::RequiredDependency { dependency, .. } if dependency == "dep-lib")),
        "Capture::read must parse jar metadata even when the mods folder on disk uses mixed case (Mods/): {:?}",
        reviewed.preview().issues
    );
    assert!(reviewed.preview().applicable);
}

#[test]
fn untracked_jar_with_the_same_mod_id_requires_a_decision() {
    let (root, ctx, dir) = fixture();
    let player = "mods/example-1.jar";
    let incoming = "mods/example-2.jar";
    let bytes = fabric_jar("example", None);
    write(&dir, player, &bytes);
    let kit = mod_archive(
        root.path(),
        "kit",
        incoming,
        &fabric_jar_version("example", "2.0.0", None),
    );
    let service = PackService::new(ctx);
    let reviewed = service.plan("inst", PackOperation::Add(kit)).unwrap();

    assert!(
        reviewed
            .preview()
            .decisions
            .iter()
            .any(|decision| matches!(decision, Decision::SameMod { .. })),
        "the untracked JAR must produce a same-mod decision, got {:?}",
        reviewed.preview().decisions
    );
    assert!(!reviewed.preview().applicable);
    assert!(service.apply(&reviewed).is_err());
    let (first, second) = reviewed
        .preview()
        .decisions
        .iter()
        .find_map(|decision| match decision {
            Decision::SameMod {
                primary_id,
                first,
                second,
            } if primary_id == "example" => Some((first.clone(), second.clone())),
            _ => None,
        })
        .unwrap();
    let mut choices = ReviewChoices::default();
    choices.same_mod.push(pack_state::SameModAnswer {
        first,
        second,
        same: true,
    });
    let resolved = service.replan(&reviewed, &choices).unwrap();
    assert!(resolved.preview().applicable);
    service.apply(&resolved).unwrap();
    assert_eq!(fs::read(dir.join(player)).unwrap(), bytes);
    assert!(!dir.join(incoming).exists());
    let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
    assert!(manifest
        .mods
        .iter()
        .all(|mod_| mod_.filename != "example-1.jar"));

    let member = read_state(&dir).members.last().unwrap().member_id.clone();
    apply(&service, PackOperation::Remove(member));
    assert_eq!(fs::read(dir.join(player)).unwrap(), bytes);
}

#[test]
fn untracked_jar_added_after_review_requires_a_new_review() {
    let (root, ctx, dir) = fixture();
    let player = "mods/example-1.jar";
    let incoming = "mods/example-2.jar";
    let bytes = fabric_jar("example", None);
    let kit = mod_archive(
        root.path(),
        "kit",
        incoming,
        &fabric_jar_version("example", "2.0.0", None),
    );
    let service = PackService::new(ctx);
    let reviewed = service.plan("inst", PackOperation::Add(kit)).unwrap();
    assert!(reviewed.preview().applicable);

    write(&dir, player, &bytes);

    assert_eq!(
        service.apply(&reviewed).unwrap_err().code(),
        "ERR_PACK_REVIEW_STALE"
    );
    assert_eq!(fs::read(dir.join(player)).unwrap(), bytes);
    assert!(!dir.join(incoming).exists());
}

#[test]
fn removing_a_member_keeps_the_library_required_by_a_personal_mod() {
    let (root, ctx, dir) = fixture_with_base();
    let service = PackService::new(ctx);
    let library = "mods/library.jar";
    let player = "mods/player.jar";
    let library_bytes = fabric_jar("library", None);
    let player_bytes = fabric_jar("player", Some("library"));
    apply(
        &service,
        PackOperation::Add(archive(
            root.path(),
            "kit",
            &[(library, &library_bytes), (CONFIG, b"kit config")],
        )),
    );
    let manifest_path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    assert!(manifest.mods[0].pack_managed);
    write(&dir, player, &player_bytes);
    manifest.mods.push(pack_planner::entry_for_artifact(
        player,
        &sha2_256_hex(&player_bytes),
    ));
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();

    let members = read_state(&dir).members;
    let plan = service
        .plan("inst", PackOperation::Remove(members[1].member_id.clone()))
        .unwrap();
    assert!(plan.preview().applicable);
    assert!(!plan.preview().broken);
    assert!(plan.preview().issues.iter().any(|issue| matches!(issue,
        Issue::RetainedDependency { path, required_by, dependency }
            if path == library && required_by == player && dependency == "library")));
    service.apply(&plan).unwrap();
    assert_eq!(fs::read(dir.join(library)).unwrap(), library_bytes);
    assert_eq!(fs::read(dir.join(player)).unwrap(), player_bytes);
    assert!(!dir.join(CONFIG).exists());
    assert_eq!(read_state(&dir).members, [members[0].clone()]);
    let manifest = helpers::read_manifest(&manifest_path).unwrap();
    assert_eq!(manifest.mods.len(), 2);
    assert!(manifest
        .mods
        .iter()
        .all(|entry| entry.enabled && !entry.pack_managed));
}

// ---------------------------------------------------------------------------
// Risk 2: Stale handles after apply + snapshot restore or delete + restore
// ---------------------------------------------------------------------------

#[test]
fn old_handle_cannot_be_reapplied_after_snapshot_restore() {
    let (root, ctx, dir) = fixture_with_base();
    let service = PackService::new(ctx.clone());
    apply(
        &service,
        PackOperation::Add(archive(root.path(), "kit", &[(CONFIG, b"kit")])),
    );
    let member_id = read_state(&dir).members[1].member_id.clone();

    let remove_plan = service
        .plan("inst", PackOperation::Remove(member_id.clone()))
        .unwrap();
    let unused_plan = service
        .plan("inst", PackOperation::Remove(member_id))
        .unwrap();
    let outcome = service.apply(&remove_plan).unwrap();
    let snapshot_id = outcome.snapshot_id.unwrap();
    SnapshotService::new(ctx)
        .restore("inst", &snapshot_id)
        .unwrap();

    let reapplied = service.apply(&remove_plan);
    assert_eq!(
        reapplied.unwrap_err().code(),
        "ERR_PACK_REVIEW_STALE",
        "an already-applied handle must not apply a second time after snapshot restore"
    );
    assert_eq!(
        service.apply(&unused_plan).unwrap_err().code(),
        "ERR_PACK_REVIEW_STALE",
        "a restore must also expire unused handles even when it brings their reviewed bytes back"
    );
}

#[test]
fn successful_no_op_consumes_the_review_and_its_replans() {
    let (root, ctx, _) = fixture();
    let service = PackService::new(ctx);
    let pack = archive(root.path(), "kit", &[(CONFIG, b"kit")]);
    apply(&service, PackOperation::Add(pack.clone()));

    let reviewed = service.plan("inst", PackOperation::Add(pack)).unwrap();
    let replanned = service
        .replan(&reviewed, &ReviewChoices::default())
        .unwrap();
    assert!(replanned.preview().already_installed);
    service.apply(&replanned).unwrap();

    for old in [&reviewed, &replanned] {
        assert_eq!(
            service.apply(old).unwrap_err().code(),
            "ERR_PACK_REVIEW_STALE"
        );
    }
}

#[test]
fn old_handle_cannot_be_applied_after_instance_deleted_and_restored() {
    let (root, ctx, _dir) = fixture_with_base();
    let service = PackService::new(ctx.clone());
    let kit = archive(root.path(), "kit", &[(CONFIG, b"kit")]);
    let reviewed = service.plan("inst", PackOperation::Add(kit)).unwrap();

    let instances = InstanceService::new(ctx);
    instances.delete("inst").unwrap();
    let deleted = instances.list_recently_deleted(30).unwrap();
    instances.restore_deleted(&deleted[0].entry_id).unwrap();

    let result = service.apply(&reviewed);
    assert_eq!(
        result.unwrap_err().code(),
        "ERR_PACK_REVIEW_STALE",
        "a handle planned before deleting and restoring the instance must be rejected as stale"
    );
}

// ---------------------------------------------------------------------------
// Risk 3: Displaced personal mods (corrupt object bytes & newer player install)
// ---------------------------------------------------------------------------

#[test]
fn removing_pack_reports_missing_bytes_for_corrupt_displaced_entry() {
    let (root, ctx, dir) = fixture_with_base();
    let path = "mods/shared.jar";
    let player_bytes = b"player-mod-bytes";
    let player_hash = sha2_256_hex(player_bytes);
    write(&dir, path, player_bytes);

    let manifest_path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    manifest
        .mods
        .push(pack_planner::entry_for_artifact(path, &player_hash));
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();

    let kit = archive(root.path(), "kit", &[(path, b"pack-mod-bytes")]);
    let service = PackService::new(ctx);
    let reviewed = service.plan("inst", PackOperation::Add(kit)).unwrap();
    let mut take = ReviewChoices::default();
    take.paths.insert(
        path.into(),
        Some(pack_planner::PathVersion {
            identity: pack_state::ContentIdentity::Sha256(sha2_256_hex(b"pack-mod-bytes")),
            sha256: sha2_256_hex(b"pack-mod-bytes"),
        }),
    );
    service
        .apply(&service.replan(&reviewed, &take).unwrap())
        .unwrap();

    write(
        &dir,
        &format!("{}/{player_hash}", pack_state::DISPLACED_DIR),
        b"corrupted-bytes",
    );

    let member_id = read_state(&dir).members[1].member_id.clone();
    let remove = service
        .plan("inst", PackOperation::Remove(member_id))
        .unwrap();
    assert!(
        !remove.preview().applicable,
        "corrupt displaced personal mod bytes must block silent removal"
    );
    assert!(
        remove.preview().issues.iter().any(|issue| matches!(
            issue,
            Issue::MissingBytes { path: p, sha256 } if p == path && sha256 == &player_hash
        )),
        "expected MissingBytes for corrupt displaced mod, got: {:?}",
        remove.preview().issues
    );
}

#[test]
fn removing_pack_reports_missing_bytes_for_corrupt_displaced_version() {
    let (root, ctx, dir) = fixture_with_base();
    let old_path = "mods/player-v1.jar";
    let new_path = "mods/pack-v2.jar";
    let player_bytes = b"player-v1";
    let player_hash = sha2_256_hex(player_bytes);
    write(&dir, old_path, player_bytes);

    let manifest_path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    let mut entry = pack_planner::entry_for_artifact(old_path, &player_hash);
    entry.modrinth_id = Some("project".into());
    manifest.mods.push(entry);
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();

    let service = PackService::new(ctx);
    let pending = service
        .plan(
            "inst",
            PackOperation::Add(mod_archive(root.path(), "kit", new_path, b"pack-v2")),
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

    write(
        &dir,
        &format!("{}/{player_hash}", pack_state::DISPLACED_DIR),
        b"corrupted-bytes",
    );

    let member_id = read_state(&dir).members[1].member_id.clone();
    let remove = service
        .plan("inst", PackOperation::Remove(member_id))
        .unwrap();
    assert!(
        !remove.preview().applicable,
        "corrupt displaced player version must not silently keep the pack mod"
    );
    assert!(
        remove.preview().issues.iter().any(|issue| matches!(
            issue,
            Issue::MissingBytes { sha256, .. } if sha256 == &player_hash
        )),
        "expected MissingBytes for corrupt displaced version, got: {:?}",
        remove.preview().issues
    );
}

#[test]
fn removing_pack_does_not_restore_displaced_entry_over_newer_player_install() {
    let (root, ctx, dir) = fixture_with_base();
    let old_path = "mods/player-v1.jar";
    let pack_path = "mods/pack-v2.jar";
    let newer_path = "mods/player-v3.jar";

    write(&dir, old_path, b"player-v1");
    let manifest_path = dir.join("instance_manifest.json");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    let mut v1 = pack_planner::entry_for_artifact(old_path, &sha2_256_hex(b"player-v1"));
    v1.modrinth_id = Some("project".into());
    v1.version = Some("1.0.0".into());
    manifest.mods.push(v1);
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();

    let service = PackService::new(ctx);
    let pending = service
        .plan(
            "inst",
            PackOperation::Add(mod_archive(root.path(), "kit", pack_path, b"pack-v2")),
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

    // Player meanwhile installs a newer personal version of the same project.
    write(&dir, newer_path, b"player-v3");
    let mut manifest = helpers::read_manifest(&manifest_path).unwrap();
    let mut v3 = pack_planner::entry_for_artifact(newer_path, &sha2_256_hex(b"player-v3"));
    v3.modrinth_id = Some("project".into());
    v3.version = Some("3.0.0".into());
    manifest.mods.push(v3);
    helpers::atomic_write_manifest(&manifest_path, &manifest).unwrap();

    let member_id = read_state(&dir).members[1].member_id.clone();
    apply(&service, PackOperation::Remove(member_id));

    assert!(
        dir.join(newer_path).is_file(),
        "newer player-installed mod must not be deleted in favor of an older displaced version"
    );
    let final_manifest = helpers::read_manifest(&manifest_path).unwrap();
    assert!(
        final_manifest
            .mods
            .iter()
            .any(|m| m.filename == "player-v3.jar" && m.version.as_deref() == Some("3.0.0")),
        "newer player manifest entry must be preserved, got: {:?}",
        final_manifest.mods
    );
}

// ---------------------------------------------------------------------------
// Risk 5: Case folding (NTFS U+00DF vs U+1E9E, and case-sensitive volumes)
// ---------------------------------------------------------------------------

#[test]
fn ntfs_distinct_sharp_s_files_do_not_collide_in_installed_spelling() {
    let (root, ctx, dir) = fixture();
    write(&dir, "config/\u{00DF}.toml", b"lower-sharp-s");
    write(&dir, "config/\u{1E9E}.toml", b"upper-sharp-s");

    let kit = archive(root.path(), "kit", &[("config/\u{00DF}.toml", b"pack")]);
    let service = PackService::new(ctx);
    let reviewed = service.plan("inst", PackOperation::Add(kit));
    assert!(
        reviewed.is_ok(),
        "NTFS keeps U+00DF and U+1E9E as distinct files, so fold_path_case must not collide them: {:?}",
        reviewed.err()
    );
}

#[test]
fn case_sensitive_distinct_paths_in_planner_do_not_fail_as_duplicates() {
    let inventory = BTreeMap::from([
        ("config/Foo.toml".to_string(), "a".repeat(64)),
        ("config/foo.toml".to_string(), "b".repeat(64)),
    ]);
    let state = pack_state::PackState::default();
    let member = pack_state::PackMember {
        member_id: "kit".into(),
        role: pack_state::PackRole::Base,
        kit: false,
        source: pack_state::PackSource {
            provider: "local".into(),
            project: None,
            display_name: "kit".into(),
        },
        revision: pack_state::PackRevision {
            version_id: None,
            version_number: None,
            archive_sha256: None,
        },
        pins: pack_state::PackPins {
            minecraft: None,
            loader: None,
            loader_version: None,
        },
        adapted_to: None,
        installed_at: String::new(),
        baseline: vec![pack_state::BaselineFile {
            path: "config/bar.toml".into(),
            sha256: "c".repeat(64),
            size: 1,
            project: None,
            provider: None,
            version_id: None,
        }],
    };
    let manifest_hash = "d".repeat(64);
    let current = CurrentState {
        entries: &[],
        inventory: &inventory,
        pack_state: &state,
        member_entries: &BTreeMap::new(),
        jar_metadata: &BTreeMap::new(),
        aliases: &crate::health::AliasMap::from_pairs(&[]),
        runtime: &pack_state::PackPins {
            minecraft: None,
            loader: None,
            loader_version: None,
        },
        manifest_sha256: &manifest_hash,
        pack_state_file_sha256: None,
    };
    let plan = plan_pack_change(
        current,
        Change::Add {
            member,
            entries: vec![],
        },
        &ReviewChoices::default(),
    );
    assert!(
        plan.is_ok(),
        "case-sensitive volumes may hold both Foo.toml and foo.toml without colliding: {:?}",
        plan.err()
    );
}

// ---------------------------------------------------------------------------
// Risk 6: ERR_PACK_UPDATE_EMPTY vs filtered-to-zero and empty Add
// ---------------------------------------------------------------------------

#[test]
fn filtered_update_archive_does_not_report_err_pack_update_empty() {
    let (root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
    apply(
        &service,
        PackOperation::Add(archive(root.path(), "v1", &[(CONFIG, b"v1")])),
    );
    let member_id = read_state(&dir).members.remove(0).member_id;

    // Non-empty pack whose only entry is outside pack scope (filtered out).
    let filtered_only = build_mrpack(
        root.path(),
        "filtered-v2",
        vec![],
        vec![("overrides/saves/world/level.dat", b"world-bytes")],
    );
    let Err(err) = service.plan(
        "inst",
        PackOperation::UpdateFromFile {
            member_id,
            archive: filtered_only,
        },
    ) else {
        panic!("expected filtered update to fail");
    };
    assert_eq!(
        err.code(),
        "ERR_PACK_ARCHIVE_NO_INSTALLABLE_FILES",
        "an update whose files were all filtered out must be distinguished from a genuinely empty pack"
    );
    assert!(err
        .to_string()
        .contains("nothing in this archive Agora installs"));
}

#[test]
fn empty_pack_add_is_rejected() {
    let (root, ctx, _dir) = fixture();
    let service = PackService::new(ctx);
    let empty = archive(root.path(), "empty", &[]);
    let Err(err) = service.plan("inst", PackOperation::Add(empty)) else {
        panic!("adding an empty pack must fail");
    };
    assert_eq!(
        err.code(),
        "ERR_PACK_EMPTY",
        "adding a genuinely empty pack must be rejected instead of registering an empty baseline"
    );
}
