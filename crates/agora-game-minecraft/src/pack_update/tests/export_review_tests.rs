use super::service_tests::{apply, archive, fixture_with_base, read_state};
use super::*;
use crate::export_service::{export_instance_pack_with_options, PackExportOptions};
use crate::pack_planner::{Decision, LocalArchiveChoice, ReviewChoices};
use crate::pack_service::{PackOperation, PackService};
use std::io::Write;

const CONFIG: &str = "config/merged.toml";

fn write_mrpack_without_version_id(path: &Path, name: &str, files: &[(&str, &[u8])]) {
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    let opts = zip::write::SimpleFileOptions::default();
    let index = serde_json::json!({
        "formatVersion": 1,
        "game": "minecraft",
        "name": name,
        "dependencies": { "minecraft": "1.21", "fabric-loader": "0.15.0" },
        "files": []
    });
    zip.start_file("modrinth.index.json", opts).unwrap();
    zip.write_all(index.to_string().as_bytes()).unwrap();
    for (rel, bytes) in files {
        zip.start_file(format!("overrides/{rel}"), opts).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
}

#[tokio::test]
async fn default_sharing_export_omits_pack_state_and_imports_as_single_pack() {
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
    assert_eq!(read_state(&dir).members.len(), 2);

    let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
    let mut mrpack_export = None;
    for format in ["mrpack", "json"] {
        let output = root.path().join(format!("default-share.{format}"));
        export_instance_pack_with_options(
            &dir,
            &manifest,
            &output,
            format,
            &Default::default(),
            PackExportOptions {
                include_displaced: false,
            },
        )
        .await
        .unwrap();

        if format == "mrpack" {
            let archive =
                agora_game_api::SafeArchive::open(&output, agora_game_api::ArchiveLimits::PACK)
                    .unwrap();
            assert!(
                !archive
                    .entries()
                    .iter()
                    .any(|entry| entry.name == pack_state::FILE_NAME),
                "default .mrpack sharing export must omit {}",
                pack_state::FILE_NAME
            );
            for entry in archive.entries() {
                let name = entry.name.as_str();
                assert!(
                    !name.starts_with(pack_state::DISPLACED_DIR),
                    "default .mrpack sharing export must omit displaced store entry {name}"
                );
            }
            mrpack_export = Some(output);
        } else {
            let document: serde_json::Value =
                serde_json::from_reader(fs::File::open(&output).unwrap()).unwrap();
            assert!(
                document.get(pack_state::FILE_NAME).is_none(),
                "default .agora-pack.json sharing export must omit {}",
                pack_state::FILE_NAME
            );
            assert!(
                document.get(pack_state::DISPLACED_DIR).is_none(),
                "default .agora-pack.json sharing export must omit {}",
                pack_state::DISPLACED_DIR
            );
        }
    }

    let recipient_root = TempDir::new().unwrap();
    let imported =
        crate::import::import_mrpack(&mrpack_export.unwrap(), recipient_root.path(), false)
            .unwrap();
    let imported_dir = recipient_root.path().join(imported.instance_id);
    let imported_state = read_state(&imported_dir);
    assert_eq!(imported_state.members.len(), 1);
    assert_eq!(imported_state.members[0].role, pack_state::PackRole::Base);
}

#[tokio::test]
async fn opt_in_export_must_reject_missing_displaced_bytes_named_by_state() {
    let (root, ctx, dir) = fixture_with_base();
    write(&dir, CONFIG, b"player bytes");
    let service = PackService::new(ctx);
    let plan = service
        .plan(
            "inst",
            PackOperation::Add(archive(root.path(), "kit", &[(CONFIG, b"pack bytes")])),
        )
        .unwrap();
    let mut take_pack = ReviewChoices::default();
    take_pack
        .files
        .insert(CONFIG.into(), Some(sha2_256_hex(b"pack bytes")));
    service
        .apply(&service.replan(&plan, &take_pack).unwrap())
        .unwrap();

    let displaced_hash = sha2_256_hex(b"player bytes");
    fs::remove_file(dir.join(pack_state::DISPLACED_DIR).join(&displaced_hash)).unwrap();

    let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
    for format in ["mrpack", "json"] {
        let output = root.path().join(format!("opt-in-missing.{format}"));
        let err = export_instance_pack_with_options(
            &dir,
            &manifest,
            &output,
            format,
            &Default::default(),
            PackExportOptions {
                include_displaced: true,
            },
        )
        .await
        .expect_err("opt-in export must fail when displaced bytes named by state are missing");
        assert!(
            err.to_string().contains(&displaced_hash),
            "{format} error must name the missing displaced object {displaced_hash}: {err}"
        );
    }
}

#[tokio::test]
async fn opt_in_json_export_refuses_large_displaced_bytes_and_names_mrpack() {
    let (root, ctx, dir) = fixture_with_base();
    let large_player_bytes = vec![b'P'; 4 * 1024 * 1024];
    write(&dir, CONFIG, &large_player_bytes);
    let service = PackService::new(ctx);
    let plan = service
        .plan(
            "inst",
            PackOperation::Add(archive(root.path(), "kit", &[(CONFIG, b"pack bytes")])),
        )
        .unwrap();
    let mut take_pack = ReviewChoices::default();
    take_pack
        .files
        .insert(CONFIG.into(), Some(sha2_256_hex(b"pack bytes")));
    service
        .apply(&service.replan(&plan, &take_pack).unwrap())
        .unwrap();

    let manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
    let output = root.path().join("opt-in-large.agora-pack.json");
    let err = export_instance_pack_with_options(
        &dir,
        &manifest,
        &output,
        "json",
        &Default::default(),
        PackExportOptions {
            include_displaced: true,
        },
    )
    .await
    .expect_err("opt-in json export exceeding importer size cap must be refused");
    assert!(
        err.to_string().contains(".mrpack"),
        "refusal message must name .mrpack as the format for displaced bytes: {err}"
    );
}

#[test]
fn local_archive_update_clears_stale_version_id_when_incoming_omits_it() {
    let (root, ctx, dir) = fixture_with_base();
    let service = PackService::new(ctx);
    let first = archive(root.path(), "Example Kit", &[(CONFIG, b"first")]);
    apply(&service, PackOperation::Add(first));
    let member = read_state(&dir).members[1].clone();
    assert_eq!(member.revision.version_id.as_deref(), Some("2.0.0"));

    let second = root.path().join("second.mrpack");
    write_mrpack_without_version_id(&second, "Example Kit", &[(CONFIG, b"second")]);

    let plan = service.plan("inst", PackOperation::Add(second)).unwrap();
    let reviewed = service
        .replan(
            &plan,
            &ReviewChoices {
                local_archive: Some(LocalArchiveChoice::UpdateMember(member.member_id.clone())),
                ..Default::default()
            },
        )
        .unwrap();
    service.apply(&reviewed).unwrap();

    let updated = &read_state(&dir).members[1];
    assert_eq!(
        updated.revision.version_id, None,
        "updating a local member with an archive lacking versionId must clear stale version_id"
    );
}

#[test]
fn legacy_modrinth_local_mrpack_without_project_matches_newer_version_question() {
    let (root, ctx, dir) = fixture_with_base();
    let first = archive(root.path(), "Local Modrinth Pack", &[(CONFIG, b"first")]);
    let first_hash = helpers::hash_file_sha256(&first).unwrap();

    let mut state = read_state(&dir);
    state.members[0].source = pack_state::PackSource {
        provider: "modrinth".into(),
        project: None,
        display_name: "Local Modrinth Pack".into(),
    };
    state.members[0].revision.archive_sha256 = Some(first_hash);
    let base_id = state.members[0].member_id.clone();

    // A true provider-tracked member (project = Some(...)) must NOT count as local.
    let mut provider_member = state.members[0].clone();
    provider_member.member_id = "provider-member".into();
    provider_member.role = pack_state::PackRole::Merged;
    provider_member.source = pack_state::PackSource {
        provider: "modrinth".into(),
        project: Some("curated-project".into()),
        display_name: "Provider Pack".into(),
    };
    provider_member.revision.archive_sha256 = None;
    state.members.push(provider_member);
    pack_state::write_unpublished(&dir, &state).unwrap();

    let service = PackService::new(ctx);
    let repeated = service.plan("inst", PackOperation::Add(first)).unwrap();
    assert!(
        repeated.preview().already_installed,
        "re-adding the same local .mrpack hash against a project-less modrinth base must report already_installed"
    );

    let second = archive(root.path(), "Local Modrinth Pack", &[(CONFIG, b"second")]);
    let plan = service.plan("inst", PackOperation::Add(second)).unwrap();
    assert!(
        matches!(
            plan.preview().decisions.first(),
            Some(Decision::LocalArchive { candidates, selected: None })
                if candidates.len() == 1 && candidates[0].member_id == base_id
        ),
        "same-name archive must ask LocalArchive for the project-less modrinth base: {:?}",
        plan.preview().decisions
    );
    let reviewed = service
        .replan(
            &plan,
            &ReviewChoices {
                local_archive: Some(LocalArchiveChoice::UpdateMember(base_id.clone())),
                ..Default::default()
            },
        )
        .unwrap();
    service.apply(&reviewed).unwrap();
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"second");
    assert_eq!(read_state(&dir).members[0].member_id, base_id);

    // Same name as the provider member (which HAS a project id) must NOT ask LocalArchive.
    let unrelated_local = archive(
        root.path(),
        "Provider Pack",
        &[("config/other.toml", b"other")],
    );
    let no_question = service
        .plan("inst", PackOperation::Add(unrelated_local))
        .unwrap();
    assert!(
        !no_question
            .preview()
            .decisions
            .iter()
            .any(|d| matches!(d, Decision::LocalArchive { .. })),
        "a member with a project id must not be treated as local: {:?}",
        no_question.preview().decisions
    );
}
