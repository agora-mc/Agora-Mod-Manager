//! Adversarial review tests for MASTER_SPEC §34.3 pack state storage (M1).
//!
//! Each test asserts the behavior required by §34.3 and is named after the
//! defect it exposes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use tempfile::TempDir;

use crate::pack_state::{
    self, BaselineFile, FileLayer, LayerSource, PackMember, PackPins, PackRevision, PackRole,
    PackSource, PackState, DISPLACED_DIR, ERR_PACK_STATE_INVALID, FILE_NAME, FORMAT_VERSION,
};

fn valid_sha(ch: char) -> String {
    std::iter::repeat_n(ch, 64).collect()
}

fn base_member(baseline: Vec<BaselineFile>) -> PackMember {
    PackMember {
        member_id: "base".into(),
        role: PackRole::Base,
        kit: false,
        source: PackSource {
            provider: "modrinth".into(),
            project: Some("proj-1".into()),
            display_name: "Base Pack".into(),
        },
        revision: PackRevision {
            version_id: Some("v1".into()),
            version_number: Some("1.0.0".into()),
            archive_sha256: None,
        },
        pins: PackPins {
            minecraft: Some("1.21".into()),
            loader: Some("fabric".into()),
            loader_version: Some("0.16.0".into()),
        },
        adapted_to: None,
        installed_at: "2026-01-01T00:00:00Z".into(),
        baseline,
    }
}

fn state_with_layers(layers: BTreeMap<String, Vec<FileLayer>>) -> PackState {
    PackState {
        format_version: FORMAT_VERSION,
        members: vec![base_member(vec![BaselineFile {
            path: "config/a.toml".into(),
            sha256: valid_sha('a'),
            size: 4,
            project: None,
            version_id: None,
        }])],
        overrides: BTreeMap::new(),
        user_wanted: BTreeSet::new(),
        same_mod: Vec::new(),
        layers,
    }
}

#[test]
fn pack_state_layers_reject_path_traversal_absolute_drive_and_unc() {
    for bad_path in [
        "../outside.txt",
        "config/../../outside.txt",
        "/etc/passwd",
        r"C:\Windows\win.ini",
        r"C:relative.txt",
        r"\\server\share\evil.toml",
        "config/trailing-dot.",
        "CON",
        "",
    ] {
        let tmp = TempDir::new().unwrap();
        let inst = tmp.path().join("inst");
        fs::create_dir_all(&inst).unwrap();

        let mut layers = BTreeMap::new();
        layers.insert(
            bad_path.to_string(),
            vec![FileLayer {
                source: LayerSource::Player,
                sha256: valid_sha('b'),
            }],
        );
        let state = state_with_layers(layers);
        fs::write(inst.join(FILE_NAME), serde_json::to_vec(&state).unwrap()).unwrap();

        let err = pack_state::read_existing(&inst).expect_err(&format!(
            "layer key {bad_path:?} escapes or violates strict path rules and must fail closed"
        ));
        assert_eq!(err.code(), ERR_PACK_STATE_INVALID, "{bad_path:?}: {err}");

        let out_dir = tmp.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let write_err = pack_state::write_unpublished(&out_dir, &state)
            .expect_err(&format!("write_unpublished must refuse layer key {bad_path:?}"));
        assert_eq!(
            write_err.code(),
            ERR_PACK_STATE_INVALID,
            "{bad_path:?}: {write_err}"
        );
    }
}

#[test]
fn pack_state_layers_reject_non_hash_displaced_object_names() {
    for bad_hash in [
        "../outside",
        r"..\..\outside",
        "old",
        "not-a-sha256",
        &"g".repeat(64),
        "",
    ] {
        let tmp = TempDir::new().unwrap();
        let inst = tmp.path().join("inst");
        fs::create_dir_all(&inst).unwrap();

        let mut layers = BTreeMap::new();
        layers.insert(
            "config/a.toml".to_string(),
            vec![FileLayer {
                source: LayerSource::Player,
                sha256: bad_hash.to_string(),
            }],
        );
        let state = state_with_layers(layers);
        fs::write(inst.join(FILE_NAME), serde_json::to_vec(&state).unwrap()).unwrap();

        let err = pack_state::read_existing(&inst).expect_err(&format!(
            "non-hash displaced object name {bad_hash:?} must be rejected"
        ));
        assert_eq!(err.code(), ERR_PACK_STATE_INVALID, "{bad_hash:?}: {err}");
    }
}

#[test]
fn pack_state_layers_reject_duplicate_normalized_paths_and_dangling_members() {
    // 1. Two keys that name the same path after separator normalization.
    let tmp = TempDir::new().unwrap();
    let inst = tmp.path().join("inst-dup");
    fs::create_dir_all(&inst).unwrap();
    let mut dup_layers = BTreeMap::new();
    dup_layers.insert(
        "config/a.toml".into(),
        vec![FileLayer {
            source: LayerSource::Player,
            sha256: valid_sha('1'),
        }],
    );
    dup_layers.insert(
        r"config\a.toml".into(),
        vec![FileLayer {
            source: LayerSource::Member("base".into()),
            sha256: valid_sha('2'),
        }],
    );
    let dup_state = state_with_layers(dup_layers);
    fs::write(inst.join(FILE_NAME), serde_json::to_vec(&dup_state).unwrap()).unwrap();
    let err = pack_state::read_existing(&inst)
        .expect_err("duplicate normalized layer paths must fail closed");
    assert_eq!(err.code(), ERR_PACK_STATE_INVALID, "{err}");

    // 2. A layer entry referencing a member_id that does not exist in `members`.
    let inst2 = tmp.path().join("inst-dangling");
    fs::create_dir_all(&inst2).unwrap();
    let mut dangling_layers = BTreeMap::new();
    dangling_layers.insert(
        "config/a.toml".into(),
        vec![FileLayer {
            source: LayerSource::Member("nonexistent-member".into()),
            sha256: valid_sha('3'),
        }],
    );
    let dangling_state = state_with_layers(dangling_layers);
    fs::write(
        inst2.join(FILE_NAME),
        serde_json::to_vec(&dangling_state).unwrap(),
    )
    .unwrap();
    let err2 = pack_state::read_existing(&inst2)
        .expect_err("layer referencing an unknown member_id must fail closed");
    assert_eq!(err2.code(), ERR_PACK_STATE_INVALID, "{err2}");
}

#[cfg(any(windows, unix))]
#[test]
fn pack_state_rejects_baseline_and_layer_paths_through_junction_or_symlink() {
    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("escape.jar"), b"outside").unwrap();

    let inst = tmp.path().join("inst");
    fs::create_dir_all(&inst).unwrap();
    let mods_link = inst.join("mods");
    make_dir_link(&outside, &mods_link);

    let state = PackState {
        format_version: FORMAT_VERSION,
        members: vec![base_member(vec![BaselineFile {
            path: "mods/escape.jar".into(),
            sha256: valid_sha('a'),
            size: 7,
            project: None,
            version_id: None,
        }])],
        overrides: BTreeMap::new(),
        user_wanted: BTreeSet::new(),
        same_mod: Vec::new(),
        layers: BTreeMap::new(),
    };
    fs::write(inst.join(FILE_NAME), serde_json::to_vec(&state).unwrap()).unwrap();

    let err = pack_state::read_existing(&inst)
        .expect_err("baseline path traversing a junction/symlink must be rejected");
    assert_eq!(err.code(), ERR_PACK_STATE_INVALID, "{err}");
}

#[cfg(any(windows, unix))]
#[test]
fn snapshot_create_does_not_follow_junction_or_symlink_at_displaced_dir() {
    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside-secret");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), b"do not capture").unwrap();

    let inst = tmp.path().join("inst");
    fs::create_dir_all(inst.join("mods")).unwrap();
    fs::write(inst.join("mods/ok.jar"), b"ok").unwrap();
    make_dir_link(&outside, &inst.join(DISPLACED_DIR));

    let tracked = &["mods", FILE_NAME, DISPLACED_DIR];
    if let Ok(snap) = crate::snapshot::create_snapshot(&inst, Some("junction-check"), tracked) {
        let index = crate::snapshot::snapshot_file_index(&inst, &snap.id).unwrap();
        assert!(
            !index
                .iter()
                .any(|entry| entry.path.contains("secret.txt")),
            "snapshot followed junction/symlink at {DISPLACED_DIR} and captured external file: {index:?}"
        );
    }

    // Also test a junction nested inside `.agora-displaced/`.
    let inst2 = tmp.path().join("inst-nested");
    fs::create_dir_all(inst2.join("mods")).unwrap();
    fs::create_dir_all(inst2.join(DISPLACED_DIR)).unwrap();
    make_dir_link(&outside, &inst2.join(DISPLACED_DIR).join("sub"));

    if let Ok(snap2) = crate::snapshot::create_snapshot(&inst2, Some("nested-junction"), tracked) {
        let index2 = crate::snapshot::snapshot_file_index(&inst2, &snap2.id).unwrap();
        assert!(
            !index2
                .iter()
                .any(|entry| entry.path.contains("secret.txt")),
            "snapshot followed nested junction/symlink inside {DISPLACED_DIR}: {index2:?}"
        );
    }
}

#[test]
fn backup_export_excludes_displaced_bytes_by_default() {
    let tmp = TempDir::new().unwrap();
    let inst = tmp.path().join("inst");
    fs::create_dir_all(inst.join("mods")).unwrap();
    fs::create_dir_all(inst.join(DISPLACED_DIR)).unwrap();
    fs::write(inst.join("mods/a.jar"), b"mod-a").unwrap();

    let displaced_bytes = b"previous player config";
    let displaced_hash = crate::snapshot::sha256_hex(displaced_bytes);
    fs::write(inst.join(DISPLACED_DIR).join(&displaced_hash), displaced_bytes).unwrap();

    let mut layers = BTreeMap::new();
    layers.insert(
        "config/a.toml".into(),
        vec![FileLayer {
            source: LayerSource::Player,
            sha256: displaced_hash.clone(),
        }],
    );
    let state = state_with_layers(layers);
    fs::write(inst.join(FILE_NAME), serde_json::to_vec(&state).unwrap()).unwrap();

    let tracked = &["mods", FILE_NAME, DISPLACED_DIR];
    let snap = crate::snapshot::create_snapshot(&inst, Some("export-check"), tracked).unwrap();
    let export_dir = tmp.path().join("exports");
    let artifact = crate::backup::export_snapshot(&inst, &snap.id, &export_dir, tracked).unwrap();

    let file = fs::File::open(&artifact).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    let mut names = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).unwrap();
        names.push(entry.name().unwrap().to_string());
    }
    assert!(
        names.iter().any(|name| name == FILE_NAME),
        "exported archive must still carry {FILE_NAME}: {names:?}"
    );
    assert!(
        !names
            .iter()
            .any(|name| name == DISPLACED_DIR || name.starts_with(&format!("{DISPLACED_DIR}/"))),
        "MASTER_SPEC §34.3: export must leave {DISPLACED_DIR}/ out unless asked, got: {names:?}"
    );
    // Keep unused import warning silent if `Read` isn't needed elsewhere.
    let _ = archive.by_name(FILE_NAME).unwrap().bytes().count();
}

#[cfg(windows)]
fn make_dir_link(target: &Path, link: &Path) {
    junction::create(target, link).unwrap();
}

#[cfg(unix)]
fn make_dir_link(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}
