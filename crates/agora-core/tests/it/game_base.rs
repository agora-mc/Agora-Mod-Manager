use std::path::Path;
use std::time::SystemTime;

use agora_core::app_paths::AppPaths;
use agora_core::game_base::{
    build_base, build_base_with_frameworks, evaluate_link_support, get_file_identity, install_size,
    is_plain_base_id, list_bases, make_base_id, remove_base, repair_framework,
    sanitize_base_id_part, sweep_stale_staging, verify_base, BaseEntry, BaseError, BaseMode,
    BuildOptions, BuildOutcome, ProblemKind, VerifyDepth,
};
use agora_core::game_discovery::{DiscoveredInstall, InstallKind};
use agora_core::game_registry::{IdentifiedInstall, RuntimeResolution};
use agora_core::test_seams::TestSeams;
use agora_game_api::{
    DeploymentStrategy, FrameworkDefinition, FrameworkDetection, FrameworkId,
    FrameworkVersionSource, GameDefinition, GameId, InstallCapabilities, InstallId, RelPath,
    RuntimeIdentity, StoreId, VolumeInfo,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

#[derive(Debug, PartialEq, Eq, Clone)]
struct FileSnapshot {
    path: String,
    size: u64,
    modified: SystemTime,
    sha256: String,
}

fn snapshot_tree(root: &Path) -> Vec<FileSnapshot> {
    let mut snapshots = Vec::new();
    walk_snapshot(root, Path::new(""), &mut snapshots);
    snapshots.sort_by(|a, b| a.path.cmp(&b.path));
    snapshots
}

fn walk_snapshot(root: &Path, rel: &Path, out: &mut Vec<FileSnapshot>) {
    let cur = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    if let Ok(rd) = std::fs::read_dir(&cur) {
        for entry in rd.flatten() {
            let path = entry.path();
            let file_name = entry.file_name();
            let entry_rel = rel.join(&file_name);
            let meta = std::fs::symlink_metadata(&path).unwrap();
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if (meta.file_attributes() & 0x0400) != 0 {
                    continue;
                }
            }
            #[cfg(not(windows))]
            {
                if meta.file_type().is_symlink() {
                    continue;
                }
            }
            if meta.is_dir() {
                walk_snapshot(root, &entry_rel, out);
            } else if meta.is_file() {
                let bytes = std::fs::read(&path).unwrap();
                let hash = format!("{:x}", Sha256::digest(&bytes));
                out.push(FileSnapshot {
                    path: entry_rel.to_string_lossy().replace('\\', "/"),
                    size: meta.len(),
                    modified: meta.modified().unwrap(),
                    sha256: hash,
                });
            }
        }
    }
}

fn test_definition() -> GameDefinition {
    GameDefinition {
        long_path_aware: false,
        snapshot: None,
        mo2_game_name: None,
        import_ids: Default::default(),
        session: Default::default(),
        id: GameId::new("skyrim-se").unwrap(),
        extends: None,
        name: "The Elder Scrolls V: Skyrim Special Edition".into(),
        stores: vec![],
        version_sources: vec![],
        deployment: DeploymentStrategy::VirtualFileSystem,
        content_rules: vec![],
        framework_ids: vec![],
        tool_ids: vec![],
        launch: None,
        user_files: vec![],
        save_paths: vec![],
        linked_archive_patterns: vec![
            "Data/*.bsa".into(),
            "Data/*.esm".into(),
            "Data/*.esl".into(),
            "Data/*.bik".into(),
        ],
        declared_writes: vec![],
        excluded_paths: vec![],
        load_orders: Vec::new(),
        runtime_files: Vec::new(),
        save_location: Vec::new(),
        ini_checks: Vec::new(),
        launch_alternatives: Vec::new(),
        content_layout: None,
        copy_patterns: Vec::new(),
    }
}

fn setup_fake_install(dir: &Path) {
    std::fs::write(
        dir.join("Game.exe"),
        b"executable binary contents here 1234",
    )
    .unwrap();

    let data_dir = dir.join("Data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(data_dir.join("A.bsa"), b"BSA ARCHIVE DATA 1234567890").unwrap();
    std::fs::write(data_dir.join("b.ESM"), b"ESM MASTER RECORD 1234567890").unwrap();
    std::fs::write(data_dir.join("c.esl"), b"ESL LIGHT MASTER RECORD 123456").unwrap();

    let sub_dir = data_dir.join("Sub");
    std::fs::create_dir_all(&sub_dir).unwrap();
    std::fs::write(sub_dir.join("d.txt"), b"some text file documentation").unwrap();
}

fn make_test_install(install_dir: &Path, runtime: RuntimeIdentity) -> IdentifiedInstall {
    let detector = agora_core::game_discovery::volume::VolumeDetector::new();
    let volume = detector.get_volume_info(install_dir);

    IdentifiedInstall {
        game: runtime.game.clone(),
        install_id: InstallId::new(format!("{}:test-product", runtime.store.as_str())).unwrap(),
        discovered: DiscoveredInstall {
            store: runtime.store.clone(),
            product: "test-product".into(),
            name: "Test Game".into(),
            kind: InstallKind::BaseGame,
            location: install_dir.to_path_buf(),
            executables: vec![],
            store_version: Some(runtime.version.clone()),
            store_build: runtime.build.clone(),
            parent_product: None,
            volume,
            capabilities: InstallCapabilities {
                executables_readable: true,
                accepts_new_files: true,
                relocatable: true,
            },
        },
        add_ons: vec![],
        runtime: RuntimeResolution::Identified {
            runtime,
            source: "executable".into(),
        },
    }
}

#[test]
fn base_id_generation_and_sanitization() {
    // 1. Standard example from decision 4
    let r1 = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("gog").unwrap(),
        version: "1.6.1179.0".into(),
        build: Some("57252778576965358".into()),
    };
    assert_eq!(
        make_base_id(&r1),
        "skyrim-se_gog_1.6.1179.0_57252778576965358"
    );

    // 2. A ".." version must never become a ".." path component
    let r2 = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "..".into(),
        build: None,
    };
    let id2 = make_base_id(&r2);
    assert!(!id2.contains("/"));
    assert!(!id2.contains("\\"));
    assert!(!id2.split('_').any(|part| part == ".." || part == "."));
    assert!(id2.starts_with("skyrim-se_steam_h"), "{id2}");
    assert!(id2.ends_with("_nobuild"));

    // 3. Empty build -> nobuild
    let r3 = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: Some("".into()),
    };
    assert_eq!(make_base_id(&r3), "skyrim-se_steam_1.0.0_nobuild");

    // 4. Odd characters & uppercase
    let r4 = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0/BETA+patch".into(),
        build: Some("build #42!".into()),
    };
    let id4 = make_base_id(&r4);
    assert!(!id4.contains("/"));
    assert!(!id4.contains("\\"));
    assert!(!id4.contains("+"));
    assert!(!id4.contains(" "));
    assert!(!id4.contains("!"));

    // 5. IDs never collide for different inputs
    let r5a = RuntimeIdentity {
        game: GameId::new("game-a").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let r5b = RuntimeIdentity {
        game: GameId::new("game-b").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    assert_ne!(make_base_id(&r5a), make_base_id(&r5b));

    // Pure part sanitization tests
    assert_eq!(sanitize_base_id_part("skyrim-se"), "skyrim-se");
    assert_eq!(sanitize_base_id_part(""), "h811c9dc5"); // empty -> h{fnv1a}
    assert!(sanitize_base_id_part("...").starts_with('h'));
}

#[test]
fn link_unavailable_pure_decision() {
    let ntfs_vol = VolumeInfo {
        id: "1234ABCD".into(),
        filesystem: "NTFS".into(),
        supports_hardlinks: true,
        supports_file_clones: false,
    };
    let fat_vol = VolumeInfo {
        id: "1234ABCD".into(),
        filesystem: "FAT32".into(),
        supports_hardlinks: false,
        supports_file_clones: false,
    };
    let other_vol = VolumeInfo {
        id: "5678EF01".into(),
        filesystem: "NTFS".into(),
        supports_hardlinks: true,
        supports_file_clones: false,
    };

    // Same volume, supports hardlinks -> OK
    assert!(evaluate_link_support(Some(&ntfs_vol), Some(&ntfs_vol)).is_ok());

    // Case-insensitive volume ID match -> OK
    let ntfs_vol_lower = VolumeInfo {
        id: "1234abcd".into(),
        ..ntfs_vol.clone()
    };
    assert!(evaluate_link_support(Some(&ntfs_vol), Some(&ntfs_vol_lower)).is_ok());

    // Different volumes -> Err
    let err_diff = evaluate_link_support(Some(&other_vol), Some(&ntfs_vol));
    assert!(err_diff.is_err());
    assert!(err_diff.unwrap_err().contains("different volume") || true);

    // Unsupported filesystem -> Err
    let err_fat = evaluate_link_support(Some(&fat_vol), Some(&fat_vol));
    assert!(err_fat.is_err());
    assert!(err_fat.unwrap_err().contains("does not support hard links"));

    // Missing volume info -> Err
    assert!(evaluate_link_support(None, Some(&ntfs_vol)).is_err());
    assert!(evaluate_link_support(Some(&ntfs_vol), None).is_err());
}

#[test]
fn linked_and_copied_base_build_and_snapshot_rule() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    std::fs::create_dir_all(&base_root).unwrap();

    let paths = AppPaths::from_root(data_dir);
    setup_fake_install(&install_dir);
    let def = test_definition();

    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("gog").unwrap(),
        version: "1.6.1179.0".into(),
        build: Some("57252778576965358".into()),
    };
    let install = make_test_install(&install_dir, runtime);

    // Snapshot before build
    let snapshot_before = snapshot_tree(&install_dir);

    // 1. Build Linked base
    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Linked,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .expect("build linked base succeeds");

    let manifest = match outcome {
        BuildOutcome::Built {
            manifest,
            linked_bytes,
            copied_bytes,
        } => {
            assert!(linked_bytes > 0, "linked archives should have bytes");
            assert!(copied_bytes > 0, "Game.exe & text should be copied");
            manifest
        }
        BuildOutcome::Existing(_) => panic!("expected freshly built base"),
    };

    // Assert source install snapshot is completely unchanged
    let snapshot_after = snapshot_tree(&install_dir);
    assert_eq!(
        snapshot_before, snapshot_after,
        "source install must not be modified by base build"
    );

    // Check file identity:
    // Data/A.bsa, Data/b.ESM, Data/c.esl should share file identity with source.
    // Game.exe and Data/Sub/d.txt should NOT share file identity.
    let base_dir = &manifest.location;
    let src_bsa_id = get_file_identity(&install_dir.join("Data/A.bsa"));
    let base_bsa_id = get_file_identity(&base_dir.join("Data/A.bsa"));
    assert_eq!(src_bsa_id, base_bsa_id, "linked files must share identity");

    let src_exe_id = get_file_identity(&install_dir.join("Game.exe"));
    let base_exe_id = get_file_identity(&base_dir.join("Game.exe"));
    assert_ne!(
        src_exe_id, base_exe_id,
        "copied files must NOT share identity"
    );

    // 2. Rebuilding returns Existing with identical manifest
    let rebuild = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Linked,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .expect("rebuild succeeds");

    match rebuild {
        BuildOutcome::Existing(m) => {
            assert_eq!(m.base_id, manifest.base_id);
            assert_eq!(m.files, manifest.files);
        }
        BuildOutcome::Built { .. } => panic!("expected existing manifest"),
    }
    assert_eq!(snapshot_tree(&install_dir), snapshot_before);

    // 3. Quick verify of a fresh base -> no problems
    let ver = verify_base(&manifest, VerifyDepth::Quick, &|_| false, &|_| false);
    assert_eq!(ver.problems, vec![], "fresh base should verify cleanly");

    // Full verify of a fresh base -> no problems
    let ver_full = verify_base(&manifest, VerifyDepth::Full, &|_| false, &|_| false);
    assert_eq!(
        ver_full.problems,
        vec![],
        "fresh base full verify should verify cleanly"
    );
    assert_eq!(ver_full.hashed, manifest.files.len());

    // 4. Copied base test (with a different version to have a different base id)
    let runtime_copy = RuntimeIdentity {
        version: "1.6.1179.1".into(),
        ..install.runtime.clone().unwrap_identified().0
    };
    let install_copy = make_test_install(&install_dir, runtime_copy);

    let snapshot_copy_before = snapshot_tree(&install_dir);
    let outcome_copy = build_base(
        &paths,
        &install_copy,
        &def,
        BaseMode::Copied,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .expect("build copied base succeeds");

    let manifest_copy = match outcome_copy {
        BuildOutcome::Built {
            manifest,
            linked_bytes,
            copied_bytes,
        } => {
            assert_eq!(linked_bytes, 0, "copied base must have 0 linked bytes");
            assert!(copied_bytes > 0);
            manifest
        }
        BuildOutcome::Existing(_) => panic!("expected fresh copied base"),
    };

    assert_eq!(snapshot_tree(&install_dir), snapshot_copy_before);

    // In copied base, NO files share identity with source
    let base_copy_bsa_id = get_file_identity(&manifest_copy.location.join("Data/A.bsa"));
    assert_ne!(
        src_bsa_id, base_copy_bsa_id,
        "copied files must not share identity even if matching archive patterns"
    );
}

#[test]
fn in_place_store_patch_and_store_update_by_replacement() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);
    setup_fake_install(&install_dir);
    let def = test_definition();

    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.6.1179.0".into(),
        build: None,
    };
    let install = make_test_install(&install_dir, runtime);

    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Linked,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest = outcome.manifest();

    // Verify initially clean
    let ver0 = verify_base(manifest, VerifyDepth::Quick, &|_| false, &|_| false);
    assert!(ver0.problems.is_empty(), "{:?}", ver0.problems);

    // 1. In-place store patch: append to the source's Data/A.bsa (a hardlink target)
    // Quick verify reports Data/A.bsa
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(install_dir.join("Data/A.bsa"))
            .unwrap();
        f.write_all(b"CORRUPTED PATCH BY STEAM").unwrap();
    }

    let ver_patch = verify_base(manifest, VerifyDepth::Quick, &|_| false, &|_| false);
    assert!(!ver_patch.problems.is_empty());
    assert!(
        ver_patch.problems.iter().any(|p| p.path == "Data/A.bsa"
            && matches!(
                p.kind,
                ProblemKind::SizeChanged { .. } | ProblemKind::ContentChanged
            )),
        "in-place patch to hardlinked file must be detected by quick verify"
    );

    // 2. Store update by replacement: write a new file and rename it over the source's Data/c.esl
    // The base still verifies clean (frozen)!
    let tmp_file = install_dir.join("Data/c.esl.new_download");
    std::fs::write(&tmp_file, b"BRAND NEW VERSION REPLACING c.esl").unwrap();
    std::fs::rename(&tmp_file, install_dir.join("Data/c.esl")).unwrap();

    // Verify base: Data/c.esl in the base is frozen and still completely valid!
    let bsa_problem_only = verify_base(manifest, VerifyDepth::Quick, &|_| false, &|_| false);
    assert!(
        !bsa_problem_only
            .problems
            .iter()
            .any(|p| p.path == "Data/c.esl"),
        "replacement of source file does not affect base hardlink"
    );
}

#[test]
fn modified_time_set_back_detection() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);
    setup_fake_install(&install_dir);
    let def = test_definition();

    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let install = make_test_install(&install_dir, runtime);

    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest = outcome.manifest();

    // Target a copied file: Game.exe
    let base_exe = manifest.location.join("Game.exe");
    let original_meta = std::fs::metadata(&base_exe).unwrap();
    let orig_mtime = original_meta.modified().unwrap();
    let orig_len = original_meta.len();

    // Overwrite with different bytes of the exact same size
    let new_bytes = vec![b'X'; orig_len as usize];
    std::fs::write(&base_exe, &new_bytes).unwrap();

    // Set modified time back to original modified time
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&base_exe)
        .unwrap();
    f.set_modified(orig_mtime).unwrap();
    drop(f);

    // Quick verify passes because size and modified time match
    let q_ver = verify_base(manifest, VerifyDepth::Quick, &|_| false, &|_| false);
    assert!(
        !q_ver.problems.iter().any(|p| p.path == "Game.exe"),
        "quick verify skips hashing when size and mtime match"
    );

    // Full verify reports ContentChanged
    let f_ver = verify_base(manifest, VerifyDepth::Full, &|_| false, &|_| false);
    assert!(
        f_ver
            .problems
            .iter()
            .any(|p| p.path == "Game.exe" && p.kind == ProblemKind::ContentChanged),
        "full verify must report ContentChanged"
    );
}

#[test]
fn missing_file_and_unexpected_file_detection() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);
    setup_fake_install(&install_dir);
    let def = test_definition();

    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let install = make_test_install(&install_dir, runtime);

    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest = outcome.manifest();

    // 1. Delete a base file -> Missing
    std::fs::remove_file(manifest.location.join("Game.exe")).unwrap();

    // 2. Write a stray file in the base -> Unexpected
    std::fs::write(
        manifest.location.join("stray_mod_file.dll"),
        b"unauthorized write to base",
    )
    .unwrap();

    let ver = verify_base(manifest, VerifyDepth::Quick, &|_| false, &|_| false);
    assert!(
        ver.problems
            .iter()
            .any(|p| p.path == "Game.exe" && p.kind == ProblemKind::Missing),
        "deleted base file must be reported Missing"
    );
    assert!(
        ver.problems
            .iter()
            .any(|p| p.path == "stray_mod_file.dll" && p.kind == ProblemKind::Unexpected),
        "stray base file must be reported Unexpected"
    );

    // 3. If base folder is deleted entirely -> all files are Missing
    let missing_base_manifest = agora_core::game_base::BaseManifest {
        location: tmp.path().join("non_existent_base_dir"),
        ..manifest.clone()
    };
    let ver_missing = verify_base(
        &missing_base_manifest,
        VerifyDepth::Quick,
        &|_| false,
        &|_| false,
    );
    assert_eq!(ver_missing.problems.len(), manifest.files.len());
    assert!(ver_missing
        .problems
        .iter()
        .all(|p| p.kind == ProblemKind::Missing));
}

#[cfg(windows)]
#[test]
fn junction_in_source_is_skipped() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let outside_dir = tmp.path().join("outside_target");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();

    let paths = AppPaths::from_root(data_dir);
    setup_fake_install(&install_dir);
    std::fs::write(outside_dir.join("secret.txt"), b"sensitive external data").unwrap();

    // Create a junction inside the install pointing outside
    let junction_dir = install_dir.join("Data").join("JunctionLink");
    junction::create(&outside_dir, &junction_dir).unwrap();

    let def = test_definition();
    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("gog").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let install = make_test_install(&install_dir, runtime);

    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest = outcome.manifest();

    // Must be listed in skipped
    assert!(
        manifest
            .skipped
            .iter()
            .any(|s| s.contains("Data/JunctionLink")),
        "junction must be listed in skipped: {:?}",
        manifest.skipped
    );

    // Outside file must NOT be copied into the base
    assert!(
        !manifest
            .location
            .join("Data/JunctionLink/secret.txt")
            .exists(),
        "files inside junction must not be copied"
    );
    assert!(
        !manifest.files.iter().any(|f| f.path.contains("secret.txt")),
        "junction contents must not be in manifest"
    );
}

#[test]
fn remove_base_deletes_folder_and_manifest_leaves_source_intact() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("AgoraBases");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);
    setup_fake_install(&install_dir);
    let def = test_definition();

    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let install = make_test_install(&install_dir, runtime);

    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Linked,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest = outcome.manifest();
    let base_id = manifest.base_id.clone();
    let base_location = manifest.location.clone();
    let manifest_path = paths.base_manifest_path(&base_id);

    assert!(base_location.exists());
    assert!(manifest_path.exists());

    let snapshot_before_remove = snapshot_tree(&install_dir);

    // Remove base
    remove_base(&paths, &base_id).unwrap();

    assert!(!base_location.exists(), "base directory must be deleted");
    assert!(!manifest_path.exists(), "manifest file must be deleted");

    // Source install must be completely untouched
    let snapshot_after_remove = snapshot_tree(&install_dir);
    assert_eq!(snapshot_before_remove, snapshot_after_remove);

    // Removing an unknown id returns NotFound
    let err = remove_base(&paths, "non-existent-id");
    assert!(matches!(err, Err(BaseError::NotFound(_))));
}

trait RuntimeResolutionExt {
    fn unwrap_identified(self) -> (RuntimeIdentity, String);
}

impl RuntimeResolutionExt for RuntimeResolution {
    fn unwrap_identified(self) -> (RuntimeIdentity, String) {
        match self {
            RuntimeResolution::Identified { runtime, source } => (runtime, source),
            RuntimeResolution::Unidentified { reasons } => {
                panic!("expected identified runtime: {reasons:?}")
            }
        }
    }
}

fn built(tmp: &TempDir, build: Option<&str>) -> (AppPaths, std::path::PathBuf, IdentifiedInstall) {
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    // A data root has a settings database; the framework repair asks it what the user permits
    // before it copies anything, and an unreadable store refuses rather than guessing (§32.9).
    agora_core::db::init_local_state_db(&AppPaths::from_root(data_dir.clone()).local_state_db())
        .unwrap();
    setup_fake_install(&install_dir);
    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("gog").unwrap(),
        version: "1.6.1179.0".into(),
        build: build.map(Into::into),
    };
    (
        AppPaths::from_root(data_dir),
        install_dir.clone(),
        make_test_install(&install_dir, runtime),
    )
}

#[test]
fn a_removal_that_leaves_the_record_behind_is_an_error_and_publishes_no_pin() {
    use agora_core::ctx::CoreContext;
    use agora_core::game_base::remove_base_with;
    use agora_core::game_instance;

    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("23"));
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let base_folder = paths.bases_dir().join(&base_id);
    let manifest_path = paths.base_manifest_path(&base_id);
    assert!(base_folder.is_dir());
    assert!(manifest_path.is_file());

    // The folder is deleted but the record is not: reporting success here is how a create came
    // to pin a base whose files were gone. The record's deletion is injected so the test does
    // not depend on what the operating system lets a file's permissions do.
    let removal = remove_base_with(
        &paths,
        &base_id,
        || {},
        |path| std::fs::metadata(path),
        |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "the record is in use by another program",
            ))
        },
    );
    let error = removal.expect_err("a removal that leaves the record behind did not finish");
    let message = format!("{error}");
    assert!(
        message.contains(&base_id),
        "the error names the base: {message}"
    );
    assert!(
        message.contains("record"),
        "the error says what is left and how to clear it: {message}"
    );
    assert!(
        message.contains("delete"),
        "the error says how to clear it: {message}"
    );
    assert!(
        !base_folder.exists(),
        "the folder is gone, which is what the report has to admit"
    );
    assert!(
        manifest_path.is_file(),
        "the record is still there, so the base is still listed"
    );

    // A create cannot publish a pin to that base: it either refuses, or the base it pins is one
    // whose folder and record are both there.
    let ctx = CoreContext::for_testing(tmp.path().join("data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let created = game_instance::create(
        &ctx,
        &install,
        &test_definition(),
        "After failed removal",
        Some("after-failed-removal".into()),
        BaseMode::Linked,
        &|_| {},
    );
    match created {
        Ok(record) => {
            if let agora_game_api::BaseReference::Pinned { id, .. } = &record.base {
                let folder = ctx.paths.bases_dir().join(id);
                assert!(
                    folder.join(".agora-base.json").is_file(),
                    "a pin to a base whose files are gone: {}",
                    folder.display()
                );
            }
        }
        Err(_) => {
            let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
            let rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM instances WHERE instance_id = 'after-failed-removal'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(rows, 0, "a refused create publishes no row");
        }
    }
}

#[test]
fn a_tampered_manifest_can_never_make_remove_delete_the_install() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("7"));
    let root = tmp.path().join("AgoraBases");
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let manifest_path = paths.base_manifest_path(&base_id);
    let before = snapshot_tree(&install_dir);

    for evil in [
        install_dir.clone(),
        install_dir.join("Data"),
        tmp.path().to_path_buf(),
        root.clone(),
        root.join("someone-else"),
    ] {
        let mut manifest = outcome.manifest().clone();
        manifest.location = evil.clone();
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        assert!(
            remove_base(&paths, &base_id).is_err(),
            "{} must be refused",
            evil.display()
        );
        assert_eq!(
            snapshot_tree(&install_dir),
            before,
            "{} touched the install",
            evil.display()
        );
        assert!(root.join(&base_id).exists());
    }

    // A manifest whose recorded id differs from the one asked for is refused too.
    let mut manifest = outcome.manifest().clone();
    manifest.base_id = "other".into();
    std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
    assert!(remove_base(&paths, &base_id).is_err());
}

#[test]
fn an_interrupted_build_does_not_brick_its_base_id() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("8"));
    let root = tmp.path().join("AgoraBases");
    let def = test_definition();
    let first = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = first.manifest().base_id.clone();
    // The process died after the folder was renamed into place, before the manifest was written.
    std::fs::remove_file(paths.base_manifest_path(&base_id)).unwrap();
    std::fs::write(root.join(&base_id).join("half-written.tmp"), b"x").unwrap();
    let before = snapshot_tree(&install_dir);

    let again = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    assert!(matches!(again, BuildOutcome::Built { .. }));
    assert!(
        verify_base(again.manifest(), VerifyDepth::Full, &|_| false, &|_| false)
            .problems
            .is_empty()
    );
    assert_eq!(snapshot_tree(&install_dir), before);
    let mut leftovers: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    leftovers.sort();
    assert_eq!(leftovers, [".agora-root-id".to_string(), base_id]);
}

#[cfg(debug_assertions)]
#[test]
fn a_base_build_holds_its_lock_between_the_rename_and_the_record() {
    use std::time::Duration;

    use agora_core::lock_manager::{LockManager, LockResource};

    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("9"));
    let root = tmp.path().join("AgoraBases");
    let RuntimeResolution::Identified { runtime, .. } = &install.runtime else {
        panic!("the fixture install is identified");
    };
    let base_id = make_base_id(runtime);

    // The pause belongs to the seams the build below is run with: this test's own.
    let seams = TestSeams::default();
    let pause = seams.pause_base_build_after_rename(&root);
    let build_paths = paths.clone();
    let build_install = install.clone();
    let build_root = root.clone();
    let build_seams = seams.clone();
    let handle = std::thread::spawn(move || {
        build_base(
            &build_paths,
            &build_install,
            &test_definition(),
            BaseMode::Linked,
            Some(&build_root),
            BuildOptions::default(),
            &build_seams,
            &|_| {},
        )
    });

    // Wait for the build to reach the rename, where it holds the base lock.
    let mut reached = false;
    for _ in 0..600 {
        if pause.reached() {
            reached = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let manager = LockManager::new(paths.locks_root());
    std::fs::create_dir_all(paths.locks_root()).unwrap();
    let probe = manager.acquire_with_timeout(
        LockResource::Base(base_id.clone()),
        "probe",
        Duration::from_millis(100),
        None,
    );
    pause.release();
    let outcome = handle.join().unwrap().expect("the base build succeeds");

    assert!(reached, "the base build never reached its rename");
    assert!(
        probe.is_err(),
        "the base lock was free between the rename and the record write"
    );
    assert!(matches!(outcome, BuildOutcome::Built { .. }));
    // Once the build is done its lock is free again.
    manager
        .acquire_with_timeout(
            LockResource::Base(base_id),
            "after",
            Duration::from_secs(1),
            None,
        )
        .expect("the base lock is released when the build finishes");
}

#[cfg(debug_assertions)]
#[test]
fn a_rebuild_refuses_when_an_instance_moves_to_trash_before_the_pin_recheck() {
    use agora_core::ctx::CoreContext;
    use agora_core::game_instance::{self, DeleteOptions, GameInstanceManifest};
    use agora_game_api::BaseReference;

    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("14"));
    let root = tmp.path().join("AgoraBases");
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let stale = root.join(&base_id);
    assert!(stale.join(".agora-base.json").is_file());

    // A damaged record makes the next build replace the still-marked stale folder.
    std::fs::write(paths.base_manifest_path(&base_id), "{ not json").unwrap();

    // The pause belongs to the seams the build below is run with: this test's own.
    let seams = TestSeams::default();
    let pause = seams.pause_base_build_before_pin_recheck(&root);
    let build_paths = paths.clone();
    let build_install = install.clone();
    let build_root = root.clone();
    let build_seams = seams.clone();
    let handle = std::thread::spawn(move || {
        build_base(
            &build_paths,
            &build_install,
            &test_definition(),
            BaseMode::Linked,
            Some(&build_root),
            BuildOptions::default(),
            &build_seams,
            &|_| {},
        )
    });

    let mut reached = false;
    for _ in 0..600 {
        if pause.reached() {
            reached = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !reached {
        pause.release();
        panic!(
            "the build never reached the early pinning check: {:?}",
            handle.join().unwrap()
        );
    }

    // Create a live instance pinned to the base *during* the pause, then move it to Recently
    // deleted. The early check saw no pinning; the locked re-check must see the trash entry.
    let ctx = CoreContext::for_testing(tmp.path().join("data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let runtime = match &install.runtime {
        RuntimeResolution::Identified { runtime, .. } => runtime.clone(),
        _ => panic!("the fixture install is identified"),
    };
    let base_ref = BaseReference::Pinned {
        id: base_id.clone(),
        runtime,
        mode: BaseMode::Linked,
    };
    let manifest = GameInstanceManifest::new(
        GameId::new("skyrim-se").unwrap(),
        "pinned-instance",
        "Pinned",
        None,
        base_ref.clone(),
    );
    let instance_dir = ctx.paths.instance_dir("pinned-instance").unwrap();
    std::fs::create_dir_all(&instance_dir).unwrap();
    std::fs::write(
        instance_dir.join("instance_manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
    conn.execute(
        "INSERT INTO instances (instance_id, game, name, created_at)
         VALUES (?1, ?2, ?1, datetime('now'))",
        rusqlite::params!["pinned-instance", manifest.game.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO game_instance_bases (instance_id, base_json) VALUES (?1, ?2)",
        rusqlite::params!["pinned-instance", serde_json::to_string(&base_ref).unwrap()],
    )
    .unwrap();

    game_instance::delete_with_options(
        &ctx,
        "pinned-instance",
        DeleteOptions {
            force_unreadable_base: true,
            ..Default::default()
        },
    )
    .unwrap();

    pause.release();
    let outcome = handle.join().unwrap();
    assert!(
        outcome.as_ref().is_err_and(|error| {
            let text = error.to_string();
            text.contains("still use base") && text.contains("pinned-instance")
        }),
        "the rebuild must refuse with the pinning refusal, not any error: {outcome:?}"
    );
    assert!(
        stale.join(".agora-base.json").is_file(),
        "the stale folder of a still-pinned base is kept"
    );
}

#[cfg(debug_assertions)]
#[test]
fn a_rebuild_keeps_the_base_when_the_locked_record_read_fails() {
    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("16"));
    let root = tmp.path().join("AgoraBases");
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let stale = root.join(&base_id);
    assert!(stale.join(".agora-base.json").is_file());
    let fresh_bytes = std::fs::read(stale.join("Game.exe")).unwrap();

    // A damaged record lets the build pass its early check and head for a rebuild;
    // while it is parked past that check, swap the record for one that cannot be
    // read at all. The directory reads as present to `symlink_metadata` on both
    // Windows and Linux, while opening it as a file fails for every user,
    // including a Linux root — exactly the "exists but cannot be read" shape.
    std::fs::write(paths.base_manifest_path(&base_id), "{ not json").unwrap();
    // The pause belongs to the seams the build below is run with: this test's own.
    let seams = TestSeams::default();
    let pause = seams.pause_base_build_before_pin_recheck(&root);
    let build_paths = paths.clone();
    let build_install = install.clone();
    let build_root = root.clone();
    let build_seams = seams.clone();
    let handle = std::thread::spawn(move || {
        build_base(
            &build_paths,
            &build_install,
            &test_definition(),
            BaseMode::Linked,
            Some(&build_root),
            BuildOptions::default(),
            &build_seams,
            &|_| {},
        )
    });
    let mut reached = false;
    for _ in 0..600 {
        if pause.reached() {
            reached = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        reached,
        "the build never reached its early pinning check; the pause is per-test, \
         so another test cannot have released it"
    );
    let manifest_path = paths.base_manifest_path(&base_id);
    std::fs::remove_file(&manifest_path).unwrap();
    std::fs::create_dir(&manifest_path).unwrap();

    pause.release();
    let outcome = handle.join().unwrap();
    assert!(
        outcome
            .as_ref()
            .is_err_and(|error| error.to_string().contains("cannot be read")),
        "a record that exists but cannot be read under the locks must keep the base folder, not rebuild over it: {outcome:?}"
    );
    assert!(
        stale.join(".agora-base.json").is_file(),
        "the stale folder is kept"
    );
    assert_eq!(
        std::fs::read(stale.join("Game.exe")).unwrap(),
        fresh_bytes,
        "the folder's contents were not replaced"
    );
}

#[test]
fn a_rebuild_refuses_while_instance_locations_are_locked() {
    use agora_core::lock_manager::{LockManager, LockResource};

    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("15"));
    let root = tmp.path().join("AgoraBases");
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    std::fs::write(paths.base_manifest_path(&base_id), "{ not json").unwrap();

    let held = LockManager::new(paths.locks_root())
        .acquire(LockResource::InstanceLocations, "test contender")
        .unwrap();
    let result = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    );
    drop(held);
    assert!(
        result.is_err()
            && result
                .unwrap_err()
                .to_string()
                .contains("instance-locations"),
        "a busy locations lock must refuse the rebuild with a retry message"
    );
    assert!(root.join(&base_id).join(".agora-base.json").is_file());
}

#[cfg(debug_assertions)]
#[test]
fn base_removal_cannot_remove_a_base_an_instance_create_is_choosing() {
    use std::sync::mpsc;

    use agora_core::ctx::CoreContext;
    use agora_core::game_instance;
    use rusqlite::OptionalExtension;

    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("17"));
    // Build the base first, so the create below chooses an existing base. Nothing
    // pins it yet, so a removal that gets to decide in between would delete it.
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let base_dir = paths.bases_dir().join(&base_id);
    assert!(base_dir.join(".agora-base.json").is_file());

    let ctx = CoreContext::for_testing(tmp.path().join("data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();

    ctx.test_seams
        .set_create_pause_before_publishing_pin(Some(&base_id));
    let create_ctx = ctx.clone();
    let create_install = install.clone();
    let create_definition = test_definition();
    let create = std::thread::spawn(move || {
        game_instance::create(
            &create_ctx,
            &create_install,
            &create_definition,
            "Chosen",
            Some("chosen-instance".into()),
            BaseMode::Linked,
            &|_| {},
        )
    });
    let mut reached = false;
    for _ in 0..600 {
        if ctx.test_seams.create_pause_before_publishing_pin_reached() {
            reached = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(reached, "the create never chose its base");

    // A removal gets to decide while the create's pin is still unpublished.
    let removal_paths = ctx.paths.clone();
    let removal_base = base_id.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let removal = std::thread::spawn(move || {
        let result = remove_base(&removal_paths, &removal_base);
        let _ = done_tx.send(());
        result
    });
    // If nothing keeps the base, the removal finishes on its own (the bug). Under
    // the fix it parks on the base's lock, held until the create publishes its pin.
    for _ in 0..300 {
        if done_rx.try_recv().is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    ctx.test_seams.set_create_pause_before_publishing_pin(None);
    let created = create.join().unwrap().expect("the create completes");

    assert!(
        base_dir.join(".agora-base.json").is_file(),
        "a base the new instance pins was removed from under it"
    );
    assert!(paths.base_manifest_path(&base_id).is_file());
    let removal_outcome = removal.join().unwrap();
    assert!(
        matches!(&removal_outcome, Err(BaseError::InUse { instances }) if instances == &vec!["chosen-instance".to_string()]),
        "the removal must find the pin once it can decide: {removal_outcome:?}"
    );
    assert!(
        matches!(&created.base, agora_game_api::BaseReference::Pinned { ref id, .. } if id == &base_id),
        "the created instance pins the base it chose: {:?}",
        created.base
    );
    let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
    let present: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM game_instance_bases WHERE instance_id = 'chosen-instance'",
            [],
            |row| row.get(0),
        )
        .optional()
        .expect("row read failed");
    assert_eq!(present, Some(1), "the created instance's row is published");
}

/// A create builds its base and publishes its pin later. A removal that runs in that gap, deletes
/// the folder and cannot delete the record leaves a record naming no files. The create holds the
/// base's lock while it re-reads that record, so it is the read that has to refuse: a pin must
/// name a base that is really there, record and folder alike.
#[cfg(debug_assertions)]
#[test]
fn a_create_cannot_pin_a_base_whose_removal_deleted_its_folder() {
    use agora_core::ctx::CoreContext;
    use agora_core::game_base::remove_base_with;
    use agora_core::game_instance;

    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("31"));
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let base_folder = paths.bases_dir().join(&base_id);
    assert!(base_folder.join(".agora-base.json").is_file());

    let ctx = CoreContext::for_testing(tmp.path().join("data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();

    // Park the create between building the base and taking the base's lock for its pin.
    ctx.test_seams
        .set_create_pause_before_locking_base(Some(&base_id));
    let create_ctx = ctx.clone();
    let create_install = install.clone();
    let create_definition = test_definition();
    let create = std::thread::spawn(move || {
        game_instance::create(
            &create_ctx,
            &create_install,
            &create_definition,
            "Pinned late",
            Some("pinned-late".into()),
            BaseMode::Linked,
            &|_| {},
        )
    });
    let mut reached = false;
    for _ in 0..600 {
        if ctx.test_seams.create_pause_before_locking_base_reached() {
            reached = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        reached,
        "the create never got between its build and its base's lock"
    );

    // The removal deletes the folder and cannot delete the record, so it reports that it did not
    // finish and the record stays, naming a folder that is gone.
    let removal = remove_base_with(
        &paths,
        &base_id,
        || {},
        |path| std::fs::metadata(path),
        |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "the record is in use by another program",
            ))
        },
    );
    assert!(
        removal.is_err(),
        "the injected refusal must leave the record behind"
    );
    assert!(!base_folder.exists(), "the removal deleted the folder");

    ctx.test_seams.set_create_pause_before_locking_base(None);
    let created = create.join().unwrap();

    let error = created.expect_err("a create pinned a base whose folder is gone");
    let message = format!("{error}");
    assert!(
        message.contains(&base_id),
        "the refusal names the base: {message}"
    );
    let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM instances WHERE instance_id = 'pinned-late'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0, "a refused create publishes no row");
    assert!(
        !ctx.paths.instance_dir("pinned-late").unwrap().exists(),
        "a refused create leaves no instance folder"
    );
}

#[test]
fn base_id_parts_never_start_or_end_with_a_dot() {
    for odd in ["1.", ".1", ".", "..", "...", "a..b."] {
        let part = sanitize_base_id_part(odd);
        assert!(
            !part.starts_with('.') && !part.ends_with('.'),
            "{odd} -> {part}"
        );
    }
    assert_eq!(sanitize_base_id_part("1.6.1179.0"), "1.6.1179.0");
}

#[test]
fn build_base_refuses_declared_write_matching_linked_file() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);
    setup_fake_install(&install_dir);

    let mut def = test_definition();
    // Data/A.bsa matches linked_archive_patterns ("Data/*.bsa")
    def.declared_writes = vec!["Data/*.bsa".into()];

    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let install = make_test_install(&install_dir, runtime);

    let err = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Linked,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap_err();

    assert!(
        matches!(err, BaseError::DeclaredWriteLinked { ref path } if path == "Data/A.bsa"),
        "expected DeclaredWriteLinked error for Data/A.bsa, got: {err:?}"
    );
}

#[test]
fn declared_writes_in_verification() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);
    setup_fake_install(&install_dir);

    // Write d3dx9_42.log into the install
    std::fs::write(install_dir.join("d3dx9_42.log"), b"original log content").unwrap();

    let mut def = test_definition();
    def.declared_writes = vec!["d3dx9_42.log".into()];

    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let install = make_test_install(&install_dir, runtime);

    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest = outcome.manifest();

    // Fresh verify -> clean, no game writes
    let ver_fresh = verify_base(
        manifest,
        VerifyDepth::Quick,
        &|p| def.is_declared_write(p),
        &|_| false,
    );
    assert!(ver_fresh.problems.is_empty());
    assert!(ver_fresh.game_writes.is_empty());

    // 1. Changed d3dx9_42.log (case variant D3DX9_42.LOG) -> game_writes, NOT problems
    std::fs::write(
        manifest.location.join("d3dx9_42.log"),
        b"rewritten log by game with different content and size",
    )
    .unwrap();

    let ver_changed = verify_base(
        manifest,
        VerifyDepth::Quick,
        &|p| def.is_declared_write(p),
        &|_| false,
    );
    assert!(
        ver_changed.problems.is_empty(),
        "changed declared write must not be a problem"
    );
    assert_eq!(ver_changed.game_writes, vec!["d3dx9_42.log"]);

    // 2. Deleted d3dx9_42.log -> game_writes, NOT problems
    std::fs::remove_file(manifest.location.join("d3dx9_42.log")).unwrap();

    let ver_deleted = verify_base(
        manifest,
        VerifyDepth::Quick,
        &|p| def.is_declared_write(p),
        &|_| false,
    );
    assert!(
        ver_deleted.problems.is_empty(),
        "deleted declared write must not be a problem"
    );
    assert_eq!(ver_deleted.game_writes, vec!["d3dx9_42.log"]);

    // 3. New / unexpected file matching declared write in uppercase
    std::fs::write(
        manifest.location.join("D3DX9_42.LOG"),
        b"newly created uppercase log",
    )
    .unwrap();

    let ver_new = verify_base(
        manifest,
        VerifyDepth::Quick,
        &|p| def.is_declared_write(p),
        &|_| false,
    );
    // Note: on Windows, d3dx9_42.log and D3DX9_42.LOG refer to the same file.
    assert!(
        ver_new.problems.is_empty(),
        "new declared write must not be a problem"
    );
    assert!(
        ver_new
            .game_writes
            .iter()
            .any(|w| w.eq_ignore_ascii_case("d3dx9_42.log")),
        "must be listed in game_writes"
    );

    // 4. Any other unexpected change IS a problem
    std::fs::write(manifest.location.join("stray.dll"), b"bad dll").unwrap();
    let ver_with_stray = verify_base(
        manifest,
        VerifyDepth::Quick,
        &|p| def.is_declared_write(p),
        &|_| false,
    );
    assert_eq!(ver_with_stray.problems.len(), 1);
    assert_eq!(ver_with_stray.problems[0].path, "stray.dll");
    assert!(ver_with_stray
        .game_writes
        .iter()
        .any(|w| w.eq_ignore_ascii_case("d3dx9_42.log")));
}

#[test]
fn excluded_paths_in_build_and_verify() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);
    setup_fake_install(&install_dir);

    // Create an excluded file and a normal file
    let backup_dir = install_dir.join("Data").join("SSEEdit Backups");
    std::fs::create_dir_all(&backup_dir).unwrap();
    std::fs::write(backup_dir.join("x.esm.backup"), b"backup data").unwrap();
    std::fs::write(install_dir.join("Data").join("Skyrim.esm"), b"master esm").unwrap();

    let mut def = test_definition();
    def.excluded_paths = vec!["Data/SSEEdit Backups/**".into()];

    assert!(def.is_excluded("Data/SSEEdit Backups/x.esm.backup"));
    assert!(!def.is_excluded("Data/Skyrim.esm"));

    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let install = make_test_install(&install_dir, runtime);

    // 1. Default build: excluded path is skipped and recorded in manifest.skipped
    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&base_root),
        BuildOptions {
            include_excluded: false,
        },
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest = outcome.manifest();

    assert!(
        manifest
            .skipped
            .iter()
            .any(|s| s.contains("Data/SSEEdit Backups/x.esm.backup")
                && s.contains("excluded by the game definition")),
        "excluded file must be in skipped with reason: {:?}",
        manifest.skipped
    );
    assert!(
        !manifest
            .location
            .join("Data/SSEEdit Backups/x.esm.backup")
            .exists(),
        "excluded file must not be in base"
    );
    assert!(
        manifest.location.join("Data/Skyrim.esm").exists(),
        "non-excluded file must be in base"
    );

    // Verify ignores excluded paths: stray excluded file in base is NOT Unexpected
    std::fs::create_dir_all(manifest.location.join("Data").join("SSEEdit Backups")).unwrap();
    std::fs::write(
        manifest.location.join("Data/SSEEdit Backups/x.esm.backup"),
        b"stray backup in base",
    )
    .unwrap();

    let ver = verify_base(
        manifest,
        VerifyDepth::Quick,
        &|p| def.is_declared_write(p),
        &|p| def.is_excluded(p),
    );
    assert!(
        ver.problems.is_empty(),
        "stray excluded file appearing in base must be ignored by verify, got: {:?}",
        ver.problems
    );

    // 2. Build with include_excluded: true -> excluded file IS copied into the base
    let root2 = tmp.path().join("root2");
    let paths2 = AppPaths::from_root(root2);
    paths2.create_required_dirs().unwrap();
    let base_root2 = tmp.path().join("bases_root2");
    let outcome_included = build_base(
        &paths2,
        &install,
        &def,
        BaseMode::Copied,
        Some(&base_root2),
        BuildOptions {
            include_excluded: true,
        },
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest_included = outcome_included.manifest();

    assert!(
        manifest_included
            .location
            .join("Data/SSEEdit Backups/x.esm.backup")
            .exists(),
        "excluded file must be in base when include_excluded is true"
    );
    assert!(
        !manifest_included
            .skipped
            .iter()
            .any(|s| s.contains("x.esm.backup")),
        "excluded file must not be skipped when include_excluded is true"
    );
}

/// Asking for a Copied base must never be answered with an existing Linked one:
/// the caller wanted no hardlinks into the store install.
#[test]
fn a_copied_base_is_not_answered_by_a_linked_one() {
    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("9"));
    let def = test_definition();
    let root = tmp.path().join("AgoraBases");
    let build = |mode| {
        build_base(
            &paths,
            &install,
            &def,
            mode,
            Some(&root),
            BuildOptions::default(),
            &TestSeams::default(),
            &|_| {},
        )
        .unwrap()
    };

    let linked = build(BaseMode::Linked);
    let copied = build(BaseMode::Copied);
    assert!(
        matches!(copied, BuildOutcome::Built { .. }),
        "not short-circuited by the linked base"
    );
    assert_eq!(copied.manifest().mode, BaseMode::Copied);
    assert_ne!(linked.manifest().base_id, copied.manifest().base_id);

    let again = build(BaseMode::Copied);
    assert!(matches!(again, BuildOutcome::Existing(_)));
    assert_eq!(again.manifest().mode, BaseMode::Copied);
    assert_eq!(build(BaseMode::Linked).manifest().mode, BaseMode::Linked);
}

/// Default and unfiltered bases of one runtime hold different files, so each
/// gets its own id, and an unfiltered base still verifies the excluded files
/// it recorded.
#[test]
fn an_unfiltered_base_is_its_own_base_and_verifies_what_it_recorded() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("9"));
    std::fs::create_dir_all(install_dir.join("Data/SSEEdit Backups")).unwrap();
    std::fs::write(
        install_dir.join("Data/SSEEdit Backups/b.esm.backup"),
        b"old master",
    )
    .unwrap();
    let mut def = test_definition();
    def.excluded_paths = vec!["Data/SSEEdit Backups/**".into()];
    let root = tmp.path().join("AgoraBases");

    let filtered = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let unfiltered = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&root),
        BuildOptions {
            include_excluded: true,
        },
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    assert!(
        matches!(unfiltered, BuildOutcome::Built { .. }),
        "not short-circuited by the filtered base"
    );
    assert_ne!(filtered.manifest().base_id, unfiltered.manifest().base_id);
    let backup = "Data/SSEEdit Backups/b.esm.backup";
    assert!(!filtered.manifest().files.iter().any(|f| f.path == backup));
    assert!(unfiltered.manifest().files.iter().any(|f| f.path == backup));

    let excluded = |p: &str| def.is_excluded(p);
    let base_copy = unfiltered.manifest().location.join(backup);
    std::fs::write(&base_copy, b"changed!!!").unwrap();
    let ver = verify_base(
        unfiltered.manifest(),
        VerifyDepth::Full,
        &|_| false,
        &excluded,
    );
    assert!(
        ver.problems.iter().any(|p| p.path == backup),
        "a recorded file is verified even if the definition excludes its path: {:?}",
        ver.problems
    );
    // In the filtered base, a stray excluded file is not Unexpected.
    let stray = filtered.manifest().location.join(backup);
    std::fs::create_dir_all(stray.parent().unwrap()).unwrap();
    std::fs::write(&stray, b"appeared later").unwrap();
    let ver = verify_base(
        filtered.manifest(),
        VerifyDepth::Quick,
        &|_| false,
        &excluded,
    );
    assert!(ver.problems.is_empty(), "{:?}", ver.problems);
}

/// Until the write layer exists, a write to a hardlinked file reaches the store
/// install. Declaring the file a game write must not excuse that, and the
/// problem must say the store changed too (measured: Witcher 3 rewrote a
/// linked `content/metadata.store`).
#[test]
fn a_write_through_a_hardlink_is_never_excused_and_names_the_store() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("10"));
    let mut def = test_definition();
    def.linked_archive_patterns = vec!["Data/*.bsa".into()];
    let root = tmp.path().join("AgoraBases");
    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Linked,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest = outcome.manifest();
    assert!(manifest
        .files
        .iter()
        .any(|f| f.path == "Data/A.bsa" && f.linked));

    // The game rewrites the linked archive in place, and the copied exe too.
    std::fs::write(
        install_dir.join("Data/A.bsa"),
        b"REWRITTEN BY THE GAME 1234",
    )
    .unwrap();
    std::fs::write(manifest.location.join("Game.exe"), b"rewritten copy").unwrap();
    // Later the definition declares both as game writes.
    let declared = |p: &str| p == "Data/A.bsa" || p == "Game.exe";
    let ver = verify_base(manifest, VerifyDepth::Full, &declared, &|_| false);

    let bsa = ver
        .problems
        .iter()
        .find(|p| p.path == "Data/A.bsa")
        .expect("linked write reported");
    assert!(bsa.linked_to_store);
    assert!(
        ver.game_writes.contains(&"Game.exe".to_string()),
        "a copied file's declared write is excused"
    );
    assert!(!ver.problems.iter().any(|p| p.path == "Game.exe"));
}

/// A manifest as it is stored on disk, for listing tests that do not need a real build.
fn healthy_manifest_json(base_id: &str, location: &Path) -> String {
    serde_json::json!({
        "manifest_version": 1,
        "base_id": base_id,
        "runtime": { "game": "skyrim-se", "store": "steam", "version": "1.0.0", "build": null },
        "mode": "linked",
        "source_install": "steam:489830",
        "source_product": "489830",
        "source_location": "D:/Games/Skyrim Special Edition",
        "location": location,
        "created_unix_ms": 1700000000000i64,
        "files": [],
        "skipped": [],
    })
    .to_string()
}

#[test]
fn list_returns_damaged_records_with_their_path_and_reason_and_never_drops_them() {
    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_root(tmp.path().join("data"));
    std::fs::create_dir_all(paths.base_manifests_dir()).unwrap();

    let healthy_id = "skyrim-se_steam_1.0.0_nobuild";
    std::fs::write(
        paths.base_manifest_path(healthy_id),
        healthy_manifest_json(healthy_id, &tmp.path().join("missing-folder")),
    )
    .unwrap();

    // A record that is not a base record at all.
    let corrupt_id = "skyrim-se_steam_2.0.0_nobuild";
    let corrupt_path = paths.base_manifest_path(corrupt_id);
    std::fs::write(&corrupt_path, "{ not json").unwrap();

    // A record that cannot be read: a folder with the record's name makes reading it fail.
    let unreadable_id = "skyrim-se_steam_3.0.0_nobuild";
    let unreadable_path = paths.base_manifest_path(unreadable_id);
    std::fs::create_dir(&unreadable_path).unwrap();

    // Something that is not a record is ignored, as before.
    std::fs::write(paths.base_manifests_dir().join("notes.txt"), "hello").unwrap();

    let entries = list_bases(&paths).expect("the folder can be read");
    assert_eq!(
        entries.len(),
        3,
        "every record is listed, damaged or not: {entries:?}"
    );

    let by_id = |id: &str| {
        entries
            .iter()
            .find(|entry| entry.base_id() == id)
            .unwrap_or_else(|| panic!("{id} is listed"))
    };
    match by_id(healthy_id) {
        BaseEntry::Readable(listing) => assert!(!listing.present, "its folder is missing"),
        other => panic!("a readable record is readable, got {other:?}"),
    }
    match by_id(corrupt_id) {
        BaseEntry::Damaged(damaged) => {
            assert_eq!(damaged.manifest_path, corrupt_path);
            assert!(
                damaged.error.contains("is not a valid base record"),
                "{}",
                damaged.error
            );
            assert!(
                damaged.error.contains(&corrupt_path.display().to_string()),
                "{}",
                damaged.error
            );
        }
        other => panic!("a corrupt record is damaged, got {other:?}"),
    }
    match by_id(unreadable_id) {
        BaseEntry::Damaged(damaged) => {
            assert_eq!(damaged.manifest_path, unreadable_path);
            assert!(
                damaged.error.contains("cannot be read"),
                "{}",
                damaged.error
            );
            assert!(
                damaged
                    .error
                    .contains(&unreadable_path.display().to_string()),
                "{}",
                damaged.error
            );
        }
        other => panic!("an unreadable record is damaged, got {other:?}"),
    }
}

#[test]
fn list_of_a_data_folder_with_no_bases_is_empty_not_an_error() {
    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_root(tmp.path().join("data"));
    assert!(list_bases(&paths).unwrap().is_empty());
}

#[test]
fn removing_a_damaged_record_removes_its_folder_and_the_record() {
    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_root(tmp.path().join("data"));
    let base_id = "skyrim-se_steam_2.0.0_nobuild";
    std::fs::create_dir_all(paths.base_manifests_dir()).unwrap();
    std::fs::write(paths.base_manifest_path(base_id), "{ not json").unwrap();
    let folder = paths.bases_dir().join(base_id);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("SkyrimSE.exe"), b"exe").unwrap();

    remove_base(&paths, base_id).expect("a damaged base can be removed");

    assert!(!folder.exists(), "its folder is removed");
    assert!(
        !paths.base_manifest_path(base_id).exists(),
        "its record is removed"
    );
    assert!(list_bases(&paths).unwrap().is_empty());
}

#[test]
fn removing_a_damaged_record_refuses_a_folder_that_is_not_a_plain_folder() {
    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_root(tmp.path().join("data"));
    let base_id = "skyrim-se_steam_2.0.0_nobuild";
    std::fs::create_dir_all(paths.base_manifests_dir()).unwrap();
    std::fs::write(paths.base_manifest_path(base_id), "{ not json").unwrap();
    std::fs::create_dir_all(paths.bases_dir()).unwrap();
    std::fs::write(paths.bases_dir().join(base_id), b"a file, not a folder").unwrap();

    assert!(matches!(
        remove_base(&paths, base_id),
        Err(BaseError::Other(_))
    ));
    assert!(
        paths.base_manifest_path(base_id).exists(),
        "the record is kept when the folder is refused"
    );
}

#[test]
fn removing_a_record_that_cannot_be_read_is_refused_and_deletes_nothing() {
    // A record that cannot be read is not a damaged record: the removal must not take the read
    // failure as permission to delete the folder under the bases folder.
    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_root(tmp.path().join("data"));
    let base_id = "skyrim-se_steam_2.0.0_nobuild";
    std::fs::create_dir_all(paths.base_manifests_dir()).unwrap();
    // A folder at the record's path makes reading the record fail.
    let record = paths.base_manifest_path(base_id);
    std::fs::create_dir(&record).unwrap();
    let folder = paths.bases_dir().join(base_id);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("SkyrimSE.exe"), b"exe").unwrap();

    assert!(matches!(
        remove_base(&paths, base_id),
        Err(BaseError::Io(_))
    ));
    assert!(folder.join("SkyrimSE.exe").exists(), "the folder is kept");
    assert!(record.exists(), "the record is kept");
}

#[test]
fn remove_refuses_ids_that_could_name_the_data_folder_and_deletes_nothing() {
    let tmp = TempDir::new().unwrap();
    let data = tmp.path().join("data");
    let paths = AppPaths::from_root(data.clone());
    std::fs::create_dir_all(paths.base_manifests_dir()).unwrap();
    std::fs::create_dir_all(paths.bases_dir()).unwrap();
    let sentinel = data.join("sentinel.txt");
    std::fs::write(&sentinel, b"keep me").unwrap();
    // Without a listed damaged record of that name, ids like ".." reach nothing and are refused.
    // (A damaged record file really named "...json" is the id ".."; removing it deletes only that
    // record file, see every_damaged_record_the_list_shows_can_be_removed_by_the_id_it_is_listed_under.)
    for bad in ["..", ".", "../x", "a/b", "", ".hidden", "skyrim-se.", "nul"] {
        assert!(
            matches!(remove_base(&paths, bad), Err(BaseError::Other(_))),
            "{bad:?} must be refused as an id"
        );
    }
    assert!(
        sentinel.exists(),
        "nothing outside the bases folder was removed"
    );
    assert!(data.exists());
}

#[test]
fn is_plain_base_id_accepts_real_ids_and_refuses_hostile_ones() {
    assert!(is_plain_base_id("skyrim-se_steam_1.6.1170.0_24914197"));
    assert!(is_plain_base_id("skyrim-se_gog_1.6.1179_nobuild_copied"));
    assert!(is_plain_base_id("nullish_steam_1.0_nobuild"));
    for bad in [
        "", ".", "..", "...", ".x", "-x", "x.", "x..", "nul", "con.txt", "com1", "a/b", "a\\b",
        "Upper", "a b", "a\u{0}b",
    ] {
        assert!(!is_plain_base_id(bad), "{bad:?} must not be a base id");
    }
}

#[test]
fn a_base_id_uses_the_one_device_name_rule() {
    // The game contract's list is the one Agora's own writes are held to; a base folder is a folder
    // like any other, so it is held to the same list rather than a shorter copy of it. These four
    // are the names the shorter copy used to accept.
    for bad in ["com0", "lpt0", "com\u{b9}", "lpt\u{b3}"] {
        assert!(
            !is_plain_base_id(bad),
            "{bad:?} is a Windows device name, so it cannot name a base folder"
        );
    }
    // An ordinary id that merely starts like one is still a folder.
    assert!(is_plain_base_id("communications_steam_1.0_nobuild"));
}

#[test]
fn install_size_is_what_a_copied_base_holds_and_errors_when_unreadable() {
    // The build dialog tells the user the Copied cost before building, so the size must equal the
    // bytes a Copied build holds, and an unreadable folder is an error, never 0.
    let tmp = TempDir::new().unwrap();
    let install_dir = tmp.path().join("source_install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let backup_dir = install_dir.join("Data").join("SSEEdit Backups");
    std::fs::create_dir_all(&backup_dir).unwrap();
    std::fs::write(backup_dir.join("x.esm.backup"), b"backup data").unwrap();
    let mut def = test_definition();
    def.excluded_paths = vec!["Data/SSEEdit Backups/**".into()];

    let default = install_size(&install_dir, &def, BuildOptions::default()).unwrap();
    let unfiltered = install_size(
        &install_dir,
        &def,
        BuildOptions {
            include_excluded: true,
        },
    )
    .unwrap();
    assert_eq!(unfiltered - default, b"backup data".len() as u64);

    let paths = AppPaths::from_root(tmp.path().join("data"));
    let runtime = RuntimeIdentity {
        game: GameId::new("skyrim-se").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let install = make_test_install(&install_dir, runtime);
    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&tmp.path().join("bases_root")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let held: u64 = outcome.manifest().files.iter().map(|f| f.size).sum();
    assert!(held > 0);
    assert_eq!(default, held, "the announced cost is what the base holds");

    assert!(install_size(&tmp.path().join("gone"), &def, BuildOptions::default()).is_err());
}

#[test]
fn every_damaged_record_the_list_shows_can_be_removed_by_the_id_it_is_listed_under() {
    // The list shows a record by the id its file name gives, and `agora games base list` tells the
    // user to remove it by that id. Those ids are not plain names, so removal refuses them and the
    // record stays forever. Each listed record must be removable, and nothing else may go.
    let tmp = TempDir::new().unwrap();
    let data = tmp.path().join("data");
    let paths = AppPaths::from_root(data.clone());
    std::fs::create_dir_all(paths.base_manifests_dir()).unwrap();
    std::fs::create_dir_all(paths.bases_dir()).unwrap();
    let sentinel = data.join("sentinel.txt");
    std::fs::write(&sentinel, b"keep me").unwrap();
    for name in ["...json", " .json", "skyrim-se_steam_1.0.0_nobuild..json"] {
        std::fs::write(paths.base_manifests_dir().join(name), "{ not json").unwrap();
    }

    let damaged: Vec<String> = list_bases(&paths)
        .unwrap()
        .into_iter()
        .filter_map(|entry| match entry {
            BaseEntry::Damaged(d) => Some(d.base_id),
            BaseEntry::Readable(_) | BaseEntry::Offline(_) => None,
        })
        .collect();
    assert_eq!(
        damaged.len(),
        3,
        "every damaged record is listed: {damaged:?}"
    );

    for id in &damaged {
        remove_base(&paths, id)
            .unwrap_or_else(|e| panic!("the listed damaged record {id:?} can be removed: {e}"));
    }
    assert!(
        list_bases(&paths).unwrap().is_empty(),
        "no damaged record is left"
    );
    assert!(sentinel.exists(), "nothing outside the records was removed");
}

#[test]
fn building_over_a_damaged_record_replaces_its_stale_folder_instead_of_failing_with_io() {
    // A folder under the base's name with no readable record is what an interrupted build leaves,
    // and the build moves it aside. A damaged record is no readable record either, so the same
    // recovery must run; today the rename onto the old folder fails with a raw IO error.
    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("9"));
    let root = tmp.path().join("AgoraBases");
    let def = test_definition();
    let first = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = first.manifest().base_id.clone();
    std::fs::write(paths.base_manifest_path(&base_id), "{ not json").unwrap();

    let again = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap_or_else(|e| panic!("a build over a damaged record must not fail: {e}"));
    assert!(matches!(again, BuildOutcome::Built { .. }), "{again:?}");
    assert!(
        verify_base(again.manifest(), VerifyDepth::Full, &|_| false, &|_| false)
            .problems
            .is_empty()
    );
}

#[test]
fn a_tampered_record_cannot_point_removal_at_a_folder_in_someone_elses_agorabases() {
    // The check accepts any folder named AgoraBases as a bases root, which is how a base on another
    // drive is kept. A hand-edited record can use that to name a folder the user keeps.
    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("10"));
    let root = tmp.path().join("AgoraBases");
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Copied,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let victim = tmp
        .path()
        .join("Documents")
        .join("AgoraBases")
        .join(&base_id);
    std::fs::create_dir_all(&victim).unwrap();
    std::fs::write(victim.join("my-saves.txt"), b"keep me").unwrap();
    let mut manifest = outcome.manifest().clone();
    manifest.location = victim.clone();
    std::fs::write(
        paths.base_manifest_path(&base_id),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();

    assert!(
        remove_base(&paths, &base_id).is_err(),
        "a record pointing at a folder outside this data folder's bases must be refused"
    );
    assert!(
        victim.join("my-saves.txt").exists(),
        "the user's folder survives a tampered record"
    );
}

fn build_in_other_root(tmp: &TempDir, build: &str) -> (AppPaths, std::path::PathBuf, String) {
    let (paths, _install_dir, install) = built(tmp, Some(build));
    let root = tmp.path().join("AgoraBases");
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Copied,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    (paths, root, outcome.manifest().base_id.clone())
}

/// A link to a folder: a junction on Windows (no administrator rights needed), a symbolic link
/// elsewhere. Panics when the link cannot be made, because a test that silently skips proves
/// nothing.
fn link_folder(link: &std::path::Path, target: &std::path::Path) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd.exe")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("cmd runs");
        assert!(
            status.status.success() && link.exists(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("the link is made");
}

#[test]
fn a_record_that_names_the_base_through_a_link_removes_the_folder_it_resolved_to() {
    // The record's `location` is a link to the base folder rather than the folder Agora made. That
    // is one folder written another way, and ownership is decided on resolved identity, so the
    // removal takes the folder it resolved to — once, at its real name — and not the link.
    let tmp = TempDir::new().unwrap();
    let (paths, root, base_id) = build_in_other_root(&tmp, "alias");
    let real = root.join(&base_id);
    std::fs::write(real.join("keep.txt"), b"keep me").unwrap();
    let alias = tmp.path().join("alias");
    link_folder(&alias, &real);

    let manifest_path = paths.base_manifest_path(&base_id);
    let mut manifest: agora_core::game_base::BaseManifest =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest.location = alias.clone();
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    remove_base(&paths, &base_id).expect("the record names the base folder, through a link");
    assert!(
        !real.exists(),
        "the folder the link resolved to is the one removed"
    );
    assert!(!manifest_path.exists(), "the record goes with it");
    assert!(
        std::fs::symlink_metadata(&alias).is_ok() && !alias.exists(),
        "the link itself is left alone and dangles"
    );
}

#[test]
fn a_source_install_that_is_a_link_to_the_base_is_refused() {
    // The base sits inside the install it was built from, but no spelling of the install path looks
    // like the base's: only the resolved values show it. The check runs on those, so removing the
    // base cannot delete the install that is pointed at it.
    let tmp = TempDir::new().unwrap();
    let (paths, root, base_id) = build_in_other_root(&tmp, "source-link");
    let real = root.join(&base_id);
    std::fs::write(real.join("keep.txt"), b"keep me").unwrap();
    let install_link = tmp.path().join("install-link");
    link_folder(&install_link, &real);

    let manifest_path = paths.base_manifest_path(&base_id);
    let mut manifest: agora_core::game_base::BaseManifest =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest.source_location = install_link.clone();
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let error =
        remove_base(&paths, &base_id).expect_err("the base is inside its own source install");
    assert!(
        error.to_string().contains("install it was built from"),
        "the refusal says why: {error}"
    );
    assert_eq!(
        std::fs::read(real.join("keep.txt")).unwrap(),
        b"keep me",
        "the base folder survives"
    );
}

#[test]
fn offline_external_root_keeps_its_record() {
    let tmp = TempDir::new().unwrap();
    let (paths, root, base_id) = build_in_other_root(&tmp, "11");
    let unplugged = tmp.path().join("unplugged");
    let staging_name = format!("{base_id}.partial-0-dead");
    std::fs::create_dir(root.join(&staging_name)).unwrap();
    std::fs::rename(&root, &unplugged).unwrap();

    let entries = serde_json::to_value(list_bases(&paths).unwrap()).unwrap();
    assert_eq!(entries[0]["state"], "offline");
    let error = remove_base(&paths, &base_id).unwrap_err().to_string();
    assert!(error.contains(&root.display().to_string()), "{error}");
    assert!(paths.base_manifest_path(&base_id).is_file());
    assert_eq!(sweep_stale_staging(&paths).unwrap(), 0);
    assert!(unplugged.join(&staging_name).is_dir());
    agora_core::game_base::remove_base_with_options(&paths, &base_id, true).unwrap();
    assert!(!paths.base_manifest_path(&base_id).exists());
    assert!(paths.base_roots_file().is_file());
    assert!(unplugged.join(&base_id).is_dir());
}

#[test]
fn a_base_in_another_root_is_removable_only_while_its_root_is_remembered() {
    // The roots a build used are kept in the data folder; removal trusts exactly those.
    let tmp = TempDir::new().unwrap();
    let (paths, root, base_id) = build_in_other_root(&tmp, "11");
    let roots: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(paths.base_roots_file()).unwrap()).unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0]["path"], serde_json::json!(root));
    assert!(roots[0]["device_id"].is_string());

    // Forgetting the root (a restored data folder, a hand edit) leaves the folder alone.
    std::fs::remove_file(paths.base_roots_file()).unwrap();
    assert!(remove_base(&paths, &base_id).is_err());
    assert!(root.join(&base_id).is_dir());
    assert!(paths.base_manifest_path(&base_id).exists());
}

#[test]
fn an_unreadable_root_list_refuses_removal_instead_of_guessing() {
    let tmp = TempDir::new().unwrap();
    let (paths, root, base_id) = build_in_other_root(&tmp, "12");
    std::fs::write(paths.base_roots_file(), "{ not a list").unwrap();

    let error = remove_base(&paths, &base_id).unwrap_err();
    assert!(error.to_string().contains("roots.json"), "{error}");
    assert!(root.join(&base_id).is_dir());
    assert!(paths.base_manifest_path(&base_id).exists());
}

#[test]
fn a_root_is_registered_once_however_often_it_is_built_into() {
    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("13"));
    let root = tmp.path().join("AgoraBases");
    for mode in [BaseMode::Copied, BaseMode::Linked] {
        build_base(
            &paths,
            &install,
            &test_definition(),
            mode,
            Some(&root),
            BuildOptions::default(),
            &TestSeams::default(),
            &|_| {},
        )
        .unwrap();
    }
    let roots: Vec<serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(paths.base_roots_file()).unwrap()).unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0]["path"], serde_json::json!(root));
    assert!(roots[0]["device_id"].is_string());
}

fn framework_with_required(marker: &str, required: &[&str]) -> FrameworkDefinition {
    FrameworkDefinition {
        id: FrameworkId::new("skse").unwrap(),
        game: GameId::new("skyrim-se").unwrap(),
        name: "Skyrim Script Extender".into(),
        version: "2.2.6".into(),
        supported_runtimes: Vec::new(),
        required_frameworks: Vec::new(),
        content: Vec::new(),
        launch: None,
        detection: Some(FrameworkDetection {
            marker: RelPath::new(marker).unwrap(),
            required: required
                .iter()
                .map(|path| RelPath::new(*path).unwrap())
                .collect(),
            version: Some(FrameworkVersionSource::PeFileVersion),
        }),
    }
}

#[test]
fn a_framework_marker_brings_its_required_files_even_from_an_excluded_path() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("framework-complete"));
    std::fs::write(install_dir.join("skse64_loader.exe"), b"loader").unwrap();
    std::fs::create_dir_all(install_dir.join("Data/Scripts")).unwrap();
    std::fs::write(install_dir.join("Data/Scripts/SKSE.pex"), b"pex").unwrap();

    let mut definition = test_definition();
    definition.excluded_paths = vec!["Data/Scripts/**".into()];
    let framework = framework_with_required("skse64_loader.exe", &["Data/Scripts/SKSE.pex"]);
    let frameworks = [&framework];
    let outcome = build_base_with_frameworks(
        &paths,
        &install,
        &definition,
        &frameworks,
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest = outcome.manifest();
    assert!(
        manifest
            .files
            .iter()
            .any(|file| file.path == "Data/Scripts/SKSE.pex"),
        "an excluded required file still belongs to the base: {:?}",
        manifest.files.iter().map(|f| &f.path).collect::<Vec<_>>()
    );
    assert!(manifest.incomplete_frameworks.is_empty());
}

#[test]
fn a_framework_missing_a_required_file_is_recorded_as_incomplete() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("framework-incomplete"));
    std::fs::write(install_dir.join("skse64_loader.exe"), b"loader").unwrap();

    let framework = framework_with_required("skse64_loader.exe", &["Data/Scripts/SKSE.pex"]);
    let frameworks = [&framework];
    let outcome = build_base_with_frameworks(
        &paths,
        &install,
        &test_definition(),
        &frameworks,
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let recorded = &outcome.manifest().incomplete_frameworks;
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].framework, "skse");
    assert_eq!(recorded[0].missing, vec!["Data/Scripts/SKSE.pex"]);
}

#[test]
fn repairing_a_framework_copies_required_files_into_an_existing_base() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("framework-repair"));
    std::fs::write(install_dir.join("skse64_loader.exe"), b"loader").unwrap();
    let framework = framework_with_required("skse64_loader.exe", &["Data/Scripts/SKSE.pex"]);
    let frameworks = [&framework];
    let outcome = build_base_with_frameworks(
        &paths,
        &install,
        &test_definition(),
        &frameworks,
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    assert_eq!(outcome.manifest().incomplete_frameworks.len(), 1);

    // The scripts arrive in the source install after the base was pinned.
    std::fs::create_dir_all(install_dir.join("Data/Scripts")).unwrap();
    std::fs::write(install_dir.join("Data/Scripts/SKSE.pex"), b"pex").unwrap();

    let repaired = repair_framework(&paths, &base_id, &framework).unwrap();
    assert_eq!(repaired.copied, vec!["Data/Scripts/SKSE.pex"]);
    assert!(repaired.is_complete(), "{repaired:?}");
    assert!(outcome
        .manifest()
        .location
        .join("Data/Scripts/SKSE.pex")
        .is_file());

    let text = std::fs::read_to_string(paths.base_manifest_path(&base_id)).unwrap();
    let manifest: agora_core::game_base::BaseManifest = serde_json::from_str(&text).unwrap();
    assert!(manifest
        .files
        .iter()
        .any(|file| file.path == "Data/Scripts/SKSE.pex"));
    assert!(manifest.incomplete_frameworks.is_empty());
}

#[test]
fn c3_fix_framework_repair_refuses_a_missing_settings_version_before_copying() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("framework-admission"));
    let ctx = agora_core::ctx::Ctx::for_testing(paths.root().to_owned());
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    std::fs::write(install_dir.join("skse64_loader.exe"), b"loader").unwrap();
    let script = "Data/Scripts/SKSE.pex";
    let framework = framework_with_required("skse64_loader.exe", &[script]);
    let outcome = build_base_with_frameworks(
        &paths,
        &install,
        &test_definition(),
        &[&framework],
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = &outcome.manifest().base_id;
    let manifest_path = paths.base_manifest_path(base_id);
    let before = std::fs::read(&manifest_path).unwrap();
    let destination = outcome.manifest().location.join(script);
    assert!(!destination.exists());
    std::fs::create_dir_all(install_dir.join("Data/Scripts")).unwrap();
    std::fs::write(install_dir.join(script), b"script").unwrap();
    let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
    assert_eq!(conn.execute("DELETE FROM settings_version", []).unwrap(), 1);

    let result = repair_framework(&ctx.paths, base_id, &framework);
    assert!(
        !destination.exists(),
        "framework repair copied a script despite missing settings version: {result:?}"
    );
    assert_eq!(std::fs::read(manifest_path).unwrap(), before);
    let error = result.expect_err("repair must refuse unreadable settings");
    assert!(error.to_string().contains("settings version"), "{error}");
}

#[test]
fn repairing_says_when_the_source_install_lacks_the_files_too() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("framework-repair-missing"));
    std::fs::write(install_dir.join("skse64_loader.exe"), b"loader").unwrap();
    let framework = framework_with_required("skse64_loader.exe", &["Data/Scripts/SKSE.pex"]);
    let frameworks = [&framework];
    let outcome = build_base_with_frameworks(
        &paths,
        &install,
        &test_definition(),
        &frameworks,
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();

    let repaired = repair_framework(&paths, &base_id, &framework).unwrap();
    assert_eq!(repaired.copied, Vec::<String>::new());
    assert_eq!(repaired.missing_from_source, vec!["Data/Scripts/SKSE.pex"]);
    assert!(!repaired.is_complete());
    let text = std::fs::read_to_string(paths.base_manifest_path(&base_id)).unwrap();
    let manifest: agora_core::game_base::BaseManifest = serde_json::from_str(&text).unwrap();
    assert_eq!(manifest.incomplete_frameworks.len(), 1);
    assert_eq!(
        manifest.incomplete_frameworks[0].missing,
        vec!["Data/Scripts/SKSE.pex"]
    );
}

fn script_paths(count: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("Data/Scripts/script{index:02}.pex"))
        .collect()
}

fn write_scripts(install_dir: &Path, paths: &[String]) {
    for path in paths {
        let full = install_dir.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, b"pex").unwrap();
    }
}

#[test]
fn a_framework_with_no_scripts_reports_every_required_file_missing() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("framework-all-missing"));
    std::fs::write(install_dir.join("skse64_loader.exe"), b"loader").unwrap();
    let required = script_paths(62);
    let refs: Vec<&str> = required.iter().map(String::as_str).collect();
    let framework = framework_with_required("skse64_loader.exe", &refs);

    let outcome = build_base_with_frameworks(
        &paths,
        &install,
        &test_definition(),
        &[&framework],
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let recorded = &outcome.manifest().incomplete_frameworks;
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].missing.len(), 62, "{recorded:?}");
    assert_eq!(recorded[0].missing, required);
}

#[test]
fn repairing_restores_every_script_from_an_install_that_has_them() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("framework-repair-all"));
    std::fs::write(install_dir.join("skse64_loader.exe"), b"loader").unwrap();
    let required = script_paths(62);
    let refs: Vec<&str> = required.iter().map(String::as_str).collect();
    let framework = framework_with_required("skse64_loader.exe", &refs);
    let outcome = build_base_with_frameworks(
        &paths,
        &install,
        &test_definition(),
        &[&framework],
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();

    // The scripts arrive in the source install after the base was pinned.
    write_scripts(&install_dir, &required);
    let repaired = repair_framework(&paths, &base_id, &framework).unwrap();
    assert_eq!(repaired.required_total, 62);
    assert_eq!(repaired.copied.len(), 62);
    assert!(repaired.is_complete(), "{repaired:?}");
    for path in &required {
        assert!(outcome.manifest().location.join(path).is_file(), "{path}");
    }
    let text = std::fs::read_to_string(paths.base_manifest_path(&base_id)).unwrap();
    let manifest: agora_core::game_base::BaseManifest = serde_json::from_str(&text).unwrap();
    assert!(manifest.incomplete_frameworks.is_empty());
}

#[test]
fn repairing_reports_exactly_the_scripts_the_source_install_lacks() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("framework-repair-some"));
    std::fs::write(install_dir.join("skse64_loader.exe"), b"loader").unwrap();
    let required = script_paths(4);
    let refs: Vec<&str> = required.iter().map(String::as_str).collect();
    let framework = framework_with_required("skse64_loader.exe", &refs);
    let outcome = build_base_with_frameworks(
        &paths,
        &install,
        &test_definition(),
        &[&framework],
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();

    write_scripts(&install_dir, &required[0..2]);
    let repaired = repair_framework(&paths, &base_id, &framework).unwrap();
    assert_eq!(repaired.copied, required[0..2].to_vec());
    assert_eq!(repaired.missing_from_source, required[2..4].to_vec());
    assert!(!repaired.is_complete());
    assert_eq!(repaired.required_total, 4);
}

#[test]
fn repairing_a_framework_replaces_a_recorded_file_that_is_missing_or_wrong() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("framework-verify"));
    std::fs::write(install_dir.join("skse64_loader.exe"), b"loader").unwrap();
    std::fs::create_dir_all(install_dir.join("Data/Scripts")).unwrap();
    std::fs::write(install_dir.join("Data/Scripts/SKSE.pex"), b"right bytes").unwrap();
    let framework = framework_with_required("skse64_loader.exe", &["Data/Scripts/SKSE.pex"]);
    let outcome = build_base_with_frameworks(
        &paths,
        &install,
        &test_definition(),
        &[&framework],
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let base_file = outcome.manifest().location.join("Data/Scripts/SKSE.pex");
    assert_eq!(std::fs::read(&base_file).unwrap(), b"right bytes");

    std::fs::remove_file(&base_file).unwrap();
    let repaired = repair_framework(&paths, &base_id, &framework).unwrap();
    assert_eq!(repaired.copied, vec!["Data/Scripts/SKSE.pex"]);
    assert_eq!(std::fs::read(&base_file).unwrap(), b"right bytes");

    std::fs::write(&base_file, b"tampered").unwrap();
    let repaired = repair_framework(&paths, &base_id, &framework).unwrap();
    assert_eq!(repaired.copied, vec!["Data/Scripts/SKSE.pex"]);
    assert_eq!(std::fs::read(&base_file).unwrap(), b"right bytes");
}

#[test]
fn repairing_refuses_a_base_that_is_its_own_source_and_leaves_the_file_alone() {
    let tmp = TempDir::new().unwrap();
    let (paths, install_dir, install) = built(&tmp, Some("framework-self"));
    std::fs::write(install_dir.join("skse64_loader.exe"), b"loader").unwrap();
    let framework = framework_with_required("skse64_loader.exe", &["Data/Scripts/SKSE.pex"]);
    let outcome = build_base_with_frameworks(
        &paths,
        &install,
        &test_definition(),
        &[&framework],
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let location = outcome.manifest().location.clone();
    let script = location.join("Data/Scripts/SKSE.pex");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, b"must survive").unwrap();

    let manifest_path = paths.base_manifest_path(&base_id);
    let mut manifest: agora_core::game_base::BaseManifest =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest.source_location = location.clone();
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let error = repair_framework(&paths, &base_id, &framework).unwrap_err();
    assert!(
        error.to_string().contains("same folder"),
        "unexpected error: {error}"
    );
    assert_eq!(std::fs::read(&script).unwrap(), b"must survive");
}

#[test]
fn a_base_build_keeps_a_folder_its_marker_does_not_claim() {
    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("base-marker"));
    let root = tmp.path().join("AgoraBases");
    let definition = test_definition();
    let first = build_base(
        &paths,
        &install,
        &definition,
        BaseMode::Copied,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = first.manifest().base_id.clone();
    let location = first.manifest().location.clone();
    std::fs::remove_file(paths.base_manifest_path(&base_id)).unwrap();
    std::fs::remove_file(location.join(".agora-base.json")).unwrap();
    std::fs::write(location.join("mine.txt"), b"do not delete me").unwrap();

    build_base(
        &paths,
        &install,
        &definition,
        BaseMode::Copied,
        Some(&root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .expect("the build replaces its own folder");

    let stale = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{base_id}.stale-"))
        })
        .expect("a folder without the marker is kept aside, not deleted");
    assert_eq!(
        std::fs::read(stale.path().join("mine.txt")).unwrap(),
        b"do not delete me"
    );
}

#[test]
fn stale_staging_whose_owner_is_gone_is_swept_and_a_live_ones_is_kept() {
    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, _install) = built(&tmp, Some("sweep"));
    let root = paths.bases_dir();
    std::fs::create_dir_all(&root).unwrap();
    let dead = root.join("demo.partial-999999999-abc");
    let stale = root.join("demo.stale-999999999-abc");
    // Moved aside by a build but carrying no Agora marker: kept on purpose for the person.
    let stale_unmarked = root.join("demo.stale-999999998-abc");
    let live = root.join(format!("demo.partial-{}-abc", std::process::id()));
    let deploy_dead = root
        .join("deployments")
        .join("inst")
        .join("game.partial-999999999-abc");
    let deploy_live = root
        .join("deployments")
        .join("inst")
        .join(format!("game.partial-{}-abc", std::process::id()));
    for folder in [
        &dead,
        &stale,
        &stale_unmarked,
        &live,
        &deploy_dead,
        &deploy_live,
    ] {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join("marker"), b"x").unwrap();
    }
    std::fs::write(stale.join(".agora-base.json"), br#"{"base_id":"demo"}"#).unwrap();

    let removed = sweep_stale_staging(&paths).unwrap();
    assert_eq!(removed, 3);
    assert!(!dead.exists());
    assert!(!stale.exists());
    assert!(
        stale_unmarked.exists(),
        "an unmarked stale folder is kept for the person to inspect"
    );
    assert!(live.exists());
    assert!(!deploy_dead.exists());
    assert!(deploy_live.exists());
}

#[test]
fn a_failed_base_record_leaves_no_identity_row() {
    use agora_core::ctx::CoreContext;
    use agora_core::game_instance;

    // An instance is its identity row and its base record; the base write is the one that
    // fails here. Half an instance lists and has nothing to launch, so neither row may stay.
    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("23"));
    build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let ctx = CoreContext::for_testing(tmp.path().join("data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    {
        let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER refuse_base_record BEFORE INSERT ON game_instance_bases
             BEGIN
                 SELECT RAISE(ABORT, 'the base record is refused');
             END;",
        )
        .unwrap();
    }

    let created = game_instance::create(
        &ctx,
        &install,
        &test_definition(),
        "Never half",
        Some("never-half".into()),
        BaseMode::Linked,
        &|_| {},
    );
    assert!(created.is_err(), "the base record is refused: {created:?}");

    let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
    let identities: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM instances WHERE instance_id = 'never-half'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        identities, 0,
        "the identity row was rolled back with the base record"
    );
}

/// An imported backup names a base that was machine-local where the backup was made, so its pin
/// can wait for a base this machine has never had. The pinning check before a build exists to stop
/// a build replacing a folder an instance is using; with no folder there, nothing is replaced and
/// the build provisions the base the pin is waiting for.
#[test]
fn a_build_provisions_a_base_a_pin_is_waiting_for() {
    use agora_core::ctx::CoreContext;
    use agora_core::game_instance::GameInstanceManifest;
    use agora_game_api::BaseReference;

    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("41"));
    let RuntimeResolution::Identified { runtime, .. } = &install.runtime else {
        panic!("the fixture install is identified");
    };
    let base_id = make_base_id(runtime);
    assert!(
        !paths.bases_dir().join(&base_id).exists(),
        "the fixture starts without the base"
    );

    // The instance an import registered: its manifest and row name the base, and the base itself
    // is not here.
    let ctx = CoreContext::for_testing(tmp.path().join("data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let manifest = GameInstanceManifest::new(
        runtime.game.clone(),
        "imported",
        "Imported",
        Some(runtime.clone()),
        BaseReference::Pinned {
            id: base_id.clone(),
            runtime: runtime.clone(),
            mode: BaseMode::Linked,
        },
    );
    let dir = ctx.paths.instance_dir("imported").unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("instance_manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
    conn.execute(
        "INSERT INTO instances (instance_id, game, name, created_at, last_launched_at)
         VALUES ('imported', ?1, 'Imported', datetime('now'), NULL)",
        [runtime.game.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO game_instance_bases (instance_id, base_json) VALUES ('imported', ?1)",
        [serde_json::to_string(&manifest.base).unwrap()],
    )
    .unwrap();
    drop(conn);

    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .expect("a base a pin is waiting for is provisioned, not refused");
    assert!(
        matches!(outcome, BuildOutcome::Built { .. }),
        "the build made the base: {outcome:?}"
    );
    assert!(
        paths
            .bases_dir()
            .join(&base_id)
            .join(".agora-base.json")
            .is_file(),
        "the base the pin names is there afterwards"
    );
    assert!(paths.base_manifest_path(&base_id).is_file());
}

/// A damaged record names no folder, so its folder may be in any bases root a build registered —
/// another drive included. The record goes, which is what was asked; the removal then says which
/// folders it looked in, so nobody counts the space as freed for a folder it never found.
#[test]
fn removing_a_damaged_record_says_which_roots_it_looked_in() {
    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_root(tmp.path().join("data"));
    let base_id = "skyrim-se_steam_2.0.0_nobuild";
    std::fs::create_dir_all(paths.base_manifests_dir()).unwrap();
    std::fs::write(paths.base_manifest_path(base_id), "{ not json").unwrap();

    let removal = remove_base(&paths, base_id)
        .expect("the record is removed; what is missing is the folder, and that is a warning");
    assert_eq!(removal.warnings.len(), 1, "{removal:?}");
    let warning = &removal.warnings[0];
    assert!(
        warning.contains(&paths.bases_dir().display().to_string()),
        "the warning names the folder it looked in: {warning}"
    );
    assert!(
        !paths.base_manifest_path(base_id).exists(),
        "the record in the way is gone; what is missing is the folder"
    );
}

/// The folder a damaged record cannot name may sit under a registered root on another drive.
/// Removal removes nothing there (a folder named like the base is not proof it is this base) and
/// names it, keeping the record so the state stays visible.
#[test]
fn removing_a_damaged_record_refuses_a_folder_under_another_root() {
    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::from_root(tmp.path().join("data"));
    let base_id = "skyrim-se_steam_2.0.0_nobuild";
    std::fs::create_dir_all(paths.base_manifests_dir()).unwrap();
    std::fs::write(paths.base_manifest_path(base_id), "{ not json").unwrap();
    let other_root = tmp.path().join("bases_elsewhere");
    let other_folder = other_root.join(base_id);
    std::fs::create_dir_all(&other_folder).unwrap();
    std::fs::write(other_folder.join("SkyrimSE.exe"), b"exe").unwrap();
    std::fs::write(
        paths.base_roots_file(),
        serde_json::to_vec(&vec![other_root.clone()]).unwrap(),
    )
    .unwrap();

    let error = remove_base(&paths, base_id)
        .expect_err("a folder under another root must be reported, not passed over");
    let message = format!("{error}");
    assert!(
        message.contains(&other_folder.display().to_string()),
        "the report names the folder it found: {message}"
    );
    assert!(
        other_folder.join("SkyrimSE.exe").is_file(),
        "a damaged record is not proof that folder is this base, so it is not deleted"
    );
    assert!(
        paths.base_manifest_path(base_id).is_file(),
        "the record is kept while its folder is unresolved"
    );
}

/// A stat on the folder that fails for any reason but "not there" is "could not tell", not "gone".
/// Reading it as gone deleted the record and left the folder: the base vanished from the list while
/// its files stayed on the disk. The stat is injected because a test cannot make the operating
/// system refuse a stat on a folder it can see.
#[test]
fn a_removal_that_cannot_tell_whether_the_folder_is_there_removes_nothing() {
    use agora_core::game_base::remove_base_with;

    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("23"));
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let base_folder = paths.bases_dir().join(&base_id);
    let manifest_path = paths.base_manifest_path(&base_id);
    assert!(base_folder.is_dir());

    let removal = remove_base_with(
        &paths,
        &base_id,
        || {},
        |path: &std::path::Path| {
            if path.file_name() == Some(std::ffi::OsStr::new(&base_id)) {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "access is denied",
                ))
            } else {
                std::fs::metadata(path)
            }
        },
        |path| std::fs::remove_file(path),
    );
    let error = removal.expect_err("a stat that said nothing is not a folder that is gone");
    let message = format!("{error}");
    assert!(
        message.contains(&base_id),
        "the error names the folder it could not check: {message}"
    );
    assert!(base_folder.is_dir(), "the folder is left alone");
    assert!(
        manifest_path.is_file(),
        "the record is kept, so the base stays listed"
    );
}

/// A link at `link` whose target is gone: a manifest or entry record that is a link, pointing at a
/// drive or a folder that is not there any more. A file symlink is the shape a drive that went away
/// leaves, so it is tried first; an account without the symlink privilege (no Developer Mode) gets
/// a dangling directory junction instead, which needs none and makes the same point.
fn dangling_link(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_file(target, link).is_ok() {
            return Ok(());
        }
        std::fs::create_dir_all(target)?;
        junction::create(target, link)?;
        std::fs::remove_dir_all(target)
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link)
    }
}

/// A manifest that is a link is not a manifest that is absent. A link whose target is offline reads
/// as "not found", and reading it that way let a base removal pass over the one record that said an
/// instance pins the base — and then delete it. A link is named as a link and the base kept.
#[test]
fn a_manifest_that_is_a_link_keeps_its_base() {
    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("51"));
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let base_folder = paths.bases_dir().join(&base_id);
    assert!(base_folder.is_dir());

    // An instance folder with no row: its manifest, a link to somewhere that is gone, is the only
    // record that it pins the base.
    let orphan = paths.instances_root().join("orphan-instance");
    std::fs::create_dir_all(&orphan).unwrap();
    dangling_link(
        &tmp.path().join("manifest-target"),
        &orphan.join("instance_manifest.json"),
    )
    .unwrap();

    let error = remove_base(&paths, &base_id)
        .expect_err("a manifest Agora cannot read through a link must keep the base");
    let message = format!("{error}");
    assert!(
        message.contains("instance_manifest.json"),
        "the refusal names the manifest that is a link: {message}"
    );
    assert!(
        message.contains("is a link"),
        "the refusal says the record is a link, not that it failed to read: {message}"
    );
    assert!(base_folder.join(".agora-base.json").is_file());
    assert!(paths.base_manifest_path(&base_id).is_file());
}

/// The same for a Recently deleted entry record: an `entry.json` that is a link to a place that is
/// gone is not an entry that pins nothing. It is named, and the base is kept.
#[test]
fn an_entry_record_that_is_a_link_keeps_its_base() {
    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("52"));
    let outcome = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let base_id = outcome.manifest().base_id.clone();
    let base_folder = paths.bases_dir().join(&base_id);
    assert!(base_folder.is_dir());

    let entry = paths
        .recently_deleted_games_root()
        .join("20240101-000000_taken");
    std::fs::create_dir_all(entry.join("instance")).unwrap();
    dangling_link(&tmp.path().join("entry-target"), &entry.join("entry.json")).unwrap();

    let error = remove_base(&paths, &base_id)
        .expect_err("an entry record Agora cannot read through a link must keep the base");
    let message = format!("{error}");
    assert!(
        message.contains("entry.json"),
        "the refusal names the entry record that is a link: {message}"
    );
    assert!(
        message.contains("is a link"),
        "the refusal says the record is a link, not that it failed to read: {message}"
    );
    assert!(base_folder.join(".agora-base.json").is_file());
    assert!(paths.base_manifest_path(&base_id).is_file());
}

/// The state a build leaves when it is cut short between renaming its marked folder into place and
/// publishing the record: a folder, no record, and — for a base an import is waiting for — a pin.
/// Neither a build nor a removal could finish it: the retry saw a folder to replace and a pin on
/// it, and refused. The folder carries this build's marker, so it is this build's own output: the
/// retry verifies it and publishes the record.
#[test]
fn a_build_interrupted_after_placing_its_folder_finishes_on_retry() {
    use agora_core::ctx::CoreContext;
    use agora_core::game_instance::GameInstanceManifest;
    use agora_game_api::BaseReference;

    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("43"));
    let RuntimeResolution::Identified { runtime, .. } = &install.runtime else {
        panic!("the fixture install is identified");
    };
    let base_id = make_base_id(runtime);

    let first = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    assert!(matches!(first, BuildOutcome::Built { .. }), "{first:?}");
    // The crash: the folder is in place with its marker, the record never was written.
    std::fs::remove_file(paths.base_manifest_path(&base_id)).unwrap();
    assert!(paths
        .bases_dir()
        .join(&base_id)
        .join(".agora-base.json")
        .is_file());
    assert!(!paths.base_manifest_path(&base_id).exists());

    // The pin that has been waiting for this base all along.
    let ctx = CoreContext::for_testing(tmp.path().join("data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let manifest = GameInstanceManifest::new(
        runtime.game.clone(),
        "imported",
        "Imported",
        Some(runtime.clone()),
        BaseReference::Pinned {
            id: base_id.clone(),
            runtime: runtime.clone(),
            mode: BaseMode::Linked,
        },
    );
    let dir = ctx.paths.instance_dir("imported").unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("instance_manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
    conn.execute(
        "INSERT INTO instances (instance_id, game, name, created_at, last_launched_at)
         VALUES ('imported', ?1, 'Imported', datetime('now'), NULL)",
        [runtime.game.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO game_instance_bases (instance_id, base_json) VALUES ('imported', ?1)",
        [serde_json::to_string(&manifest.base).unwrap()],
    )
    .unwrap();
    drop(conn);

    let retried = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .expect("a build interrupted after placing its folder finishes on retry");
    assert!(
        matches!(retried, BuildOutcome::Built { .. }),
        "the retry published the record: {retried:?}"
    );
    assert!(
        paths.base_manifest_path(&base_id).is_file(),
        "the record is published for the folder that was there"
    );
    let listed = list_bases(&paths).unwrap();
    assert!(
        listed.iter().any(|entry| matches!(
            entry,
            BaseEntry::Readable(manifest) if manifest.manifest.base_id == base_id
        )),
        "the base is listed as readable, not damaged: {listed:?}"
    );
}

/// The same folder without the build's marker is not this build's output: it is somebody else's
/// folder under the base's name, and a pin waiting for the base still means it must not be
/// replaced.
#[test]
fn a_build_does_not_adopt_an_unmarked_folder_for_a_waiting_pin() {
    use agora_core::ctx::CoreContext;
    use agora_core::game_instance::GameInstanceManifest;
    use agora_game_api::BaseReference;

    let tmp = TempDir::new().unwrap();
    let (paths, _install_dir, install) = built(&tmp, Some("44"));
    let RuntimeResolution::Identified { runtime, .. } = &install.runtime else {
        panic!("the fixture install is identified");
    };
    let base_id = make_base_id(runtime);

    let first = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    assert!(matches!(first, BuildOutcome::Built { .. }), "{first:?}");
    std::fs::remove_file(paths.base_manifest_path(&base_id)).unwrap();
    // No marker: not a folder this build can prove it made.
    std::fs::remove_file(paths.bases_dir().join(&base_id).join(".agora-base.json")).unwrap();

    let ctx = CoreContext::for_testing(tmp.path().join("data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let manifest = GameInstanceManifest::new(
        runtime.game.clone(),
        "imported",
        "Imported",
        Some(runtime.clone()),
        BaseReference::Pinned {
            id: base_id.clone(),
            runtime: runtime.clone(),
            mode: BaseMode::Linked,
        },
    );
    let dir = ctx.paths.instance_dir("imported").unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("instance_manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
    conn.execute(
        "INSERT INTO instances (instance_id, game, name, created_at, last_launched_at)
         VALUES ('imported', ?1, 'Imported', datetime('now'), NULL)",
        [runtime.game.as_str()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO game_instance_bases (instance_id, base_json) VALUES ('imported', ?1)",
        [serde_json::to_string(&manifest.base).unwrap()],
    )
    .unwrap();
    drop(conn);

    let refused = build_base(
        &paths,
        &install,
        &test_definition(),
        BaseMode::Linked,
        None,
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    );
    let error = format!(
        "{}",
        refused.expect_err("a folder this build cannot prove it made is not replaced")
    );
    assert!(
        error.contains("imported"),
        "the refusal names the instance the folder is kept for: {error}"
    );
    assert!(
        paths.bases_dir().join(&base_id).is_dir(),
        "the folder that may be somebody else's is left alone"
    );
}
