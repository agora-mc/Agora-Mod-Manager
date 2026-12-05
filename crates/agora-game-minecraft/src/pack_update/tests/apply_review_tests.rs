use super::service_tests::{apply, archive, fixture, mod_archive, read_state};
use super::*;
use crate::pack_planner::ReviewChoices;
use crate::pack_service::{PackOperation, PackService};

const CONFIG: &str = "config/merged.toml";

fn fabric_jar(depends_on: &str) -> Vec<u8> {
    use zip::write::SimpleFileOptions;
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default();
        zip.start_file("fabric.mod.json", opts).unwrap();
        let meta = serde_json::json!({
            "schemaVersion": 1,
            "id": "review-test-mod",
            "version": "1.0.0",
            "depends": {
                depends_on: "*"
            }
        });
        std::io::Write::write_all(&mut zip, meta.to_string().as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

struct MapFetcher(BTreeMap<String, Vec<u8>>);

impl PackFileFetcher for MapFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
        self.0
            .get(url)
            .cloned()
            .ok_or_else(|| format!("unexpected fetch URL: {url}"))
    }
}

#[test]
fn apply_refuses_choices_that_differ_from_reviewed_preview() {
    let (root, ctx, dir) = fixture();
    write(&dir, CONFIG, b"player config");
    let source = archive(root.path(), "kit", &[(CONFIG, b"pack config")]);
    let service = PackService::new(ctx);

    let reviewed = service.plan("inst", PackOperation::Add(source)).unwrap();
    assert_eq!(
        reviewed
            .preview()
            .files
            .get(CONFIG)
            .map(|f| f.sha256.as_str()),
        Some(sha2_256_hex(b"player config").as_str()),
        "initial plan preview must default to keeping the player's file"
    );

    let mut unreviewed_choices = ReviewChoices::default();
    unreviewed_choices
        .files
        .insert(CONFIG.into(), Some(sha2_256_hex(b"pack config")));
    let changed = service.replan(&reviewed, &unreviewed_choices).unwrap();
    assert_eq!(
        changed.preview().files[CONFIG].sha256,
        sha2_256_hex(b"pack config")
    );
    service.apply(&reviewed).unwrap();
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"player config");
    assert_eq!(
        service.apply(&changed).unwrap_err().code(),
        "ERR_PACK_REVIEW_STALE"
    );
}

#[test]
fn apply_refuses_unreviewed_apply_anyway_when_preview_not_applicable() {
    let (root, ctx, dir) = fixture();
    let jar = fabric_jar("missing-required-lib");
    let source = mod_archive(root.path(), "broken-kit", "mods/broken.jar", &jar);
    let service = PackService::new(ctx);

    let reviewed = service.plan("inst", PackOperation::Add(source)).unwrap();
    assert!(reviewed.preview().broken);
    assert!(!reviewed.preview().applicable);

    let bypass = ReviewChoices {
        apply_anyway: true,
        ..Default::default()
    };
    let result = service.apply(&reviewed);
    assert!(
        result.is_err(),
        "apply must not accept apply_anyway=true against a preview that was not applicable"
    );
    assert!(read_state(&dir).members.is_empty());
    assert!(!dir.join("mods/broken.jar").exists());
    let accepted = service.replan(&reviewed, &bypass).unwrap();
    assert!(accepted.preview().applicable);
    service.apply(&accepted).unwrap();
    assert!(dir.join("mods/broken.jar").is_file());
}

#[test]
fn legacy_adapter_keep_ours_preserves_modified_mod_across_pack_rename() {
    let (root, ctx, dir) = fixture();
    fs::remove_file(dir.join(pack_state::FILE_NAME)).unwrap();
    stamp_legacy_origin(&dir);

    let base_bytes = b"base-mod-v1";
    let ours_bytes = b"player-patched-mod-v1";
    let theirs_bytes = b"pack-mod-v2";
    let base_path = "mods/foo-1.0.jar";
    let theirs_path = "mods/foo-2.0.jar";

    write(&dir, base_path, ours_bytes);
    let mut entry = crate::pack_planner::entry_for_artifact(base_path, &sha2_256_hex(ours_bytes));
    entry.modrinth_id = Some("project".into());
    entry.pack_managed = true;
    let mut manifest = helpers::read_manifest(&dir.join("instance_manifest.json")).unwrap();
    manifest.mods.push(entry);
    helpers::atomic_write_manifest(&dir.join("instance_manifest.json"), &manifest).unwrap();

    let mut conn = ctx.db().unwrap();
    replace_instance_pack_files(
        &conn,
        "inst",
        &[InstancePackFile {
            relative_path: base_path.into(),
            sha256: sha2_256_hex(base_bytes),
            size: base_bytes.len() as u64,
        }],
    )
    .unwrap();

    let url = "https://cdn.modrinth.com/data/project/versions/v2/foo-2.0.jar";
    let mrpack = build_mrpack(
        root.path(),
        "v2",
        vec![(
            theirs_path,
            &sha1_hex(theirs_bytes),
            &sha512_hex(theirs_bytes),
            &serde_json::json!([url]).to_string(),
        )],
        vec![],
    );
    let fetcher = MapFetcher(BTreeMap::from([(url.into(), theirs_bytes.to_vec())]));
    let staged = root.path().join("staged");
    let guard = InstanceGuard::for_mutation(&ctx, "inst", "legacy pack update test").unwrap();
    let resolutions = BTreeMap::from([("mod:project".into(), ConflictResolution::KeepOurs)]);
    let legacy = preview_pack_update(&conn, "inst", &dir, &mrpack).unwrap();
    assert!(legacy.plan.conflicts.iter().any(|conflict| {
        conflict.key == "mod:project"
            && conflict.kind == crate::pack_merge::ConflictKind::BothModified
    }));

    let outcome = update_pack(
        &guard,
        Some(&ctx),
        &mut conn,
        "inst",
        &dir,
        &mrpack,
        &staged,
        &resolutions,
        &fetcher,
        true,
    );
    assert!(
        matches!(outcome, PackUpdateOutcome::Updated { .. }),
        "unexpected outcome: {outcome:?}"
    );
    assert_eq!(
        fs::read(dir.join(base_path)).unwrap(),
        ours_bytes,
        "KeepOurs must keep the player's modified mod instead of overwriting with pack rename"
    );
    assert!(
        !dir.join(theirs_path).exists(),
        "the pack's renamed replacement must not be installed when the player chose KeepOurs"
    );
}

#[test]
fn empty_update_archive_does_not_erase_member_files() {
    let (root, ctx, dir) = fixture();
    let service = PackService::new(ctx);
    apply(
        &service,
        PackOperation::Add(archive(root.path(), "v1", &[(CONFIG, b"v1")])),
    );
    let member_id = read_state(&dir).members.remove(0).member_id;
    let empty = archive(root.path(), "empty-v2", &[]);

    let outcome = service
        .plan(
            "inst",
            PackOperation::UpdateFromFile {
                member_id,
                archive: empty,
            },
        )
        .and_then(|plan| service.apply(&plan));
    assert_eq!(outcome.unwrap_err().code(), "ERR_PACK_UPDATE_EMPTY");
    assert_eq!(fs::read(dir.join(CONFIG)).unwrap(), b"v1");
}

#[test]
fn displaced_bytes_not_pruned_when_layer_hash_differs_only_in_case() {
    let (root, ctx, dir) = fixture();
    write(&dir, CONFIG, b"player");
    let service = PackService::new(ctx);
    let plan = service
        .plan(
            "inst",
            PackOperation::Add(archive(root.path(), "kit-a", &[(CONFIG, b"kit-a")])),
        )
        .unwrap();
    let mut take = ReviewChoices::default();
    take.files
        .insert(CONFIG.into(), Some(sha2_256_hex(b"kit-a")));
    let reviewed = service.replan(&plan, &take).unwrap();
    service.apply(&reviewed).unwrap();

    let player_hash = sha2_256_hex(b"player");
    let displaced = dir.join(pack_state::DISPLACED_DIR).join(&player_hash);
    assert!(displaced.is_file());

    let mut state = read_state(&dir);
    for layer in state.layers.get_mut(CONFIG).unwrap() {
        if layer.source == pack_state::LayerSource::Player {
            layer.sha256 = player_hash.to_ascii_uppercase();
        }
    }
    pack_state::write_unpublished(&dir, &state).unwrap();
    assert!(read_state(&dir).layers[CONFIG]
        .iter()
        .any(|layer| layer.sha256 == player_hash));

    apply(
        &service,
        PackOperation::Add(archive(
            root.path(),
            "kit-b",
            &[("config/other.toml", b"kit-b")],
        )),
    );
    assert!(
        displaced.is_file(),
        "displaced bytes still referenced by a layer (case-insensitive sha256) must not be pruned"
    );
}
