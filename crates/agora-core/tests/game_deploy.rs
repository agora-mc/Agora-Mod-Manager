use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The user-data folders are redirected by `AGORA_TEST_USER_DATA_ROOT`, a process-wide setting, so
/// the tests that set it run one at a time (`cargo test` runs a file's tests as threads of one process).
static USER_DATA: std::sync::Mutex<()> = std::sync::Mutex::new(());

use agora_core::ctx::CoreContext;
use agora_core::game_base::{get_file_identity, BaseMode};
use agora_core::game_deploy::{
    add_content, deploy, deployment_dir, move_content, plan, remove_content, set_content_enabled,
    set_content_own_copy, undeploy, visible_file_source, visible_paths, DeployError, DeployMode,
    DeployOutcome, FileSource, Placement,
};
use agora_core::game_discovery::{DiscoveredInstall, DiscoveryReport, InstallCapabilities};
use agora_core::game_instance::{
    create, get_manifest, prepare_launch_with_discovery, GameInstanceRecord, InstanceError,
    VfsFailure,
};
use agora_core::game_mod_ini;
use agora_core::game_registry::{
    GameRegistry, IdentifiedInstall, PackageSource, RuntimeResolution,
};
use agora_game_api::{
    BaseReference, DeploymentStrategy, GameDefinition, GameId, GamePackage, GamePath, InstallId,
    InstallKind, LaunchRecipe, LaunchValue, PackageDefinition, RelPath, RuntimeIdentity, StoreId,
    StoreIdentifier, UserDataLocation, UserFileMapping, UserFileStrategy,
};
use tempfile::TempDir;

struct TestPackage(PackageDefinition);

impl GamePackage for TestPackage {
    fn definition(&self) -> &PackageDefinition {
        &self.0
    }
}

fn register_test_game_with_features(def: GameDefinition) -> Arc<GameRegistry> {
    let mut builder = GameRegistry::builder();
    let pkg_def = PackageDefinition {
        id: format!("test.{}", def.id),
        version: semver::Version::new(0, 1, 0),
        api_range: semver::VersionReq::parse(">=0.1, <0.2").unwrap(),
        parents: vec![],
        game_templates: std::collections::BTreeMap::new(),
        behaviours: None,
        games: vec![def],
        frameworks: vec![],
        tools: vec![],
    };
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "test".into(),
            },
            Arc::new(TestPackage(pkg_def)),
        )
        .expect("register test package");
    Arc::new(builder.build())
}

fn make_test_definition() -> GameDefinition {
    GameDefinition {
        long_path_aware: false,
        snapshot: None,
        mo2_game_name: None,
        import_ids: Default::default(),
        session: Default::default(),
        id: GameId::new("test-game").unwrap(),
        extends: None,
        name: "Test Game".into(),
        stores: vec![StoreIdentifier {
            store: StoreId::new("steam").unwrap(),
            product: "12345".into(),
            install_markers: Vec::new(),
        }],
        version_sources: vec![],
        deployment: DeploymentStrategy::VirtualFileSystem,
        content_rules: vec![],
        framework_ids: vec![],
        tool_ids: vec![],
        launch: Some(LaunchRecipe {
            executable: GamePath::Runtime {
                path: RelPath::new("Game.exe").unwrap(),
            },
            arguments: vec![LaunchValue::Literal {
                value: "-test".into(),
            }],
            environment: Default::default(),
            working_directory: GamePath::Runtime {
                path: RelPath::default(),
            },
        }),
        user_files: vec![],
        save_paths: vec![],
        linked_archive_patterns: vec!["Data/*.bsa".into()],
        declared_writes: vec!["writeable_base.txt".into()],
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
    std::fs::write(dir.join("Game.exe"), b"fake game binary").unwrap();
    std::fs::write(dir.join("base_file.txt"), b"initial base file").unwrap();
    std::fs::write(dir.join("writeable_base.txt"), b"initial writeable base").unwrap();
    let data_dir = dir.join("Data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(data_dir.join("Skyrim.bsa"), b"BSA DATA").unwrap();
}

fn make_test_install(install_dir: &Path, readable: bool, relocatable: bool) -> IdentifiedInstall {
    let store_id = StoreId::new("steam").unwrap();
    let runtime = RuntimeIdentity {
        game: GameId::new("test-game").unwrap(),
        store: store_id.clone(),
        version: "1.0.0".into(),
        build: None,
    };
    let detector = agora_core::game_discovery::volume::VolumeDetector::new();
    let volume = detector.get_volume_info(install_dir);
    let install_id = InstallId::new("steam:12345").unwrap();
    let discovered = DiscoveredInstall {
        store: store_id,
        product: "12345".into(),
        name: "Test Game".into(),
        kind: InstallKind::BaseGame,
        parent_product: None,
        location: install_dir.to_path_buf(),
        store_version: Some(runtime.version.clone()),
        store_build: runtime.build.clone(),
        executables: vec!["Game.exe".into()],
        capabilities: InstallCapabilities {
            executables_readable: readable,
            accepts_new_files: true,
            relocatable,
        },
        volume,
    };
    IdentifiedInstall {
        game: runtime.game.clone(),
        install_id,
        discovered,
        add_ons: vec![],
        runtime: RuntimeResolution::Identified {
            runtime,
            source: "executable".into(),
        },
    }
}

fn create_test_context(tmp: &TempDir, def: &GameDefinition) -> CoreContext {
    let ctx = CoreContext::for_testing(tmp.path().join("app_data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let registry = register_test_game_with_features(def.clone());
    ctx.with_games(registry)
}

fn create_pinned_instance(
    ctx: &CoreContext,
    install: &IdentifiedInstall,
    def: &GameDefinition,
    name: &str,
) -> GameInstanceRecord {
    create(ctx, install, def, name, None, BaseMode::Linked, &|_| {}).expect("create instance")
}

fn add_content_folder(ctx: &CoreContext, name: &str, files: &[(&str, &[u8])]) -> String {
    let mod_dir = tempfile::tempdir().unwrap();
    for (rel, content) in files {
        let p = mod_dir.path().join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&p, content).unwrap();
    }
    let outcome = agora_core::content_store::add_folder(ctx, mod_dir.path(), Some(name)).unwrap();
    outcome.item().item_id.clone()
}

#[test]
fn test_priority_and_reordering_and_mount_path() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "PriorityTest");

    // Create item 1: conflict.txt ("item 1") and item1_only.txt
    let item1_id = add_content_folder(
        &ctx,
        "Mod1",
        &[("conflict.txt", b"item 1"), ("item1_only.txt", b"only 1")],
    );

    // Create item 2: conflict.txt ("item 2")
    let item2_id = add_content_folder(&ctx, "Mod2", &[("conflict.txt", b"item 2")]);

    // Create item 3: mount_path = "Data", file = "mounted.txt"
    let item3_id = add_content_folder(&ctx, "Mod3", &[("mounted.txt", b"in Data")]);

    // Add in order: item1, item2, item3
    let l1 = add_content(&ctx, &inst.instance_id, &item1_id, None, None).unwrap();
    let l2 = add_content(&ctx, &inst.instance_id, &item2_id, None, None).unwrap();
    let _l3 = add_content(&ctx, &inst.instance_id, &item3_id, Some("Data"), None).unwrap();

    // 1. Check plan: item 2 overrides item 1 on conflict.txt
    let p = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    let conflict_override = p
        .overrides
        .iter()
        .find(|o| o.path.as_str() == "conflict.txt")
        .expect("expected override for conflict.txt");
    assert_eq!(conflict_override.winner, l2.id.as_str());
    assert_eq!(conflict_override.hidden, vec![l1.id.as_str()]);

    // Check mounted file path
    let mounted_planned = p
        .files
        .iter()
        .find(|f| f.path.as_str() == "Data/mounted.txt")
        .expect("mounted.txt should be under Data/");
    assert_eq!(mounted_planned.path.as_str(), "Data/mounted.txt");

    // 2. Reordering: move item 2 to position 0 (so order becomes item2, item1, item3)
    move_content(&ctx, &inst.instance_id, &item2_id, 0).unwrap();
    let p_reordered = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    let conflict_override2 = p_reordered
        .overrides
        .iter()
        .find(|o| o.path.as_str() == "conflict.txt")
        .expect("expected override after reordering");
    // Now item 1 is after item 2, so item 1 wins!
    assert_eq!(conflict_override2.winner, l1.id.as_str());
    assert_eq!(conflict_override2.hidden, vec![l2.id.as_str()]);

    // 3. Disabling: disable item 1, now item 2 is unhidden and wins
    set_content_enabled(&ctx, &inst.instance_id, &item1_id, false).unwrap();
    let p_disabled = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    // conflict.txt now has only item 2, no override
    let file = p_disabled
        .files
        .iter()
        .find(|f| f.path.as_str() == "conflict.txt")
        .expect("conflict.txt still planned");
    match &file.source {
        FileSource::Content { item_id, .. } => assert_eq!(item_id, &item2_id),
        _ => panic!("expected content source"),
    }
    assert!(
        p_disabled
            .overrides
            .iter()
            .all(|o| o.path.as_str() != "conflict.txt"),
        "no override when lower layer is disabled"
    );
}

#[test]
fn test_case_insensitivity_override() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "CaseTest");

    let item1 = add_content_folder(&ctx, "Layer1", &[("data/file.txt", b"lowercase")]);
    let item2 = add_content_folder(&ctx, "Layer2", &[("DATA/FILE.TXT", b"UPPERCASE")]);

    let _l1 = add_content(&ctx, &inst.instance_id, &item1, None, None).unwrap();
    let _l2 = add_content(&ctx, &inst.instance_id, &item2, None, None).unwrap();

    let p = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    // The winning layer's casing should be kept: DATA/FILE.TXT
    let planned = p
        .files
        .iter()
        .find(|f| f.path.as_str().eq_ignore_ascii_case("data/file.txt"))
        .expect("found planned file");
    assert_eq!(planned.path.as_str(), "DATA/FILE.TXT");

    // Deploy and verify
    let outcome = deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    assert!(matches!(outcome, DeployOutcome::Built { .. }));

    let game_dir = deployment_dir(&ctx, &inst.instance_id).unwrap().unwrap();
    assert!(game_dir.join("DATA").join("FILE.TXT").exists());
}

#[test]
fn non_ascii_case_paths_are_one_file_and_the_later_mod_wins() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "NonAsciiCase");

    let upper = add_content_folder(&ctx, "Upper", &[("Data/Ü/Shared.txt", b"upper")]);
    let lower = add_content_folder(&ctx, "Lower", &[("data/ü/shared.txt", b"lower")]);
    add_content(&ctx, &inst.instance_id, &upper, None, None).unwrap();
    add_content(&ctx, &inst.instance_id, &lower, None, None).unwrap();

    let p = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    let rows: Vec<_> = p
        .files
        .iter()
        .filter(|f| {
            f.path.as_str().ends_with("Shared.txt") || f.path.as_str().ends_with("shared.txt")
        })
        .collect();
    assert_eq!(rows.len(), 1, "{:?}", p.files);
    let FileSource::Content { item_id, .. } = &rows[0].source else {
        panic!("not a content file: {:?}", rows[0].source);
    };
    assert_eq!(item_id, &lower);

    deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    let game_dir = deployment_dir(&ctx, &inst.instance_id).unwrap().unwrap();
    assert_eq!(
        std::fs::read(game_dir.join("data").join("ü").join("shared.txt")).unwrap(),
        b"lower"
    );
}

#[test]
fn sharp_s_and_ss_are_two_different_files() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "SharpS");

    let item = add_content_folder(&ctx, "Letter", &[("Data/ß.txt", b"eszett")]);
    add_content(&ctx, &inst.instance_id, &item, None, None).unwrap();
    let item = add_content_folder(&ctx, "Caps", &[("Data/SS.txt", b"two letters")]);
    add_content(&ctx, &inst.instance_id, &item, None, None).unwrap();

    let p = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    assert_eq!(
        p.files
            .iter()
            .filter(|f| {
                let p = f.path.as_str();
                p.starts_with("Data/") && p.ends_with(".txt")
            })
            .count(),
        2,
        "{:?}",
        p.files
    );
}

#[test]
fn precomposed_and_decomposed_accents_are_two_different_files() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "Accents");

    let item = add_content_folder(&ctx, "Precomposed", &[("Data/é.txt", b"precomposed")]);
    add_content(&ctx, &inst.instance_id, &item, None, None).unwrap();
    let item = add_content_folder(&ctx, "Decomposed", &[("Data/e\u{301}.txt", b"decomposed")]);
    add_content(&ctx, &inst.instance_id, &item, None, None).unwrap();

    let p = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    assert_eq!(
        p.files
            .iter()
            .filter(|f| {
                let p = f.path.as_str();
                p.starts_with("Data/") && p.ends_with(".txt")
            })
            .count(),
        2,
        "{:?}",
        p.files
    );
}

#[test]
fn an_old_deployment_record_is_still_matched_after_the_case_fold_change() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "OldRecord");

    let old = add_content_folder(&ctx, "Old", &[("Data/Old.txt", b"old")]);
    add_content(&ctx, &inst.instance_id, &old, None, None).unwrap();
    deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();

    // A record written by today's code names the path as the plan does, not a folded key.
    let game_dir = deployment_dir(&ctx, &inst.instance_id).unwrap().unwrap();
    let record_path = game_dir.parent().unwrap().join("deployment.json");
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
    assert!(
        record["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "Data/Old.txt"),
        "{record}"
    );

    // A plan change updates in place, keeping the recorded file.
    let new = add_content_folder(&ctx, "New", &[("Data/New.txt", b"new")]);
    add_content(&ctx, &inst.instance_id, &new, None, None).unwrap();
    let outcome = deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    assert!(
        matches!(outcome, DeployOutcome::Built { kept, removed: 0, .. } if kept > 0),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read(game_dir.join("Data").join("Old.txt")).unwrap(),
        b"old"
    );
}

#[cfg(windows)]
#[test]
fn a_record_spelled_in_another_case_still_matches_the_farm() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "RecasedRecord");

    let old = add_content_folder(&ctx, "Old", &[("Data/Old.txt", b"old")]);
    add_content(&ctx, &inst.instance_id, &old, None, None).unwrap();
    deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();

    let game_dir = deployment_dir(&ctx, &inst.instance_id).unwrap().unwrap();
    let record_path = game_dir.parent().unwrap().join("deployment.json");
    let mut record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
    for file in record["files"].as_array_mut().unwrap() {
        if file["path"] == "Data/Old.txt" {
            file["path"] = serde_json::Value::String("DATA/OLD.TXT".into());
        }
    }
    std::fs::write(&record_path, serde_json::to_string_pretty(&record).unwrap()).unwrap();

    let new = add_content_folder(&ctx, "New", &[("Data/New.txt", b"new")]);
    add_content(&ctx, &inst.instance_id, &new, None, None).unwrap();
    let outcome = deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    assert!(
        matches!(outcome, DeployOutcome::Built { kept, removed: 0, .. } if kept > 0),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read(game_dir.join("Data").join("Old.txt")).unwrap(),
        b"old"
    );
}

#[test]
fn test_file_folder_conflict_across_layers() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "ConflictTest");

    let item1 = add_content_folder(&ctx, "FileLayer", &[("Data/x", b"file content")]);
    let item2 = add_content_folder(&ctx, "FolderLayer", &[("Data/x/y", b"child content")]);

    add_content(&ctx, &inst.instance_id, &item1, None, None).unwrap();
    add_content(&ctx, &inst.instance_id, &item2, None, None).unwrap();

    let err = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap_err();
    match err {
        DeployError::FileFolderConflict {
            file_path,
            file_layer,
            folder_path,
            folder_layer,
        } => {
            assert_eq!(file_path.as_str(), "Data/x");
            assert_eq!(folder_path.as_str(), "Data/x/y");
            assert!(!file_layer.is_empty());
            assert!(!folder_layer.is_empty());
        }
        other => panic!("expected FileFolderConflict, got {other:?}"),
    }
}

#[test]
fn test_links_vs_copies_placement() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "PlacementTest");

    let item1 = add_content_folder(&ctx, "ModContent", &[("mod_file.txt", b"mod content")]);
    add_content(&ctx, &inst.instance_id, &item1, None, None).unwrap();

    // 1. Plan in Links mode
    let plan_links = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    let base_file = plan_links
        .files
        .iter()
        .find(|f| f.path.as_str() == "base_file.txt")
        .unwrap();
    assert_eq!(base_file.placement, Placement::Link);

    let declared_write = plan_links
        .files
        .iter()
        .find(|f| f.path.as_str() == "writeable_base.txt")
        .unwrap();
    assert_eq!(declared_write.placement, Placement::Copy);

    let mod_file = plan_links
        .files
        .iter()
        .find(|f| f.path.as_str() == "mod_file.txt")
        .unwrap();
    assert_eq!(mod_file.placement, Placement::Link);

    // 2. Deploy in Links mode
    deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    let game_dir = deployment_dir(&ctx, &inst.instance_id).unwrap().unwrap();

    // Base file is linked: FileIdentity matches base source
    let base_id = match &inst.base {
        BaseReference::Pinned { id, .. } => id,
        _ => panic!("expected pinned base"),
    };
    let base_manifest_content =
        std::fs::read_to_string(ctx.paths.base_manifest_path(base_id)).unwrap();
    let base_manifest: agora_core::game_base::BaseManifest =
        serde_json::from_str(&base_manifest_content).unwrap();
    let source_base_file = base_manifest.location.join("base_file.txt");
    let deployed_base_file = game_dir.join("base_file.txt");
    let id_src = get_file_identity(&source_base_file).unwrap();
    let id_deployed = get_file_identity(&deployed_base_file).unwrap();
    assert_eq!(
        id_src, id_deployed,
        "linked base file should share identity"
    );

    // Declared write file is copied: FileIdentity does NOT match
    let source_decl_file = base_manifest.location.join("writeable_base.txt");
    let deployed_decl_file = game_dir.join("writeable_base.txt");
    let id_decl_src = get_file_identity(&source_decl_file).unwrap();
    let id_decl_deployed = get_file_identity(&deployed_decl_file).unwrap();
    assert_ne!(
        id_decl_src, id_decl_deployed,
        "copied declared write should not share identity"
    );

    // Content file link
    let deployed_mod = game_dir.join("mod_file.txt");
    #[cfg(windows)]
    {
        // Deny ACL prevents writing to mod link
        let write_res = std::fs::OpenOptions::new().write(true).open(&deployed_mod);
        assert_eq!(
            write_res.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    // Deleting the link succeeds because game folder has FILE_DELETE_CHILD
    std::fs::remove_file(&deployed_mod).expect("deleting link should succeed");
    assert!(!deployed_mod.exists());

    // 3. Plan in Copies mode copies everything
    let plan_copies = plan(&ctx, &inst.instance_id, &def, DeployMode::Copies).unwrap();
    for f in &plan_copies.files {
        assert_eq!(f.placement, Placement::Copy);
    }
}

#[test]
fn test_harvest_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "HarvestTest");

    let item1 = add_content_folder(&ctx, "ModContent", &[("mod_item.txt", b"mod 1")]);
    add_content(&ctx, &inst.instance_id, &item1, None, None).unwrap();

    deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    let game_dir = deployment_dir(&ctx, &inst.instance_id).unwrap().unwrap();

    // 1. Game creates a new file
    let save_dir = game_dir.join("saves");
    std::fs::create_dir_all(&save_dir).unwrap();
    std::fs::write(save_dir.join("quicksave.dat"), b"saved game data").unwrap();

    // 2. Game modifies a copied file (declared write)
    std::fs::write(
        game_dir.join("writeable_base.txt"),
        b"modified writeable base",
    )
    .unwrap();

    // 3. Game modifies a linked base file (writes through)
    std::fs::write(game_dir.join("base_file.txt"), b"modified base file!").unwrap();

    // 4. Game deletes a deployed content file
    std::fs::remove_file(game_dir.join("mod_item.txt")).unwrap();

    // Undeploy and harvest
    let harvest = undeploy(&ctx, &inst.instance_id).unwrap();

    // Verify harvest report
    assert!(
        harvest
            .copied_to_writable
            .iter()
            .any(|p| p.as_str() == "saves/quicksave.dat"),
        "new file harvested"
    );
    assert!(
        harvest
            .copied_to_writable
            .iter()
            .any(|p| p.as_str() == "writeable_base.txt"),
        "changed copied file harvested"
    );
    assert!(
        harvest
            .copied_to_writable
            .iter()
            .any(|p| p.as_str() == "base_file.txt"),
        "changed linked file harvested"
    );
    assert!(
        harvest
            .base_files_changed
            .iter()
            .any(|c| c.path.as_str() == "base_file.txt"),
        "base file reported in base_files_changed"
    );
    assert!(
        harvest
            .whiteouts_added
            .iter()
            .any(|p| p.as_str() == "mod_item.txt"),
        "deleted content file added as whiteout"
    );

    // Verify files in instance's writable directory
    let instance_dir = ctx.paths.instances_root().join(&inst.instance_id);
    let writable_dir = instance_dir.join("writable");
    assert_eq!(
        std::fs::read(writable_dir.join("saves/quicksave.dat")).unwrap(),
        b"saved game data"
    );
    assert_eq!(
        std::fs::read(writable_dir.join("writeable_base.txt")).unwrap(),
        b"modified writeable base"
    );
    assert_eq!(
        std::fs::read(writable_dir.join("base_file.txt")).unwrap(),
        b"modified base file!"
    );

    // Verify manifest has whiteout
    let manifest = get_manifest(&ctx, &inst.instance_id).unwrap();
    let writable_layer = manifest
        .layers
        .layers()
        .iter()
        .find(|l| l.id.as_str() == "writable")
        .expect("writable layer in manifest");
    assert!(writable_layer
        .whiteouts
        .iter()
        .any(|w| w.as_str() == "mod_item.txt"));

    // 5. Deploy again: writable layer should now be deployed
    deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    let game_dir2 = deployment_dir(&ctx, &inst.instance_id).unwrap().unwrap();
    assert!(game_dir2.join("saves/quicksave.dat").exists());
    assert!(!game_dir2.join("mod_item.txt").exists()); // Whited out

    // 6. Delete a file that came from writable: should remove it from writable, NOT add whiteout
    std::fs::remove_file(game_dir2.join("saves/quicksave.dat")).unwrap();
    let harvest2 = undeploy(&ctx, &inst.instance_id).unwrap();
    assert!(
        !writable_dir.join("saves/quicksave.dat").exists(),
        "deleting writable file should remove it from writable dir"
    );
    assert!(
        !harvest2
            .whiteouts_added
            .iter()
            .any(|w| w.as_str() == "saves/quicksave.dat"),
        "deleting writable file should not add a whiteout"
    );
}

#[test]
fn test_rebuilding_uptodate_and_delta() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "RebuildTest");

    let item1 = add_content_folder(&ctx, "ModContent", &[("mod_item.txt", b"mod 1")]);
    add_content(&ctx, &inst.instance_id, &item1, None, None).unwrap();

    // First deploy: Built
    let outcome1 = deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    assert!(matches!(outcome1, DeployOutcome::Built { .. }));

    // Second deploy without changes: UpToDate
    let outcome2 = deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    assert!(matches!(outcome2, DeployOutcome::UpToDate { .. }));

    // Add content: should rebuild
    let item2 = add_content_folder(&ctx, "ModContent2", &[("mod_item2.txt", b"mod 2")]);
    add_content(&ctx, &inst.instance_id, &item2, None, None).unwrap();

    let outcome3 = deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    assert!(matches!(outcome3, DeployOutcome::Built { .. }));
}

#[test]
fn test_undeploy_safety_checks() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "SafetyTest");

    let item1 = add_content_folder(&ctx, "ModContent", &[("mod_item.txt", b"mod 1")]);
    add_content(&ctx, &inst.instance_id, &item1, None, None).unwrap();

    deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    let game_dir = deployment_dir(&ctx, &inst.instance_id).unwrap().unwrap();
    let record_path = game_dir.parent().unwrap().join("deployment.json");
    assert!(record_path.exists());

    // Tamper with record: change instance_id
    let mut rec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
    rec["instance_id"] = serde_json::Value::String("someone-elses-instance".into());
    std::fs::write(&record_path, serde_json::to_string_pretty(&rec).unwrap()).unwrap();

    // Undeploy must refuse
    let err = undeploy(&ctx, &inst.instance_id).unwrap_err();
    assert!(
        matches!(err, DeployError::InvalidDeploymentDir(_)),
        "expected InvalidDeploymentDir on instance_id mismatch, got {err:?}"
    );
    assert!(game_dir.exists(), "game_dir must NOT be deleted on error");
}

#[test]
fn test_content_removal_refused_when_in_use() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "InUseTest");

    let item_id = add_content_folder(&ctx, "InUseMod", &[("mod.txt", b"data")]);
    add_content(&ctx, &inst.instance_id, &item_id, None, None).unwrap();

    // 1. Content removal refused naming instance
    let err = agora_core::content_store::remove_item(&ctx, &item_id).unwrap_err();
    match err {
        agora_core::content_store::ContentError::InUse {
            instances,
            instance_ids,
            ..
        } => {
            assert!(
                instances.contains("InUseTest"),
                "shows the name: {instances}"
            );
            assert!(instance_ids.contains(&inst.instance_id), "keeps the id");
        }
        other => panic!("expected ContentError::InUse, got {other:?}"),
    }

    // 2. Remove content from the instance. The recovery points taken around
    //    the change still name the item, so removal stays refused until they
    //    are deleted: a snapshot must not lose the mod it could restore.
    remove_content(&ctx, &inst.instance_id, &item_id).unwrap();
    let err = agora_core::content_store::remove_item(&ctx, &item_id)
        .expect_err("a recovery point still names the item");
    assert!(
        format!("{err}").contains("snapshot"),
        "names the snapshot: {err}"
    );

    let instance_dir = ctx.paths.instance_dir(&inst.instance_id).unwrap();
    for snapshot in agora_core::snapshot::list_snapshots(&instance_dir).unwrap() {
        agora_core::snapshot::delete_snapshot(&instance_dir, &snapshot.id).unwrap();
    }
    agora_core::content_store::remove_item(&ctx, &item_id).expect("remove succeeds now");

    // 3. Corrupt manifest refuses removal (fail closed)
    let item_id2 = add_content_folder(&ctx, "InUseMod2", &[("mod2.txt", b"data")]);
    let manifest_path = ctx
        .paths
        .instances_root()
        .join(&inst.instance_id)
        .join("instance_manifest.json");
    std::fs::write(&manifest_path, b"not valid json").unwrap();

    let err2 = agora_core::content_store::remove_item(&ctx, &item_id2).unwrap_err();
    assert!(
        matches!(
            err2,
            agora_core::content_store::ContentError::UnreadableManifest { .. }
        ),
        "expected UnreadableManifest, got {err2:?}"
    );
}

#[test]
fn test_launch_deployment_integration() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "LaunchTest");

    let item_id = add_content_folder(&ctx, "LaunchMod", &[("mod.txt", b"mod data")]);
    add_content(&ctx, &inst.instance_id, &item_id, None, None).unwrap();

    let report = DiscoveryReport {
        installs: vec![install.discovered.clone()],
        warnings: vec![],
    };

    // 1. Pinned instance with content auto-deploys. The test machine has no agora_vfs.dll beside
    // the test executable, so say the launch may fall back to links (this test is about the
    // deployment, not about the choice).
    let prepared = agora_core::game_instance::prepare_launch_with(
        &ctx,
        &inst.instance_id,
        &def,
        agora_core::game_instance::LaunchOptions {
            on_vfs_failure: VfsFailure::FallBack,
            ..Default::default()
        },
        &|| report.clone(),
        &agora_core::game_launch::SystemLauncher,
    )
    .expect("prepare launch should succeed");
    assert!(
        prepared.deploy_outcome.is_some(),
        "deploy_outcome must be returned"
    );
    let expected_game_dir = deployment_dir(&ctx, &inst.instance_id).unwrap().unwrap();
    assert_eq!(prepared.resolved.cwd, expected_game_dir);

    // 2. Unpinned instance: create with readable: false
    let unpinned_install = make_test_install(&install_dir, false, true);
    let unpinned_inst = create(
        &ctx,
        &unpinned_install,
        &def,
        "UnpinnedStore",
        None,
        BaseMode::Linked,
        &|_| {},
    )
    .unwrap();
    assert!(matches!(unpinned_inst.base, BaseReference::Unpinned { .. }));

    // Unpinned instance without content launches vanilla from store install
    let unpinned_report = DiscoveryReport {
        installs: vec![unpinned_install.discovered.clone()],
        warnings: vec![],
    };
    let unpinned_prep =
        prepare_launch_with_discovery(&ctx, &unpinned_inst.instance_id, &def, false, &|| {
            unpinned_report.clone()
        })
        .expect("unpinned vanilla launch should succeed");
    assert!(unpinned_prep.deploy_outcome.is_none());
    assert_eq!(unpinned_prep.resolved.cwd, install_dir);

    // Unpinned instance with content returns deploy error
    add_content(&ctx, &unpinned_inst.instance_id, &item_id, None, None).unwrap();
    let err = prepare_launch_with_discovery(&ctx, &unpinned_inst.instance_id, &def, false, &|| {
        unpinned_report.clone()
    })
    .unwrap_err();
    match err {
        InstanceError::Deploy(DeployError::UnpinnedInstance(id)) => {
            assert_eq!(id, unpinned_inst.instance_id);
        }
        other => panic!("expected DeployError::UnpinnedInstance, got {other:?}"),
    }

    // Direct plan call on unpinned instance with content also returns UnpinnedInstance
    let plan_err = plan(&ctx, &unpinned_inst.instance_id, &def, DeployMode::Links).unwrap_err();
    assert!(matches!(plan_err, DeployError::UnpinnedInstance(_)));
}

#[test]
fn test_deploy_source_path_filtering_and_boundary() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);

    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "SourcePathTest");

    // Item with files under MyMod, MyModX, and top-level
    let item_id = add_content_folder(
        &ctx,
        "ModWithSubfolder",
        &[
            ("MyMod/textures/a.dds", b"dds bytes"),
            ("MyMod/meshes/b.nif", b"nif bytes"),
            ("MyModX/c.dds", b"other bytes"),
            ("readme.txt", b"docs"),
        ],
    );

    // 1. Layer with source_path: "MyMod", mount_path: "Data"
    let _layer = add_content(
        &ctx,
        &inst.instance_id,
        &item_id,
        Some("Data"),
        Some("MyMod"),
    )
    .unwrap();

    let p = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    // Only MyMod files should be deployed, stripped under mount_path "Data"
    assert!(p
        .files
        .iter()
        .any(|f| f.path.as_str() == "Data/textures/a.dds"));
    assert!(p
        .files
        .iter()
        .any(|f| f.path.as_str() == "Data/meshes/b.nif"));
    // MyModX/c.dds must NOT match MyMod
    assert!(!p.files.iter().any(|f| f.path.as_str().contains("c.dds")));
    assert!(!p
        .files
        .iter()
        .any(|f| f.path.as_str().contains("readme.txt")));

    // 2. Layer with source_path matching nothing deploys nothing and records a warning
    let item_id2 = add_content_folder(&ctx, "ModEmptyMatch", &[("other/file.txt", b"data")]);
    let layer2 = add_content(
        &ctx,
        &inst.instance_id,
        &item_id2,
        Some("Data"),
        Some("NonExistentFolder"),
    )
    .unwrap();

    let p2 = plan(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap();
    assert!(
        p2.warnings.iter().any(|w| w.contains(layer2.id.as_str())),
        "warnings must name the layer: {:?}",
        p2.warnings
    );
}

// ---------------------------------------------------------------------------
// Virtual file system rung (MASTER_SPEC §26.5, rung 1)
// ---------------------------------------------------------------------------

fn instance_writable_dir(ctx: &CoreContext, instance_id: &str) -> std::path::PathBuf {
    ctx.paths
        .instance_dir(instance_id)
        .unwrap()
        .join("writable")
}

fn write_file(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn find<'a>(
    plan: &'a agora_core::game_deploy::DeploymentPlan,
    path: &str,
) -> Option<&'a agora_core::game_deploy::PlannedFile> {
    plan.files.iter().find(|f| f.path.as_str() == path)
}

#[test]
fn virtual_plan_copies_declared_writes_and_leaves_the_writable_layer_out() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "VirtualPlan");
    let id = &inst.instance_id;

    let item = add_content_folder(&ctx, "Mod", &[("mod_file.txt", b"mod")]);
    add_content(&ctx, id, &item, None, None).unwrap();

    let writable = instance_writable_dir(&ctx, id);
    write_file(&writable.join("saves/quick.dat"), b"save");
    write_file(&writable.join("base_file.txt"), b"game's own version");

    let virt = plan(&ctx, id, &def, DeployMode::Virtual).unwrap();
    // A declared write is the instance's own copy even under the VFS: DLLs loaded while the game
    // starts write before the hooks exist, and through a link that write would reach the base.
    assert_eq!(
        find(&virt, "writeable_base.txt").unwrap().placement,
        Placement::Copy
    );
    assert_eq!(
        find(&virt, "mod_file.txt").unwrap().placement,
        Placement::Link
    );
    // The writable layer is shown on top by the VFS, not placed in the farm.
    assert!(find(&virt, "saves/quick.dat").is_none());
    assert!(matches!(
        find(&virt, "base_file.txt").unwrap().source,
        FileSource::Base { .. }
    ));
    assert!(!virt
        .files
        .iter()
        .any(|f| matches!(f.source, FileSource::Writable { .. })));

    // Links and Copies still place it, and still copy a declared write.
    let links = plan(&ctx, id, &def, DeployMode::Links).unwrap();
    assert!(find(&links, "saves/quick.dat").is_some());
    assert!(matches!(
        find(&links, "base_file.txt").unwrap().source,
        FileSource::Writable { .. }
    ));
    assert_eq!(
        find(&links, "writeable_base.txt").unwrap().placement,
        Placement::Copy
    );

    // A change to the writable layer alone leaves the virtual farm's fingerprint alone,
    // and changes the link farm's.
    write_file(&writable.join("saves/another.dat"), b"more");
    write_file(&writable.join("base_file.txt"), b"rewritten again, longer");
    let virt_after = plan(&ctx, id, &def, DeployMode::Virtual).unwrap();
    let links_after = plan(&ctx, id, &def, DeployMode::Links).unwrap();
    assert_eq!(virt.fingerprint, virt_after.fingerprint);
    assert_ne!(links.fingerprint, links_after.fingerprint);
}

#[test]
fn vfs_whiteout_markers_hide_lower_files_in_every_mode() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "Whiteouts");
    let id = &inst.instance_id;

    let item = add_content_folder(
        &ctx,
        "Mod",
        &[
            ("mod_file.txt", b"mod"),
            ("Scripts/a.pex", b"a"),
            ("Scripts/b.pex", b"b"),
        ],
    );
    add_content(&ctx, id, &item, None, None).unwrap();

    for mode in [DeployMode::Links, DeployMode::Copies, DeployMode::Virtual] {
        let p = plan(&ctx, id, &def, mode).unwrap();
        assert!(find(&p, "base_file.txt").is_some(), "{mode}");
        assert!(find(&p, "mod_file.txt").is_some(), "{mode}");
        assert!(find(&p, "Scripts/a.pex").is_some(), "{mode}");
    }

    // What the VFS writes when a game deletes a base file, a mod file, and a whole mod folder
    // (a folder's marker hides everything under it).
    let writable = instance_writable_dir(&ctx, id);
    write_file(&writable.join(".agvfs-wh/base_file.txt.wh"), b"");
    write_file(&writable.join(".agvfs-wh/Mod_File.txt.wh"), b"");
    write_file(&writable.join(".agvfs-wh/scripts.wh"), b"");

    for mode in [DeployMode::Links, DeployMode::Copies, DeployMode::Virtual] {
        let p = plan(&ctx, id, &def, mode).unwrap();
        assert!(find(&p, "base_file.txt").is_none(), "{mode}");
        assert!(find(&p, "mod_file.txt").is_none(), "{mode}");
        assert!(find(&p, "Scripts/a.pex").is_none(), "{mode}");
        assert!(find(&p, "Scripts/b.pex").is_none(), "{mode}");
        // Everything else is still there, and the marker folder is never deployed.
        assert!(find(&p, "Game.exe").is_some(), "{mode}");
        assert!(find(&p, "Data/Skyrim.bsa").is_some(), "{mode}");
        assert!(
            !p.files
                .iter()
                .any(|f| f.path.as_str().to_ascii_lowercase().contains("agvfs-wh")),
            "{mode}: marker folder deployed"
        );
    }

    // The game recreated a deleted file: the writable file wins over the marker in the
    // modes that place the writable layer.
    write_file(&writable.join("base_file.txt"), b"recreated");
    let links = plan(&ctx, id, &def, DeployMode::Links).unwrap();
    assert!(matches!(
        find(&links, "base_file.txt").unwrap().source,
        FileSource::Writable { .. }
    ));
}

#[test]
fn overlay_whiteouts_hide_lower_files_in_links_and_copies() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "OverlayWhiteouts");
    let id = &inst.instance_id;

    let item = add_content_folder(
        &ctx,
        "Mod",
        &[
            ("mod_file.txt", b"mod"),
            ("Scripts/a.pex", b"a"),
            ("Scripts/b.pex", b"b"),
        ],
    );
    add_content(&ctx, id, &item, None, None).unwrap();

    // How fuse-overlayfs and OCI layering write a deletion: an empty `.wh.<name>` file beside
    // the deleted path. (Kernel overlayfs writes a char device 0:0 instead; that is covered by
    // the Linux view test, which runs a real overlay.)
    let writable = instance_writable_dir(&ctx, id);
    write_file(&writable.join(".wh.mod_file.txt"), b"");
    write_file(&writable.join("Scripts/.wh.a.pex"), b"");

    for mode in [DeployMode::Links, DeployMode::Copies] {
        let p = plan(&ctx, id, &def, mode).unwrap();
        assert!(find(&p, "mod_file.txt").is_none(), "{mode}");
        assert!(find(&p, "Scripts/a.pex").is_none(), "{mode}");
        // A different file in the same folder stays.
        assert!(find(&p, "Scripts/b.pex").is_some(), "{mode}");
        assert!(find(&p, "base_file.txt").is_some(), "{mode}");
        assert!(
            !p.files
                .iter()
                .any(|f| f.path.as_str().to_ascii_lowercase().contains(".wh.")),
            "{mode}: a whiteout marker was deployed as a game file"
        );
    }

    // The game recreated the path: the writable file wins over the marker in modes that place it.
    write_file(&writable.join("mod_file.txt"), b"recreated");
    let links = plan(&ctx, id, &def, DeployMode::Links).unwrap();
    assert!(matches!(
        find(&links, "mod_file.txt").unwrap().source,
        FileSource::Writable { .. }
    ));
}

#[test]
fn changing_the_mode_rebuilds_and_the_virtual_farm_survives_writes() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "Switching");
    let id = &inst.instance_id;

    let item = add_content_folder(&ctx, "Mod", &[("mod_file.txt", b"mod")]);
    add_content(&ctx, id, &item, None, None).unwrap();

    assert!(matches!(
        deploy(&ctx, id, &def, DeployMode::Links).unwrap(),
        DeployOutcome::Built { .. }
    ));
    assert!(matches!(
        deploy(&ctx, id, &def, DeployMode::Virtual).unwrap(),
        DeployOutcome::Built { .. }
    ));
    assert_eq!(
        deploy(&ctx, id, &def, DeployMode::Virtual).unwrap(),
        DeployOutcome::UpToDate {
            note: None,
            plugins: None,
        }
    );

    // The VFS shows the writable layer on top: the game writing there, and a marker for a
    // deletion, change nothing about the farm already built (no rebuild when switching back
    // to an instance whose layers did not change).
    let game_dir = deployment_dir(&ctx, id).unwrap().unwrap();
    let writable = instance_writable_dir(&ctx, id);
    write_file(&writable.join("saves/quick.dat"), b"save");
    assert!(!game_dir.join("saves/quick.dat").exists());
    assert_eq!(
        deploy(&ctx, id, &def, DeployMode::Virtual).unwrap(),
        DeployOutcome::UpToDate {
            note: None,
            plugins: None,
        }
    );

    // A declared write is the instance's own copy, not a link to the base: a DLL the game loads
    // at start writes before the VFS's hooks exist (Engine Fixes' d3dx9_42.dll and its log).
    let base_id = match &inst.base {
        BaseReference::Pinned { id, .. } => id.clone(),
        _ => panic!("expected pinned base"),
    };
    let base_manifest: agora_core::game_base::BaseManifest = serde_json::from_str(
        &std::fs::read_to_string(ctx.paths.base_manifest_path(&base_id)).unwrap(),
    )
    .unwrap();
    let base_copy = base_manifest.location.join("writeable_base.txt");
    assert_ne!(
        get_file_identity(&base_copy).unwrap(),
        get_file_identity(&game_dir.join("writeable_base.txt")).unwrap(),
        "under the VFS a declared write is still copied"
    );
    // That early write changes the instance's copy: the base is untouched and switching back
    // to the instance is still no rebuild.
    let base_before = std::fs::read(&base_copy).unwrap();
    std::fs::write(
        game_dir.join("writeable_base.txt"),
        b"written before the hooks existed",
    )
    .unwrap();
    assert_eq!(std::fs::read(&base_copy).unwrap(), base_before);
    assert_eq!(
        deploy(&ctx, id, &def, DeployMode::Virtual).unwrap(),
        DeployOutcome::UpToDate {
            note: None,
            plugins: None,
        }
    );

    // Switching mode rebuilds, and the link farm now holds the writable layer.
    let outcome = deploy(&ctx, id, &def, DeployMode::Links).unwrap();
    assert!(matches!(outcome, DeployOutcome::Built { .. }));
    let game_dir = deployment_dir(&ctx, id).unwrap().unwrap();
    assert_eq!(
        std::fs::read(game_dir.join("saves/quick.dat")).unwrap(),
        b"save"
    );
    assert!(matches!(
        deploy(&ctx, id, &def, DeployMode::Copies).unwrap(),
        DeployOutcome::Built { .. }
    ));
}

// -- choosing the rung, with the DLL lookup and the launcher replaced --------

struct FakeLauncher {
    dll: Result<std::path::PathBuf, String>,
    /// When set, a launch under the VFS fails with this reason.
    vfs_error: Option<String>,
    /// `(deployment, runs under the VFS)` of every launch attempted.
    attempts: std::cell::RefCell<Vec<(Option<DeployMode>, bool)>>,
}

impl FakeLauncher {
    fn new(dll: Result<std::path::PathBuf, String>, vfs_error: Option<&str>) -> Self {
        Self {
            dll,
            vfs_error: vfs_error.map(str::to_string),
            attempts: Default::default(),
        }
    }

    fn attempts(&self) -> Vec<(Option<DeployMode>, bool)> {
        self.attempts.borrow().clone()
    }
}

impl agora_core::game_launch::Launcher for FakeLauncher {
    fn locate_vfs_dll(&self) -> Result<std::path::PathBuf, String> {
        self.dll.clone()
    }

    fn launch(
        &self,
        prepared: &agora_core::game_launch::PreparedLaunch,
    ) -> Result<agora_core::game_launch::LaunchedGame, agora_core::game_launch::LaunchError> {
        self.attempts
            .borrow_mut()
            .push((prepared.deployment, prepared.vfs.is_some()));
        if prepared.vfs.is_some() {
            if let Some(reason) = &self.vfs_error {
                return Err(agora_core::game_launch::LaunchError::VfsUnavailable {
                    reason: reason.clone(),
                });
            }
        }
        // Nothing real runs: a process that has already finished stands in for the game.
        let mut command = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/c", "exit"]);
            c
        } else {
            std::process::Command::new("true")
        };
        let child = command
            .spawn()
            .map_err(agora_core::game_launch::LaunchError::Io)?;
        let pid = child.id();
        Ok(agora_core::game_launch::LaunchedGame {
            child,
            identity: agora_core::process_identity::ProcessIdentity {
                pid,
                start_time: 1,
                expected_exe: None,
                job: None,
            },
            program: prepared.resolved.program.clone(),
            output: None,
            own_group: None,
        })
    }
}

fn rung_fixture(name: &str, def: &GameDefinition) -> (TempDir, CoreContext, GameInstanceRecord) {
    let tmp = TempDir::new().unwrap();
    let ctx = create_test_context(&tmp, def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, def, name);
    let item = add_content_folder(&ctx, "Mod", &[("mod_file.txt", b"mod")]);
    add_content(&ctx, &inst.instance_id, &item, None, None).unwrap();
    (tmp, ctx, inst)
}

/// A launch that asks (the default) when the virtual file system cannot start.
fn launch_with_fake(
    ctx: &CoreContext,
    id: &str,
    def: &GameDefinition,
    deployment: Option<DeployMode>,
    launcher: &FakeLauncher,
) -> Result<agora_core::game_instance::LaunchedInstance, InstanceError> {
    launch_with_fake_policy(ctx, id, def, deployment, VfsFailure::Ask, launcher)
}

fn launch_with_fake_policy(
    ctx: &CoreContext,
    id: &str,
    def: &GameDefinition,
    deployment: Option<DeployMode>,
    on_vfs_failure: VfsFailure,
    launcher: &FakeLauncher,
) -> Result<agora_core::game_instance::LaunchedInstance, InstanceError> {
    agora_core::game_instance::launch_with(
        ctx,
        id,
        def,
        agora_core::game_instance::LaunchOptions {
            launch_anyway: false,
            plain: false,
            deployment,
            on_vfs_failure,
            before_launch: Default::default(),
            redirects: Default::default(),
        },
        &DiscoveryReport::default,
        launcher,
    )
}

/// Wait for the fake game, then close the session ledger row the launch opened. The fake child
/// is gone, but the ledger's owner is this test process; leaving the row open makes the shared
/// activity answer call the instance running and refuses the next guarded change.
fn finish_fake_session(
    ctx: &CoreContext,
    launched: &mut agora_core::game_instance::LaunchedInstance,
) -> std::process::ExitStatus {
    let status = launched.launched.child.wait().unwrap();
    if let Some(session_id) = launched.session_id.as_deref() {
        if let Ok(conn) = agora_core::db::local_state_connection(&ctx.paths.local_state_db()) {
            let done = agora_core::session_ledger::SessionFinish {
                ended_at: chrono::Utc::now().to_rfc3339(),
                duration_ms: 0,
                exit: agora_core::session_ledger::ExitObservation::unavailable("test launch"),
                game_runtime_ms: Some(0),
                normal_exit_codes: vec![0],
                artifact: None,
                froze: false,
            };
            let _ = agora_core::session_ledger::finish(&conn, session_id, &done);
        }
    }
    status
}

fn close_fake_session(
    ctx: &CoreContext,
    launched: &mut agora_core::game_instance::LaunchedInstance,
) {
    let _ = finish_fake_session(ctx, launched);
}

/// A launcher whose spawn fails, after making the player's file read-only so the restore that
/// follows also fails. Nothing real runs.
struct FailSpawn {
    real: PathBuf,
}

impl agora_core::game_launch::Launcher for FailSpawn {
    fn locate_vfs_dll(&self) -> Result<PathBuf, String> {
        Err("no virtual file system in this test".into())
    }

    fn launch(
        &self,
        _prepared: &agora_core::game_launch::PreparedLaunch,
    ) -> Result<agora_core::game_launch::LaunchedGame, agora_core::game_launch::LaunchError> {
        let mut perms = std::fs::metadata(&self.real).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&self.real, perms).unwrap();
        Err(agora_core::game_launch::LaunchError::ProgramMissing {
            path: self.real.clone(),
        })
    }
}

fn recorded_mode(ctx: &CoreContext, id: &str) -> DeployMode {
    let game_dir = deployment_dir(ctx, id).unwrap().unwrap();
    let record: agora_core::game_deploy::DeploymentRecord = serde_json::from_str(
        &std::fs::read_to_string(game_dir.parent().unwrap().join("deployment.json")).unwrap(),
    )
    .unwrap();
    record.mode
}

#[test]
fn a_failed_spawn_whose_restore_also_fails_is_reported_and_keeps_the_journal() {
    let _user_data = USER_DATA.lock().unwrap_or_else(|e| e.into_inner());
    let user_root = TempDir::new().unwrap();
    std::env::set_var("AGORA_TEST_USER_DATA_ROOT", user_root.path());
    let real = user_root
        .path()
        .join("local")
        .join("TestGame")
        .join("config.txt");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, b"the player's original").unwrap();

    let mut def = make_test_definition();
    def.user_files = vec![UserFileMapping {
        source: GamePath::UserData {
            location: UserDataLocation::LocalAppData,
            path: RelPath::new("TestGame/config.txt").unwrap(),
        },
        instance_path: RelPath::new("user/config.txt").unwrap(),
        strategy: UserFileStrategy::JournaledSwap,
        stores: vec![StoreId::new("steam").unwrap()],
    }];
    let (tmp, ctx, inst) = rung_fixture("SpawnFails", &def);
    let instance_copy = ctx
        .paths
        .instance_dir(&inst.instance_id)
        .unwrap()
        .join("user")
        .join("config.txt");
    std::fs::create_dir_all(instance_copy.parent().unwrap()).unwrap();
    std::fs::write(&instance_copy, b"the instance's copy").unwrap();

    let launcher = FailSpawn { real: real.clone() };
    let error = agora_core::game_instance::launch_with(
        &ctx,
        &inst.instance_id,
        &def,
        agora_core::game_instance::LaunchOptions {
            launch_anyway: true,
            plain: false,
            deployment: Some(DeployMode::Links),
            on_vfs_failure: VfsFailure::FallBack,
            before_launch: Default::default(),
            redirects: Default::default(),
        },
        &DiscoveryReport::default,
        &launcher,
    )
    .err()
    .expect("the spawn fails");

    let text = error.to_string();
    assert!(
        text.contains("putting the player's files back also failed"),
        "the failed restore was swallowed: {text}"
    );
    assert!(
        ctx.paths
            .user_files_journal_path(def.id.as_str(), "steam")
            .exists(),
        "the journal was removed, so a later restore cannot finish the job"
    );
    assert_eq!(
        std::fs::read(&real).unwrap(),
        b"the instance's copy",
        "the player's file was not left as the session left it"
    );

    let mut perms = std::fs::metadata(&real).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&real, perms).unwrap();
    std::env::remove_var("AGORA_TEST_USER_DATA_ROOT");
    drop(tmp);
    drop(user_root);
}

/// A launcher that starts the game and then reports that its identity could not be captured, as
/// `game_launch::spawn` does when `process_identity::capture` fails after the spawn.
#[cfg(windows)]
struct UnverifiedSpawn {
    started: std::sync::Mutex<Option<std::process::Child>>,
}

#[cfg(windows)]
impl agora_core::game_launch::Launcher for UnverifiedSpawn {
    fn locate_vfs_dll(&self) -> Result<PathBuf, String> {
        Err("no VFS in this test".into())
    }

    fn launch(
        &self,
        _prepared: &agora_core::game_launch::PreparedLaunch,
    ) -> Result<agora_core::game_launch::LaunchedGame, agora_core::game_launch::LaunchError> {
        let child = std::process::Command::new(r"C:\Windows\System32\PING.EXE")
            .args(["-n", "3", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        *self.started.lock().unwrap() = Some(child);
        Err(agora_core::game_launch::LaunchError::ProcessCapture(
            "the process table did not list the new process".into(),
        ))
    }
}

/// H3b: the game was started, but its process could not be recorded. It may be running on the
/// player's swapped files, so they are not put back: the journal stays, in its spawning state, and
/// the error says the game may still be running.
#[cfg(windows)]
#[test]
fn a_started_game_whose_identity_cannot_be_captured_keeps_the_user_files_session() {
    let _user_data = USER_DATA.lock().unwrap_or_else(|e| e.into_inner());
    let user_root = TempDir::new().unwrap();
    std::env::set_var("AGORA_TEST_USER_DATA_ROOT", user_root.path());
    let real = user_root
        .path()
        .join("local")
        .join("TestGame")
        .join("config.txt");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, b"the player's original").unwrap();

    let mut def = make_test_definition();
    def.user_files = vec![UserFileMapping {
        source: GamePath::UserData {
            location: UserDataLocation::LocalAppData,
            path: RelPath::new("TestGame/config.txt").unwrap(),
        },
        instance_path: RelPath::new("user/config.txt").unwrap(),
        strategy: UserFileStrategy::JournaledSwap,
        stores: vec![StoreId::new("steam").unwrap()],
    }];
    let (tmp, ctx, inst) = rung_fixture("Unverified", &def);
    let instance_copy = ctx
        .paths
        .instance_dir(&inst.instance_id)
        .unwrap()
        .join("user")
        .join("config.txt");
    std::fs::create_dir_all(instance_copy.parent().unwrap()).unwrap();
    std::fs::write(&instance_copy, b"the instance's copy").unwrap();

    let launcher = UnverifiedSpawn {
        started: std::sync::Mutex::new(None),
    };
    let result = agora_core::game_instance::launch_with(
        &ctx,
        &inst.instance_id,
        &def,
        agora_core::game_instance::LaunchOptions {
            launch_anyway: true,
            plain: false,
            deployment: Some(DeployMode::Links),
            on_vfs_failure: VfsFailure::FallBack,
            before_launch: Default::default(),
            redirects: Default::default(),
        },
        &DiscoveryReport::default,
        &launcher,
    );
    let journal_path = ctx.paths.user_files_journal_path(def.id.as_str(), "steam");
    let journal = std::fs::read_to_string(&journal_path);
    let player_file = std::fs::read(&real).unwrap();
    if let Some(mut child) = launcher.started.lock().unwrap().take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    std::env::remove_var("AGORA_TEST_USER_DATA_ROOT");

    let error = result
        .err()
        .expect("the launch reports the unverified spawn");
    assert!(
        error.to_string().contains("may still be running"),
        "the error says the game may be running: {error}"
    );
    assert_eq!(
        player_file, b"the instance's copy",
        "the player's file was put back under a game that may be running"
    );
    let text = journal.expect("the journal is kept");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["spawning"], true, "{text}");
    drop(tmp);
    drop(user_root);
}

#[test]
fn a_vfs_game_runs_under_the_vfs_by_default() {
    let def = make_test_definition();
    let (_tmp, ctx, inst) = rung_fixture("VfsDefault", &def);
    let launcher = FakeLauncher::new(Ok("C:/Agora/agora_vfs.dll".into()), None);

    let mut launched = launch_with_fake(&ctx, &inst.instance_id, &def, None, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);

    assert_eq!(launcher.attempts(), vec![(Some(DeployMode::Virtual), true)]);
    assert!(launched.prepared.notice.is_none());
    assert!(!launched.prepared.deployment_chosen);
    assert_eq!(recorded_mode(&ctx, &inst.instance_id), DeployMode::Virtual);

    // The VFS is mounted over the farm, with the instance's writable folder as its upper layer.
    let vfs = launched.prepared.vfs.expect("a vfs launch");
    let game_dir = deployment_dir(&ctx, &inst.instance_id).unwrap().unwrap();
    let instance_dir = ctx.paths.instance_dir(&inst.instance_id).unwrap();
    assert_eq!(vfs.mount, game_dir);
    assert_eq!(vfs.lowers, vec![game_dir]);
    assert_eq!(vfs.upper, instance_dir.join("writable"));
    assert_eq!(
        vfs.config_path,
        instance_dir.join("vfs").join("config.json")
    );
    assert_eq!(vfs.log, instance_dir.join("logs").join("vfs.log"));
}

/// The virtual file system cannot start, and the launch asks: the error names the reason and the
/// next rung, nothing is launched, and a second launch behaves the same.
#[test]
fn asking_reports_a_missing_dll_with_the_next_rung_and_launches_nothing() {
    let def = make_test_definition();
    let (_tmp, ctx, inst) = rung_fixture("NoDllAsk", &def);
    let id = &inst.instance_id;
    let launcher = FakeLauncher::new(Err("agora_vfs.dll was not found at 'X'".into()), None);

    // The rung is nobody's choice, then the instance's, then one launch's: the same answer.
    for round in 0..3 {
        match round {
            1 => agora_core::game_deploy::set_deployment(&ctx, id, Some(DeployMode::Virtual))
                .unwrap(),
            2 => agora_core::game_deploy::set_deployment(&ctx, id, None).unwrap(),
            _ => {}
        }
        let chosen = (round == 2).then_some(DeployMode::Virtual);
        for _ in 0..2 {
            let err = launch_with_fake(&ctx, id, &def, chosen, &launcher)
                .err()
                .expect("asking must not step down");
            match &err {
                InstanceError::VfsUnavailable {
                    instance_id,
                    reason,
                    next,
                } => {
                    assert_eq!(instance_id, id);
                    assert!(reason.contains("not found at 'X'"), "{reason}");
                    assert_eq!(*next, Some(DeployMode::Links));
                }
                other => panic!("expected VfsUnavailable, got {other:?}"),
            }
            let text = err.to_string();
            assert!(
                text.contains("virtual file system could not start") && text.contains("'X'"),
                "{text}"
            );
        }
    }
    assert!(launcher.attempts().is_empty());
    assert!(deployment_dir(&ctx, id).unwrap().is_none());
}

#[test]
fn falling_back_steps_down_from_a_missing_dll_and_says_why() {
    let def = make_test_definition();
    let (_tmp, ctx, inst) = rung_fixture("NoDllFallBack", &def);
    let id = &inst.instance_id;
    let launcher = FakeLauncher::new(Err("agora_vfs.dll was not found at 'X'".into()), None);

    let mut launched =
        launch_with_fake_policy(&ctx, id, &def, None, VfsFailure::FallBack, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);

    assert_eq!(launcher.attempts(), vec![(Some(DeployMode::Links), false)]);
    assert!(launched.prepared.vfs.is_none());
    assert!(!launched.prepared.deployment_chosen);
    assert_eq!(
        launched.prepared.notice.as_deref(),
        Some(
            "the virtual file system could not start: agora_vfs.dll was not found at 'X'; \
             running from linked files instead"
        )
    );
    assert_eq!(recorded_mode(&ctx, id), DeployMode::Links);

    // A chosen rung steps down too: naming the policy is the choice.
    agora_core::game_deploy::set_deployment(&ctx, id, Some(DeployMode::Virtual)).unwrap();
    let mut launched =
        launch_with_fake_policy(&ctx, id, &def, None, VfsFailure::FallBack, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Links));
    assert!(launched.prepared.deployment_chosen);
    assert!(launched.prepared.notice.is_some());
}

#[test]
fn asking_reports_a_dll_that_cannot_start_and_nothing_stays_running() {
    let def = make_test_definition();
    let (_tmp, ctx, inst) = rung_fixture("VfsRefusedAsk", &def);
    let id = &inst.instance_id;
    let launcher = FakeLauncher::new(
        Ok("C:/Agora/agora_vfs.dll".into()),
        Some("the game process could not load agora_vfs.dll"),
    );

    // Unchosen, then chosen for the instance, then for one launch: the same error each time, and
    // links are never tried.
    for round in 0..3 {
        let chosen = match round {
            1 => {
                agora_core::game_deploy::set_deployment(&ctx, id, Some(DeployMode::Virtual))
                    .unwrap();
                None
            }
            2 => {
                set_instance_auto(&ctx, id);
                Some(DeployMode::Virtual)
            }
            _ => None,
        };
        let err = launch_with_fake(&ctx, id, &def, chosen, &launcher)
            .err()
            .expect("asking must not step down");
        match &err {
            InstanceError::VfsUnavailable { reason, next, .. } => {
                assert!(reason.contains("could not load agora_vfs.dll"), "{reason}");
                assert_eq!(*next, Some(DeployMode::Links));
            }
            other => panic!("expected VfsUnavailable, got {other:?}"),
        }
    }
    // Each round tried the VFS once and nothing else.
    assert_eq!(
        launcher.attempts(),
        vec![(Some(DeployMode::Virtual), true); 3]
    );

    // Answering yes is a second launch from the next rung, which runs.
    let working = FakeLauncher::new(Ok("C:/Agora/agora_vfs.dll".into()), None);
    let mut launched = launch_with_fake(&ctx, id, &def, Some(DeployMode::Links), &working).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(working.attempts(), vec![(Some(DeployMode::Links), false)]);
    assert_eq!(recorded_mode(&ctx, id), DeployMode::Links);
}

#[test]
fn falling_back_steps_down_from_a_dll_that_cannot_start_and_says_why() {
    let def = make_test_definition();
    let (_tmp, ctx, inst) = rung_fixture("VfsRefusedFallBack", &def);
    let id = &inst.instance_id;
    let launcher = FakeLauncher::new(
        Ok("C:/Agora/agora_vfs.dll".into()),
        Some("the game process could not load agora_vfs.dll"),
    );

    let mut launched =
        launch_with_fake_policy(&ctx, id, &def, None, VfsFailure::FallBack, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);

    // Tried the VFS first, then started again from links.
    assert_eq!(
        launcher.attempts(),
        vec![
            (Some(DeployMode::Virtual), true),
            (Some(DeployMode::Links), false)
        ]
    );
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Links));
    assert!(launched.prepared.vfs.is_none());
    let notice = launched.prepared.notice.unwrap();
    assert!(
        notice.starts_with("the virtual file system could not start: "),
        "{notice}"
    );
    assert!(notice.contains("could not load agora_vfs.dll"), "{notice}");
    assert!(
        notice.ends_with("running from linked files instead"),
        "{notice}"
    );
    // The farm was rebuilt for the rung that ran.
    assert_eq!(recorded_mode(&ctx, id), DeployMode::Links);

    // A chosen rung steps down the same way when the user said yes in advance.
    agora_core::game_deploy::set_deployment(&ctx, id, Some(DeployMode::Virtual)).unwrap();
    let mut launched =
        launch_with_fake_policy(&ctx, id, &def, None, VfsFailure::FallBack, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Links));
    assert!(launched.prepared.notice.is_some());
}

#[test]
fn the_next_rung_down_the_ladder() {
    assert_eq!(DeployMode::Virtual.next_fallback(), Some(DeployMode::Links));
    assert_eq!(DeployMode::Links.next_fallback(), Some(DeployMode::Copies));
    assert_eq!(DeployMode::Copies.next_fallback(), None);
}

fn set_instance_auto(ctx: &CoreContext, id: &str) {
    agora_core::game_deploy::set_deployment(ctx, id, None).unwrap();
}

#[test]
fn a_chosen_rung_is_used_and_auto_clears_the_choice() {
    let def = make_test_definition();
    let (_tmp, ctx, inst) = rung_fixture("ChosenRungs", &def);
    let id = &inst.instance_id;
    let launcher = FakeLauncher::new(Ok("C:/Agora/agora_vfs.dll".into()), None);

    // `--deployment copies` for one launch.
    let mut launched =
        launch_with_fake(&ctx, id, &def, Some(DeployMode::Copies), &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Copies));
    assert!(launched.prepared.deployment_chosen);
    assert!(launched.prepared.vfs.is_none());
    assert_eq!(recorded_mode(&ctx, id), DeployMode::Copies);
    assert_eq!(
        get_manifest(&ctx, id).unwrap().deployment,
        None,
        "one launch only"
    );

    // `set-deployment links` sticks, even though the VFS is available.
    agora_core::game_deploy::set_deployment(&ctx, id, Some(DeployMode::Links)).unwrap();
    let mut launched = launch_with_fake(&ctx, id, &def, None, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Links));
    assert!(launched.prepared.deployment_chosen);
    assert_eq!(recorded_mode(&ctx, id), DeployMode::Links);

    // A launch override beats the instance's choice.
    let mut launched =
        launch_with_fake(&ctx, id, &def, Some(DeployMode::Virtual), &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Virtual));
    assert!(launched.prepared.vfs.is_some());

    // `auto` clears the choice: the default applies again, and is not "chosen".
    agora_core::game_deploy::set_deployment(&ctx, id, None).unwrap();
    assert_eq!(get_manifest(&ctx, id).unwrap().deployment, None);
    let text = std::fs::read_to_string(ctx.paths.instance_manifest(id).unwrap()).unwrap();
    assert!(
        !text.contains("deployment"),
        "an unset choice is not written: {text}"
    );
    let mut launched = launch_with_fake(&ctx, id, &def, None, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Virtual));
    assert!(!launched.prepared.deployment_chosen);

    // An instance that does not exist cannot be given a choice.
    assert!(matches!(
        agora_core::game_deploy::set_deployment(&ctx, "no-such-instance", Some(DeployMode::Links)),
        Err(DeployError::InstanceNotFound(_))
    ));
}

#[test]
fn a_redirect_game_defaults_to_virtual_and_asks_or_falls_back_to_links_when_dll_missing() {
    let mut def = make_test_definition();
    def.deployment = DeploymentStrategy::Redirect;
    let (tmp, ctx, inst) = rung_fixture("RedirectGame", &def);

    // Found DLL: deploys and launches as Virtual
    let launcher = FakeLauncher::new(Ok("C:/Agora/agora_vfs.dll".into()), None);
    let mut launched = launch_with_fake(&ctx, &inst.instance_id, &def, None, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(launcher.attempts(), vec![(Some(DeployMode::Virtual), true)]);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Virtual));
    assert!(launched.prepared.notice.is_none());

    // Missing DLL: asking reports it, falling back steps down to Links with a notice
    let launcher = FakeLauncher::new(Err("no dll".into()), None);
    assert!(matches!(
        launch_with_fake(&ctx, &inst.instance_id, &def, None, &launcher),
        Err(InstanceError::VfsUnavailable {
            next: Some(DeployMode::Links),
            ..
        })
    ));
    assert!(launcher.attempts().is_empty());
    let mut launched = launch_with_fake_policy(
        &ctx,
        &inst.instance_id,
        &def,
        None,
        VfsFailure::FallBack,
        &launcher,
    )
    .unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(launcher.attempts(), vec![(Some(DeployMode::Links), false)]);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Links));
    assert!(
        launched.prepared.notice.is_some(),
        "notice when stepped down from virtual to links"
    );

    // Unpinned instance is unchanged
    let install_dir = tmp.path().join("install");
    let unpinned_install = make_test_install(&install_dir, false, true);
    let unpinned_inst = create(
        &ctx,
        &unpinned_install,
        &def,
        "UnpinnedRedirect",
        None,
        BaseMode::Linked,
        &|_| {},
    )
    .unwrap();
    let unpinned_report = DiscoveryReport {
        installs: vec![unpinned_install.discovered.clone()],
        ..Default::default()
    };
    let unpinned_prep =
        prepare_launch_with_discovery(&ctx, &unpinned_inst.instance_id, &def, false, &|| {
            unpinned_report.clone()
        })
        .unwrap();
    assert!(unpinned_prep.deploy_outcome.is_none());
    assert_eq!(unpinned_prep.deployment, None);
}

fn bare_fixture(name: &str, def: &GameDefinition) -> (TempDir, CoreContext, GameInstanceRecord) {
    let tmp = TempDir::new().unwrap();
    let ctx = create_test_context(&tmp, def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, def, name);
    (tmp, ctx, inst)
}

#[test]
fn a_vfs_game_with_no_content_still_runs_under_the_vfs_and_asks_the_same_way() {
    let def = make_test_definition();
    let (_tmp, ctx, inst) = bare_fixture("BareVfs", &def);
    let id = &inst.instance_id;

    // On a linked base only the VFS keeps the game's writes out of the store install.
    let launcher = FakeLauncher::new(Ok("C:/Agora/agora_vfs.dll".into()), None);
    let mut launched = launch_with_fake(&ctx, id, &def, None, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert!(launched.prepared.deploy_outcome.is_some());
    assert!(launched.prepared.vfs.is_some());
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Virtual));

    // Without the DLL it asks; told to fall back, it runs from a farm of links and says so.
    let launcher = FakeLauncher::new(Err("agora_vfs.dll was not found".into()), None);
    assert!(matches!(
        launch_with_fake(&ctx, id, &def, None, &launcher),
        Err(InstanceError::VfsUnavailable { .. })
    ));
    let mut launched =
        launch_with_fake_policy(&ctx, id, &def, None, VfsFailure::FallBack, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Links));
    assert!(launched.prepared.notice.is_some());

    // `deploy` builds what a launch would run: the instance's choice, else the default,
    // stepping down only when the DLL is missing.
    use agora_core::game_instance::deploy_mode_for;
    let present = FakeLauncher::new(Ok("C:/Agora/agora_vfs.dll".into()), None);
    let missing = FakeLauncher::new(Err("gone".into()), None);
    assert_eq!(
        deploy_mode_for(&ctx, id, &def, None, &present).unwrap(),
        DeployMode::Virtual
    );
    assert_eq!(
        deploy_mode_for(&ctx, id, &def, None, &missing).unwrap(),
        DeployMode::Links
    );
    assert_eq!(
        deploy_mode_for(&ctx, id, &def, Some(DeployMode::Copies), &present).unwrap(),
        DeployMode::Copies
    );
    agora_core::game_deploy::set_deployment(&ctx, id, Some(DeployMode::Virtual)).unwrap();
    assert_eq!(
        deploy_mode_for(&ctx, id, &def, None, &missing).unwrap(),
        DeployMode::Virtual,
        "a chosen rung is returned as chosen, whatever the machine has"
    );
}

#[test]
fn a_redirect_game_with_no_content_runs_under_the_vfs_and_asks_the_same_way() {
    let mut def = make_test_definition();
    def.deployment = DeploymentStrategy::Redirect;
    let (_tmp, ctx, inst) = bare_fixture("BareRedirect", &def);
    let id = &inst.instance_id;
    let launcher = FakeLauncher::new(Ok("C:/Agora/agora_vfs.dll".into()), None);

    let mut launched = launch_with_fake(&ctx, id, &def, None, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert!(launched.prepared.deploy_outcome.is_some());
    assert!(launched.prepared.vfs.is_some());
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Virtual));

    // Without the DLL it asks; told to fall back, it steps down to links and says so
    let launcher = FakeLauncher::new(Err("agora_vfs.dll was not found".into()), None);
    assert!(matches!(
        launch_with_fake(&ctx, id, &def, None, &launcher),
        Err(InstanceError::VfsUnavailable { .. })
    ));
    let mut launched =
        launch_with_fake_policy(&ctx, id, &def, None, VfsFailure::FallBack, &launcher).unwrap();
    close_fake_session(&ctx, &mut launched);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Links));
    assert!(launched.prepared.notice.is_some());
}

// -- real injection ----------------------------------------------------------

/// Finds the DLL the way the tests are documented to be run: `AGORA_VFS_DLL`.
#[cfg(windows)]
struct RealDllLauncher(std::path::PathBuf);

#[cfg(windows)]
impl agora_core::game_launch::Launcher for RealDllLauncher {
    fn locate_vfs_dll(&self) -> Result<std::path::PathBuf, String> {
        Ok(self.0.clone())
    }

    fn launch(
        &self,
        prepared: &agora_core::game_launch::PreparedLaunch,
    ) -> Result<agora_core::game_launch::LaunchedGame, agora_core::game_launch::LaunchError> {
        agora_core::game_launch::launch(prepared)
    }
}

#[cfg(windows)]
fn built_dll() -> std::path::PathBuf {
    let dll = std::env::var_os("AGORA_VFS_DLL")
        .map(std::path::PathBuf::from)
        .expect("set AGORA_VFS_DLL to target/debug/agora_vfs.dll (cargo build -p agora-vfs)");
    assert!(dll.is_file(), "{} does not exist", dll.display());
    dll
}

/// A game whose executable is a copy of cmd.exe, running `cmd_args` in its game folder.
#[cfg(windows)]
fn cmd_game(cmd_args: &[&str]) -> GameDefinition {
    let mut def = make_test_definition();
    let launch = def.launch.as_mut().unwrap();
    launch.arguments = cmd_args
        .iter()
        .map(|a| LaunchValue::Literal {
            value: a.to_string(),
        })
        .collect();
    def
}

#[cfg(windows)]
fn cmd_fixture(def: &GameDefinition) -> (TempDir, CoreContext, GameInstanceRecord, String) {
    fixture_with_program(def, Path::new(r"C:\Windows\System32\cmd.exe"))
}

/// The same fixture with this workspace's file-operation helper as the "game".
#[cfg(windows)]
fn tool_fixture(def: &GameDefinition) -> (TempDir, CoreContext, GameInstanceRecord, String) {
    fixture_with_program(def, Path::new(env!("CARGO_BIN_EXE_agora-tool-test-helper")))
}

#[cfg(windows)]
fn fixture_with_program(
    def: &GameDefinition,
    program: &Path,
) -> (TempDir, CoreContext, GameInstanceRecord, String) {
    let tmp = TempDir::new().unwrap();
    let ctx = create_test_context(&tmp, def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    std::fs::copy(program, install_dir.join("Game.exe")).unwrap();
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, def, "Injected");
    let item = add_content_folder(&ctx, "Mod", &[("Data/mod.txt", b"original")]);
    add_content(&ctx, &inst.instance_id, &item, None, None).unwrap();
    let sha = agora_core::content_store::get_item(&ctx, &item)
        .unwrap()
        .files[0]
        .sha256
        .clone();
    (tmp, ctx, inst, sha)
}

#[cfg(windows)]
#[test]
#[ignore = "injects agora_vfs.dll: cargo build -p agora-vfs, then set AGORA_VFS_DLL"]
fn real_injection_a_write_to_a_deployed_file_lands_in_the_writable_layer() {
    let def = cmd_game(&["--write", "Data/mod.txt", "--content", "changed"]);
    let (_tmp, ctx, inst, sha) = tool_fixture(&def);
    let id = &inst.instance_id;
    let launcher = RealDllLauncher(built_dll());

    let mut launched = launch_with_fake_real(&ctx, id, &def, &launcher, VfsFailure::Ask);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Virtual));
    assert!(
        launched.prepared.vfs.is_some(),
        "{:?}",
        launched.prepared.notice
    );
    assert!(
        launched.prepared.notice.is_none(),
        "{:?}",
        launched.prepared.notice
    );
    let status = finish_fake_session(&ctx, &mut launched);
    assert!(status.success(), "the game exited with {status}");

    let object = ctx.paths.content_object_path(&sha);
    assert_eq!(
        std::fs::read(&object).unwrap(),
        b"original",
        "content object changed"
    );
    let game_dir = deployment_dir(&ctx, id).unwrap().unwrap();
    assert_eq!(
        std::fs::read(game_dir.join("Data/mod.txt")).unwrap(),
        b"original",
        "the farm's link changed"
    );
    let written = std::fs::read_to_string(instance_writable_dir(&ctx, id).join("Data/mod.txt"))
        .expect("the write must land in the writable layer");
    assert_eq!(written.trim(), "changed");
    println!("writable layer holds {written:?}; content object still holds \"original\"");
    println!("vfs log:\n{}", read_vfs_log(&ctx, id));

    // Nothing needs harvesting: the plan now shows the game's file on top, and a rebuild for
    // the same mode is a no-op.
    assert_eq!(
        deploy(&ctx, id, &def, DeployMode::Virtual).unwrap(),
        DeployOutcome::UpToDate {
            note: None,
            plugins: None,
        }
    );
}

#[cfg(windows)]
#[test]
#[ignore = "injects agora_vfs.dll: cargo build -p agora-vfs, then set AGORA_VFS_DLL"]
fn real_injection_a_delete_of_a_deployed_file_leaves_a_whiteout() {
    let def = cmd_game(&["/c", "del", r"Data\mod.txt"]);
    let (_tmp, ctx, inst, sha) = cmd_fixture(&def);
    let id = &inst.instance_id;
    let launcher = RealDllLauncher(built_dll());

    let mut launched = launch_with_fake_real(&ctx, id, &def, &launcher, VfsFailure::Ask);
    assert!(
        launched.prepared.vfs.is_some(),
        "{:?}",
        launched.prepared.notice
    );
    let status = finish_fake_session(&ctx, &mut launched);
    assert!(status.success(), "cmd exited with {status}");

    let object = ctx.paths.content_object_path(&sha);
    assert_eq!(
        std::fs::read(&object).unwrap(),
        b"original",
        "content object changed"
    );
    let marker = instance_writable_dir(&ctx, id).join(".agvfs-wh/Data/mod.txt.wh");
    assert!(
        marker.is_file(),
        "no whiteout marker at {}",
        marker.display()
    );
    println!("whiteout marker present: {}", marker.display());
    println!("vfs log:\n{}", read_vfs_log(&ctx, id));

    // The next deployment leaves the deleted file out, in every mode.
    for mode in [DeployMode::Virtual, DeployMode::Links, DeployMode::Copies] {
        let p = plan(&ctx, id, &def, mode).unwrap();
        assert!(find(&p, "Data/mod.txt").is_none(), "{mode}");
    }
}

/// The fixture program and DLL of `crates/agora-vfs/fixtures/early-import`, which sit beside
/// `agora_vfs.dll` in the target folder: `cargo build -p agora-vfs -p agora-vfs-early-import`.
#[cfg(windows)]
fn early_import_fixture() -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = built_dll().parent().unwrap().to_path_buf();
    let exe = dir.join("agora-early-import-exe.exe");
    let dll = dir.join("agora_early_import.dll");
    for file in [&exe, &dll] {
        assert!(
            file.is_file(),
            "{} does not exist: run `cargo build -p agora-vfs -p agora-vfs-early-import`",
            file.display()
        );
    }
    (exe, dll)
}

/// A game whose executable statically imports a DLL whose `DllMain` rewrites `early_<program>.txt`
/// beside it, the way Engine Fixes' preloader rewrites its log, and which starts a child that
/// does the same (the way SKSE's loader starts the game). Both writes must reach the writable
/// layer: the DLL has to be loaded, and its hooks installed, before the program's own imports in
/// the game and in its child.
#[cfg(windows)]
#[test]
#[ignore = "injects agora_vfs.dll: cargo build -p agora-vfs -p agora-vfs-early-import, then set AGORA_VFS_DLL"]
fn real_injection_loads_the_vfs_before_the_games_own_imports() {
    let (exe, dll) = early_import_fixture();
    let def = cmd_game(&["spawn"]);
    let tmp = TempDir::new().unwrap();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    std::fs::copy(&exe, install_dir.join("Game.exe")).unwrap();
    std::fs::copy(&exe, install_dir.join("Child.exe")).unwrap();
    std::fs::copy(&dll, install_dir.join("agora_early_import.dll")).unwrap();
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "Early");
    let id = &inst.instance_id;
    // The files the DLL rewrites are a mod's: links into the content store.
    let item = add_content_folder(
        &ctx,
        "Mod",
        &[
            ("early_Game.txt", b"original"),
            ("early_Child.txt", b"original"),
        ],
    );
    add_content(&ctx, id, &item, None, None).unwrap();
    let objects: Vec<_> = agora_core::content_store::get_item(&ctx, &item)
        .unwrap()
        .files
        .iter()
        .map(|f| ctx.paths.content_object_path(&f.sha256))
        .collect();
    let launcher = RealDllLauncher(built_dll());

    let mut launched = launch_with_fake_real(&ctx, id, &def, &launcher, VfsFailure::Ask);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Virtual));
    assert!(
        launched.prepared.vfs.is_some() && launched.prepared.notice.is_none(),
        "{:?}",
        launched.prepared.notice
    );
    let status = finish_fake_session(&ctx, &mut launched);
    assert!(status.success(), "the fixture exited with {status}");

    let log = read_vfs_log(&ctx, id);
    println!("vfs log:\n{log}");
    for object in &objects {
        assert_eq!(
            std::fs::read(object).unwrap(),
            b"original",
            "a DllMain ran before the hooks and wrote through the link into the content store"
        );
    }
    let game_dir = deployment_dir(&ctx, id).unwrap().unwrap();
    for program in ["Game", "Child"] {
        let name = format!("early_{program}.txt");
        assert_eq!(
            std::fs::read(game_dir.join(&name)).unwrap(),
            b"original",
            "the farm's link {name} changed"
        );
        let written =
            std::fs::read(instance_writable_dir(&ctx, id).join(&name)).unwrap_or_else(|e| {
                panic!("{program}'s DllMain write must land in the writable layer: {e}")
            });
        assert_eq!(written, b"written by the fixture DllMain", "{program}");
        println!(
            "{program}'s DllMain write landed in the writable layer ({:?}); the content object still holds \"original\"",
            String::from_utf8_lossy(&written)
        );
    }
    assert!(
        log.contains("[agora] injected by import table"),
        "the game was not injected by its import table"
    );
    assert!(
        log.contains("injected child") && !log.contains("remote thread"),
        "the child was not injected by its import table"
    );
}

/// Import-table injection rewrites the suspended process's headers and import table; the DLL must
/// put them back when it loads (Detours' `DetourRestoreAfterWith`), because DRM such as SteamStub
/// reads them (real Skyrim hung at start-up without it). The fixture compares its own in-memory
/// headers with its file and exits non-zero if they differ.
#[cfg(windows)]
#[test]
#[ignore = "injects agora_vfs.dll: cargo build -p agora-vfs -p agora-vfs-early-import, then set AGORA_VFS_DLL"]
fn real_injection_leaves_the_games_headers_as_they_were_on_disk() {
    let (exe, dll) = early_import_fixture();
    let def = cmd_game(&["headers"]);
    let tmp = TempDir::new().unwrap();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    std::fs::copy(&exe, install_dir.join("Game.exe")).unwrap();
    std::fs::copy(&dll, install_dir.join("agora_early_import.dll")).unwrap();
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "Headers");
    let id = &inst.instance_id;
    let launcher = RealDllLauncher(built_dll());

    let mut launched = launch_with_fake_real(&ctx, id, &def, &launcher, VfsFailure::Ask);
    assert!(
        launched.prepared.vfs.is_some() && launched.prepared.notice.is_none(),
        "{:?}",
        launched.prepared.notice
    );
    let status = finish_fake_session(&ctx, &mut launched);
    let log = read_vfs_log(&ctx, id);
    println!(
        "vfs log:
{log}"
    );
    assert!(
        log.contains("[agora] injected by import table"),
        "the game was not injected by its import table"
    );
    assert!(
        status.success(),
        "the game's in-memory headers differ from its file ({status}): the DLL did not restore them"
    );
    println!("the game's headers matched its file under import-table injection");
}

/// A 32-bit game from the 64-bit DLL: refused up front with the reason, nothing left running,
/// and the executable untouched.
#[cfg(windows)]
#[test]
#[ignore = "starts and ends a suspended process: needs a 32-bit cmd.exe (SysWOW64) and AGORA_VFS_DLL"]
fn real_injection_a_32_bit_game_is_refused_cleanly() {
    let wow64_cmd = std::path::Path::new(r"C:\Windows\SysWOW64\cmd.exe");
    assert!(wow64_cmd.is_file(), "no 32-bit cmd.exe on this machine");
    // The 32-bit files are not there: the game is refused and the reason says where they were looked for.
    let missing_x86 = r"C:\agora-missing\x86\agora_vfs.dll";
    std::env::set_var("AGORA_VFS_DLL_X86", missing_x86);
    let def = cmd_game(&["/c", "exit", "0"]);
    let tmp = TempDir::new().unwrap();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    std::fs::copy(wow64_cmd, install_dir.join("Game.exe")).unwrap();
    let before = std::fs::read(install_dir.join("Game.exe")).unwrap();
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "Wow64");
    let id = &inst.instance_id;
    let launcher = RealDllLauncher(built_dll());

    let err = agora_core::game_instance::launch_with(
        &ctx,
        id,
        &def,
        agora_core::game_instance::LaunchOptions {
            launch_anyway: false,
            plain: false,
            deployment: Some(DeployMode::Virtual),
            on_vfs_failure: VfsFailure::Ask,
            before_launch: Default::default(),
            redirects: Default::default(),
        },
        &DiscoveryReport::default,
        &launcher,
    )
    .err()
    .expect("a chosen rung must fail");
    println!("chosen virtual, 32-bit game: {err}");
    assert!(
        matches!(err, InstanceError::VfsUnavailable { .. }),
        "{err:?}"
    );
    assert!(
        err.to_string().contains(&format!(
            "32-bit program and the 32-bit VFS files were not found: missing '{missing_x86}'"
        )),
        "{err}"
    );
    std::env::remove_var("AGORA_VFS_DLL_X86");
    let game_dir = deployment_dir(&ctx, id).unwrap().unwrap();
    for _ in 0..40 {
        if agora_core::game_launch::processes_running_from(&game_dir)
            .processes
            .is_empty()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        agora_core::game_launch::processes_running_from(&game_dir)
            .processes
            .is_empty(),
        "a suspended 32-bit game was left behind"
    );
    assert_eq!(
        std::fs::read(install_dir.join("Game.exe")).unwrap(),
        before,
        "the executable changed"
    );
}

#[cfg(windows)]
fn read_vfs_log(ctx: &CoreContext, id: &str) -> String {
    std::fs::read_to_string(ctx.paths.instance_dir(id).unwrap().join("logs/vfs.log"))
        .unwrap_or_else(|e| format!("(no log: {e})"))
}

#[cfg(windows)]
fn launch_with_fake_real(
    ctx: &CoreContext,
    id: &str,
    def: &GameDefinition,
    launcher: &RealDllLauncher,
    on_vfs_failure: VfsFailure,
) -> agora_core::game_instance::LaunchedInstance {
    agora_core::game_instance::launch_with(
        ctx,
        id,
        def,
        agora_core::game_instance::LaunchOptions {
            launch_anyway: false,
            plain: false,
            deployment: None,
            on_vfs_failure,
            before_launch: Default::default(),
            redirects: Default::default(),
        },
        &DiscoveryReport::default,
        launcher,
    )
    .expect("launch under the VFS")
}

/// A "DLL" that is not one: the injection is refused, the suspended game is ended, and nothing
/// of it keeps running.
#[cfg(windows)]
#[test]
#[ignore = "starts and ends a suspended process"]
fn real_injection_a_bad_dll_ends_the_suspended_game_and_steps_down_or_fails() {
    let def = cmd_game(&["/c", "exit", "0"]);
    let (tmp, ctx, inst, _sha) = cmd_fixture(&def);
    let id = &inst.instance_id;
    let bogus = tmp.path().join("agora_vfs.dll");
    std::fs::write(&bogus, b"this is not a dll").unwrap();
    let launcher = RealDllLauncher(bogus);

    // Asking, chosen or not: a failure naming the reason and the next rung, and no process left
    // behind.
    let err = agora_core::game_instance::launch_with(
        &ctx,
        id,
        &def,
        agora_core::game_instance::LaunchOptions {
            launch_anyway: false,
            plain: false,
            deployment: Some(DeployMode::Virtual),
            on_vfs_failure: VfsFailure::Ask,
            before_launch: Default::default(),
            redirects: Default::default(),
        },
        &DiscoveryReport::default,
        &launcher,
    )
    .err()
    .expect("a chosen rung must fail");
    println!("chosen virtual, bad dll: {err}");
    assert!(
        matches!(
            err,
            InstanceError::VfsUnavailable {
                next: Some(DeployMode::Links),
                ..
            }
        ),
        "{err:?}"
    );
    let game_dir = deployment_dir(&ctx, id).unwrap().unwrap();
    for _ in 0..40 {
        if agora_core::game_launch::processes_running_from(&game_dir)
            .processes
            .is_empty()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        agora_core::game_launch::processes_running_from(&game_dir)
            .processes
            .is_empty(),
        "a suspended game was left behind"
    );

    // Not chosen, asking: the same, and nothing runs.
    let err = agora_core::game_instance::launch_with(
        &ctx,
        id,
        &def,
        agora_core::game_instance::LaunchOptions::default(),
        &DiscoveryReport::default,
        &launcher,
    )
    .err()
    .expect("asking must not launch");
    assert!(
        matches!(
            err,
            InstanceError::VfsUnavailable {
                next: Some(DeployMode::Links),
                ..
            }
        ),
        "{err:?}"
    );

    // Falling back, announced: the game runs from links.
    let mut launched = launch_with_fake_real(&ctx, id, &def, &launcher, VfsFailure::FallBack);
    println!("default, bad dll: {:?}", launched.prepared.notice);
    assert_eq!(launched.prepared.deployment, Some(DeployMode::Links));
    assert!(launched
        .prepared
        .notice
        .as_deref()
        .unwrap()
        .starts_with("the virtual file system could not start: "));
    let status = finish_fake_session(&ctx, &mut launched);
    assert!(status.success());
}

#[test]
fn harvesting_a_recreated_file_clears_its_whiteout_marker() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "Recreated");
    let id = &inst.instance_id;

    // The VFS deleted a base file in an earlier session...
    let writable = instance_writable_dir(&ctx, id);
    write_file(&writable.join(".agvfs-wh/base_file.txt.wh"), b"");
    let item = add_content_folder(&ctx, "Mod", &[("mod_file.txt", b"mod")]);
    add_content(&ctx, id, &item, None, None).unwrap();
    deploy(&ctx, id, &def, DeployMode::Links).unwrap();
    let game_dir = deployment_dir(&ctx, id).unwrap().unwrap();
    assert!(!game_dir.join("base_file.txt").exists());

    // ...and a game running from the link farm makes the file again.
    std::fs::write(game_dir.join("base_file.txt"), b"made again").unwrap();
    let report = undeploy(&ctx, id).unwrap();
    assert!(report
        .copied_to_writable
        .iter()
        .any(|p| p.as_str() == "base_file.txt"));

    // A stale marker would hide the new file under the VFS.
    assert!(!writable.join(".agvfs-wh/base_file.txt.wh").exists());
    assert_eq!(
        std::fs::read(writable.join("base_file.txt")).unwrap(),
        b"made again"
    );
}

#[test]
fn copy_patterns_in_links_mode() {
    let mut def = make_test_definition();
    def.copy_patterns = vec!["**/*.dat".into()];
    let tmp = TempDir::new().unwrap();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "CopyPatternsInstance");
    let id = &inst.instance_id;

    // Small settings.ini (copy)
    let small_ini = b"[Settings]\nfoo = bar\n";
    // .esp plugin (link)
    let esp_data = b"ESP BINARY DATA";
    // 2 MiB json (stays link)
    let large_json = vec![b' '; 2 * 1024 * 1024];
    // custom .dat (copy)
    let dat_data = b"custom binary dat";
    // case-insensitive SETTINGS.INI (copy)
    let upper_ini = b"[UPPER]\nx=1\n";

    let item = add_content_folder(
        &ctx,
        "ModWithConfigs",
        &[
            ("Mod/settings.ini", small_ini),
            ("Mod/plugin.esp", esp_data),
            ("Mod/large.json", &large_json),
            ("Mod/data.dat", dat_data),
            ("Mod2/SETTINGS.INI", upper_ini),
        ],
    );
    add_content(&ctx, id, &item, None, None).unwrap();

    let p = plan(&ctx, id, &def, DeployMode::Links).unwrap();
    assert_eq!(
        find(&p, "Mod/settings.ini").unwrap().placement,
        Placement::Copy
    );
    assert_eq!(
        find(&p, "Mod/plugin.esp").unwrap().placement,
        Placement::Link
    );
    assert_eq!(
        find(&p, "Mod/large.json").unwrap().placement,
        Placement::Link
    );
    assert_eq!(find(&p, "Mod/data.dat").unwrap().placement, Placement::Copy);
    assert_eq!(
        find(&p, "Mod2/SETTINGS.INI").unwrap().placement,
        Placement::Copy
    );

    let outcome = deploy(&ctx, id, &def, DeployMode::Links).unwrap();
    match outcome {
        DeployOutcome::Built { config_copied, .. } => {
            assert_eq!(
                config_copied, 3,
                "settings.ini, data.dat, SETTINGS.INI are small config copies"
            );
        }
        _ => panic!("expected DeployOutcome::Built"),
    }

    let game_dir = deployment_dir(&ctx, id).unwrap().unwrap();
    // Changing the copied file does not make the next deploy rebuild
    std::fs::write(
        game_dir.join("Mod/settings.ini"),
        b"[Settings]\nfoo = changed\n",
    )
    .unwrap();
    let second_deploy = deploy(&ctx, id, &def, DeployMode::Links).unwrap();
    assert!(
        matches!(second_deploy, DeployOutcome::UpToDate { .. }),
        "deploy should be up to date even after config copy changed"
    );

    // Undeploy harvests the change into the writable layer
    let report = undeploy(&ctx, id).unwrap();
    assert!(
        report
            .copied_to_writable
            .iter()
            .any(|p| p.as_str() == "Mod/settings.ini"),
        "changed settings.ini should be harvested into writable layer"
    );
    let writable = instance_writable_dir(&ctx, id);
    assert_eq!(
        std::fs::read(writable.join("Mod/settings.ini")).unwrap(),
        b"[Settings]\nfoo = changed\n"
    );
}

#[test]
fn own_copy_behaviour() {
    let def = make_test_definition();
    let tmp = TempDir::new().unwrap();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "OwnCopyInstance");
    let id = &inst.instance_id;

    let item1 = add_content_folder(
        &ctx,
        "ModOwn",
        &[("Mod/file1.bin", b"file 1"), ("Mod/file2.bin", b"file 2")],
    );
    let item2 = add_content_folder(&ctx, "ModOther", &[("Mod/other.bin", b"other")]);

    add_content(&ctx, id, &item1, None, None).unwrap();
    add_content(&ctx, id, &item2, None, None).unwrap();

    // Turn own_copy on for ModOwn
    set_content_own_copy(&ctx, id, &item1, true).unwrap();

    // In Links mode, every file of ModOwn is a copy, others stay links
    let p_links = plan(&ctx, id, &def, DeployMode::Links).unwrap();
    assert_eq!(
        find(&p_links, "Mod/file1.bin").unwrap().placement,
        Placement::Copy
    );
    assert_eq!(
        find(&p_links, "Mod/file2.bin").unwrap().placement,
        Placement::Copy
    );
    assert_eq!(
        find(&p_links, "Mod/other.bin").unwrap().placement,
        Placement::Link
    );

    // In Virtual mode, every file of ModOwn is also a copy, others stay links
    let p_virt = plan(&ctx, id, &def, DeployMode::Virtual).unwrap();
    assert_eq!(
        find(&p_virt, "Mod/file1.bin").unwrap().placement,
        Placement::Copy
    );
    assert_eq!(
        find(&p_virt, "Mod/file2.bin").unwrap().placement,
        Placement::Copy
    );
    assert_eq!(
        find(&p_virt, "Mod/other.bin").unwrap().placement,
        Placement::Link
    );

    // Deploy in Links mode
    deploy(&ctx, id, &def, DeployMode::Links).unwrap();
    let game_dir = deployment_dir(&ctx, id).unwrap().unwrap();

    // Edit a file in the game folder
    std::fs::write(game_dir.join("Mod/file1.bin"), b"file 1 edited by game").unwrap();

    // Turn own_copy off and redeploy: keeps the change in the writable layer
    set_content_own_copy(&ctx, id, &item1, false).unwrap();
    let outcome = deploy(&ctx, id, &def, DeployMode::Links).unwrap();
    assert!(matches!(outcome, DeployOutcome::Built { .. }));

    let writable = instance_writable_dir(&ctx, id);
    assert_eq!(
        std::fs::read(writable.join("Mod/file1.bin")).unwrap(),
        b"file 1 edited by game"
    );
}

#[test]
fn bepinex_case_end_to_end() {
    let def = make_test_definition();
    let tmp = TempDir::new().unwrap();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "BepInExInstance");
    let id = &inst.instance_id;

    let original_cfg = b"[Logging]\nUnityLog = true\n";
    let bepinex_item = add_content_folder(
        &ctx,
        "BepInExPack",
        &[("BepInEx/config/BepInEx.cfg", original_cfg)],
    );
    add_content(&ctx, id, &bepinex_item, None, None).unwrap();

    // Deploy in Links mode
    let outcome = deploy(&ctx, id, &def, DeployMode::Links).unwrap();
    match outcome {
        DeployOutcome::Built { config_copied, .. } => {
            assert_eq!(
                config_copied, 1,
                "BepInEx.cfg matched default config copy pattern"
            );
        }
        _ => panic!("expected DeployOutcome::Built"),
    }

    let game_dir = deployment_dir(&ctx, id).unwrap().unwrap();
    let cfg_path = game_dir.join("BepInEx/config/BepInEx.cfg");

    // File is writable in the game folder (open for write succeeds)
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&cfg_path)
        .expect("open for write succeeds on small config copy in link mode");
    file.write_all(b"[Logging]\nUnityLog = false\n").unwrap();
    drop(file);

    // Content object in content store stays protected and unchanged
    let item_info = agora_core::content_store::get_item(&ctx, &bepinex_item).unwrap();
    let sha256 = &item_info.files[0].sha256;
    let obj_path = ctx.paths.content_object_path(sha256);
    let obj_bytes = std::fs::read(&obj_path).unwrap();
    assert_eq!(
        obj_bytes, original_cfg,
        "content store object remains unchanged"
    );
}

// ---- Review probes (slice 10) ----

fn probe_fixture(name: &str) -> (TempDir, CoreContext, GameDefinition, String) {
    let mut def = make_test_definition();
    def.declared_writes = vec!["Logs/**".into()];
    let tmp = TempDir::new().unwrap();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, name);
    let id = inst.instance_id.clone();
    (tmp, ctx, def, id)
}

#[test]
fn probe_size_boundary_root_level_and_big_declared_write() {
    let (_tmp, ctx, def, id) = probe_fixture("ProbeBoundary");
    let exactly = vec![b'a'; 1024 * 1024];
    let over = vec![b'a'; 1024 * 1024 + 1];
    let big_log = vec![b'l'; 3 * 1024 * 1024];
    let item = add_content_folder(
        &ctx,
        "ProbeMod",
        &[
            ("exact.json", &exactly),
            ("over.json", &over),
            ("doorstop_config.ini", b"[General]\n"),
            ("Logs/big.cfg", &big_log),
        ],
    );
    add_content(&ctx, &id, &item, None, None).unwrap();
    let p = plan(&ctx, &id, &def, DeployMode::Links).unwrap();
    assert_eq!(find(&p, "exact.json").unwrap().placement, Placement::Copy);
    assert_eq!(find(&p, "over.json").unwrap().placement, Placement::Link);
    assert_eq!(
        find(&p, "doorstop_config.ini").unwrap().placement,
        Placement::Copy
    );
    assert_eq!(find(&p, "Logs/big.cfg").unwrap().placement, Placement::Copy);
    // Virtual is unaffected by config copies.
    let v = plan(&ctx, &id, &def, DeployMode::Virtual).unwrap();
    assert_eq!(
        find(&v, "doorstop_config.ini").unwrap().placement,
        Placement::Link
    );
}

#[test]
fn probe_own_copy_and_enable_refuse_an_empty_prefix() {
    let (_tmp, ctx, def, id) = probe_fixture("ProbeEmptyPrefix");
    let a = add_content_folder(&ctx, "ProbeA", &[("A/a.bin", b"a")]);
    let b = add_content_folder(&ctx, "ProbeB", &[("B/b.bin", b"b")]);
    add_content(&ctx, &id, &a, None, None).unwrap();
    add_content(&ctx, &id, &b, None, None).unwrap();
    assert!(
        set_content_own_copy(&ctx, &id, "", true).is_err(),
        "empty prefix must not match every layer"
    );
    assert!(
        set_content_enabled(&ctx, &id, "", false).is_err(),
        "empty prefix must not pick a layer"
    );
    let p = plan(&ctx, &id, &def, DeployMode::Links).unwrap();
    assert_eq!(find(&p, "A/a.bin").unwrap().placement, Placement::Link);
    assert_eq!(find(&p, "B/b.bin").unwrap().placement, Placement::Link);
    // A full id affects only its own layer.
    set_content_own_copy(&ctx, &id, &a, true).unwrap();
    let p = plan(&ctx, &id, &def, DeployMode::Links).unwrap();
    assert_eq!(find(&p, "A/a.bin").unwrap().placement, Placement::Copy);
    assert_eq!(find(&p, "B/b.bin").unwrap().placement, Placement::Link);
}

#[test]
fn probe_own_copy_on_a_disabled_layer_changes_nothing() {
    let (_tmp, ctx, def, id) = probe_fixture("ProbeDisabledOwn");
    let a = add_content_folder(&ctx, "ProbeDis", &[("A/a.bin", b"a")]);
    add_content(&ctx, &id, &a, None, None).unwrap();
    set_content_own_copy(&ctx, &id, &a, true).unwrap();
    set_content_enabled(&ctx, &id, &a, false).unwrap();
    let p = plan(&ctx, &id, &def, DeployMode::Links).unwrap();
    assert!(find(&p, "A/a.bin").is_none());
}

#[test]
fn probe_an_edited_config_copy_survives_redeploy_and_is_harvested() {
    let (_tmp, ctx, def, id) = probe_fixture("ProbeEditCfg");
    let item = add_content_folder(&ctx, "ProbeCfg", &[("Mod/x.cfg", b"original")]);
    add_content(&ctx, &id, &item, None, None).unwrap();
    deploy(&ctx, &id, &def, DeployMode::Links).unwrap();
    let game = deployment_dir(&ctx, &id).unwrap().unwrap();
    std::fs::write(game.join("Mod/x.cfg"), b"edited by the game, longer").unwrap();
    let again = deploy(&ctx, &id, &def, DeployMode::Links).unwrap();
    assert!(
        matches!(again, DeployOutcome::UpToDate { .. }),
        "got {again:?}"
    );
    assert_eq!(
        std::fs::read(game.join("Mod/x.cfg")).unwrap(),
        b"edited by the game, longer"
    );
    undeploy(&ctx, &id).unwrap();
    assert_eq!(
        std::fs::read(instance_writable_dir(&ctx, &id).join("Mod/x.cfg")).unwrap(),
        b"edited by the game, longer"
    );
}

#[test]
fn the_game_writable_layer_wins_over_the_instance_override() {
    let (_tmp, ctx, def, id) = probe_fixture("OverrideAfterWritable");
    let item = add_content_folder(
        &ctx,
        "Tweak",
        &[("SKSE/Plugins/SSEDisplayTweaks.ini", b"[Display]\ngamma=1")],
    );
    add_content(&ctx, &id, &item, None, None).unwrap();
    game_mod_ini::set_mod_ini_value(
        &ctx,
        &id,
        "SKSE/Plugins/SSEDisplayTweaks.ini",
        "Display",
        "gamma",
        "2",
    )
    .unwrap();
    let writable = instance_writable_dir(&ctx, &id).join("SKSE/Plugins/SSEDisplayTweaks.ini");
    std::fs::create_dir_all(writable.parent().unwrap()).unwrap();
    std::fs::write(&writable, b"[Display]\ngamma=3").unwrap();

    let planned = plan(&ctx, &id, &def, DeployMode::Links).unwrap();
    let file = find(&planned, "SKSE/Plugins/SSEDisplayTweaks.ini").unwrap();
    assert_eq!(
        file.layer_id, "writable",
        "the game's own write is the newest change and wins"
    );
    assert!(matches!(file.source, FileSource::Writable { .. }));

    deploy(&ctx, &id, &def, DeployMode::Links).unwrap();
    let game = deployment_dir(&ctx, &id).unwrap().unwrap();
    assert_eq!(
        std::fs::read(game.join("SKSE/Plugins/SSEDisplayTweaks.ini")).unwrap(),
        b"[Display]\ngamma=3"
    );
}

#[test]
fn reset_returns_to_the_mod_and_another_instance_is_unaffected() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let one = create_pinned_instance(&ctx, &install, &def, "OverrideOne");
    let two = create_pinned_instance(&ctx, &install, &def, "OverrideTwo");
    let item = add_content_folder(
        &ctx,
        "Tweak",
        &[(
            "SKSE/Plugins/SSEDisplayTweaks.ini",
            b"[Display]
gamma=1",
        )],
    );
    add_content(&ctx, &one.instance_id, &item, None, None).unwrap();
    add_content(&ctx, &two.instance_id, &item, None, None).unwrap();
    let store = ctx.paths.content_object_path(
        &agora_core::content_store::get_item(&ctx, &item)
            .unwrap()
            .files[0]
            .sha256,
    );
    let store_before = std::fs::read(&store).unwrap();

    game_mod_ini::set_mod_ini_value(
        &ctx,
        &one.instance_id,
        "SKSE/Plugins/SSEDisplayTweaks.ini",
        "Display",
        "gamma",
        "2",
    )
    .unwrap();
    assert_eq!(std::fs::read(&store).unwrap(), store_before);
    let one_plan = plan(&ctx, &one.instance_id, &def, DeployMode::Links).unwrap();
    assert!(matches!(
        find(&one_plan, "SKSE/Plugins/SSEDisplayTweaks.ini")
            .unwrap()
            .source,
        FileSource::Override { .. }
    ));
    let two_plan = plan(&ctx, &two.instance_id, &def, DeployMode::Links).unwrap();
    assert!(matches!(
        find(&two_plan, "SKSE/Plugins/SSEDisplayTweaks.ini")
            .unwrap()
            .source,
        FileSource::Content { .. }
    ));

    game_mod_ini::reset_mod_ini(&ctx, &one.instance_id, "SKSE/Plugins/SSEDisplayTweaks.ini")
        .unwrap();
    let one_plan = plan(&ctx, &one.instance_id, &def, DeployMode::Links).unwrap();
    assert!(matches!(
        find(&one_plan, "SKSE/Plugins/SSEDisplayTweaks.ini")
            .unwrap()
            .source,
        FileSource::Content { .. }
    ));
    assert_eq!(std::fs::read(&store).unwrap(), store_before);
}

#[test]
fn an_override_that_no_enabled_mod_ships_still_deploys() {
    let (_tmp, ctx, def, id) = probe_fixture("OrphanOverride");
    let dir = ctx
        .paths
        .instance_dir(&id)
        .unwrap()
        .join("overrides/SKSE/Plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("OnlyHere.ini"), b"kept=1").unwrap();

    let planned = plan(&ctx, &id, &def, DeployMode::Links).unwrap();
    assert!(matches!(
        find(&planned, "SKSE/Plugins/OnlyHere.ini").unwrap().source,
        FileSource::Override { .. }
    ));
    deploy(&ctx, &id, &def, DeployMode::Links).unwrap();
    let game = deployment_dir(&ctx, &id).unwrap().unwrap();
    assert_eq!(
        std::fs::read(game.join("SKSE/Plugins/OnlyHere.ini")).unwrap(),
        b"kept=1"
    );
}

// Review (inis slice): deployment cases the first tests do not cover.

#[test]
fn review_every_file_the_overrides_layer_deploys_is_listed_to_the_user() {
    let (_tmp, ctx, def, id) = probe_fixture("ReviewListedOverrides");
    let dir = ctx
        .paths
        .instance_dir(&id)
        .unwrap()
        .join("overrides/SKSE/Plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Orphan.ini"), b"k=1").unwrap();
    std::fs::write(dir.join("Stray.txt"), b"not an ini").unwrap();

    let planned = plan(&ctx, &id, &def, DeployMode::Links).unwrap();
    assert!(
        planned.files.iter().any(|f| f.layer_id == "overrides"),
        "the overrides layer is planned"
    );
    let listed: Vec<String> = game_mod_ini::list_mod_inis(&ctx, &id)
        .unwrap()
        .into_iter()
        .map(|row| row.path.to_ascii_lowercase())
        .collect();
    for file in planned.files.iter().filter(|f| f.layer_id == "overrides") {
        assert!(
            listed.contains(&file.path.as_str().to_ascii_lowercase()),
            "{} is deployed from overrides/ but the INI list does not show it (inis.md: nothing the user cannot see silently changes the game)",
            file.path.as_str()
        );
    }
}

#[test]
fn review_an_override_of_a_disabled_mod_still_deploys() {
    let (_tmp, ctx, def, id) = probe_fixture("ReviewDisabledOverride");
    let item = add_content_folder(
        &ctx,
        "Tweak",
        &[("SKSE/Plugins/SSEDisplayTweaks.ini", b"[Display]\ngamma=1")],
    );
    add_content(&ctx, &id, &item, None, None).unwrap();
    game_mod_ini::set_mod_ini_value(
        &ctx,
        &id,
        "SKSE/Plugins/SSEDisplayTweaks.ini",
        "Display",
        "gamma",
        "2",
    )
    .unwrap();
    set_content_enabled(&ctx, &id, &item, false).unwrap();

    let planned = plan(&ctx, &id, &def, DeployMode::Links).unwrap();
    assert!(matches!(
        find(&planned, "SKSE/Plugins/SSEDisplayTweaks.ini")
            .unwrap()
            .source,
        FileSource::Override { .. }
    ));
    deploy(&ctx, &id, &def, DeployMode::Links).unwrap();
    let game = deployment_dir(&ctx, &id).unwrap().unwrap();
    assert_eq!(
        std::fs::read(game.join("SKSE/Plugins/SSEDisplayTweaks.ini")).unwrap(),
        b"[Display]\ngamma=2"
    );
    let row = game_mod_ini::list_mod_inis(&ctx, &id)
        .unwrap()
        .into_iter()
        .find(|row| row.path == "SKSE/Plugins/SSEDisplayTweaks.ini")
        .unwrap();
    assert!(row.overridden && !row.mod_enabled);
}

#[test]
fn review_copies_mode_follows_an_edit_and_a_reset_on_disk() {
    let (_tmp, ctx, def, id) = probe_fixture("ReviewCopiesReset");
    let item = add_content_folder(
        &ctx,
        "Tweak",
        &[("SKSE/Plugins/SSEDisplayTweaks.ini", b"[Display]\ngamma=1")],
    );
    add_content(&ctx, &id, &item, None, None).unwrap();
    let rel = "SKSE/Plugins/SSEDisplayTweaks.ini";

    game_mod_ini::set_mod_ini_value(&ctx, &id, rel, "Display", "gamma", "2").unwrap();
    deploy(&ctx, &id, &def, DeployMode::Copies).unwrap();
    let game = deployment_dir(&ctx, &id).unwrap().unwrap();
    assert_eq!(
        std::fs::read(game.join(rel)).unwrap(),
        b"[Display]\ngamma=2"
    );

    // Same length as the last edit: the game folder must still follow it.
    game_mod_ini::set_mod_ini_value(&ctx, &id, rel, "Display", "gamma", "3").unwrap();
    deploy(&ctx, &id, &def, DeployMode::Copies).unwrap();
    assert_eq!(
        std::fs::read(game.join(rel)).unwrap(),
        b"[Display]\ngamma=3"
    );

    game_mod_ini::reset_mod_ini(&ctx, &id, rel).unwrap();
    deploy(&ctx, &id, &def, DeployMode::Copies).unwrap();
    assert_eq!(
        std::fs::read(game.join(rel)).unwrap(),
        b"[Display]\ngamma=1",
        "after a reset the mod's file is back in the game folder"
    );
}

#[test]
fn review_overrides_as_a_file_is_an_error_for_the_plan_and_the_list() {
    let (_tmp, ctx, def, id) = probe_fixture("ReviewOverridesFile");
    let item = add_content_folder(
        &ctx,
        "Tweak",
        &[("SKSE/Plugins/SSEDisplayTweaks.ini", b"[Display]\ngamma=1")],
    );
    add_content(&ctx, &id, &item, None, None).unwrap();
    std::fs::write(
        ctx.paths.instance_dir(&id).unwrap().join("overrides"),
        b"oops",
    )
    .unwrap();

    assert!(
        plan(&ctx, &id, &def, DeployMode::Links).is_err(),
        "a file where the overrides folder should be is an error, not no overrides"
    );
    assert!(game_mod_ini::list_mod_inis(&ctx, &id).is_err());
}

#[cfg(windows)]
#[test]
fn review_an_overrides_junction_pointing_outside_refuses_the_plan_and_the_list() {
    let (tmp, ctx, def, id) = probe_fixture("ReviewOverridesJunction");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(outside.join("SKSE/Plugins")).unwrap();
    std::fs::write(outside.join("SKSE/Plugins/Evil.ini"), b"k=evil").unwrap();
    let overrides = ctx.paths.instance_dir(&id).unwrap().join("overrides");
    junction::create(&outside, &overrides).unwrap();

    assert!(plan(&ctx, &id, &def, DeployMode::Links).is_err());
    assert!(game_mod_ini::list_mod_inis(&ctx, &id).is_err());
}

#[cfg(windows)]
#[test]
fn review_a_junction_under_overrides_pointing_outside_is_refused_not_skipped() {
    let (tmp, ctx, def, id) = probe_fixture("ReviewSubJunction");
    let item = add_content_folder(
        &ctx,
        "Tweak",
        &[("SKSE/Plugins/Evil.ini", b"[Display]\ngamma=1")],
    );
    add_content(&ctx, &id, &item, None, None).unwrap();
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(outside.join("Plugins")).unwrap();
    std::fs::write(outside.join("Plugins/Evil.ini"), b"[Display]\ngamma=evil").unwrap();
    let overrides = ctx.paths.instance_dir(&id).unwrap().join("overrides");
    std::fs::create_dir_all(&overrides).unwrap();
    junction::create(&outside, overrides.join("SKSE")).unwrap();

    // The write path refuses this layout (inis.md, path safety). The planner should not quietly
    // drop the user's copy of that folder either.
    assert!(
        plan(&ctx, &id, &def, DeployMode::Links).is_err(),
        "a junction under overrides/ that points outside the instance must be refused"
    );
}

#[cfg(windows)]
#[test]
fn review_visible_file_source_does_not_answer_with_a_file_through_an_overrides_junction() {
    let (tmp, ctx, def, id) = probe_fixture("ReviewVisibleJunction");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(outside.join("SKSE/Plugins")).unwrap();
    std::fs::write(outside.join("SKSE/Plugins/Evil.ini"), b"k=evil").unwrap();
    let overrides = ctx.paths.instance_dir(&id).unwrap().join("overrides");
    junction::create(&outside, &overrides).unwrap();

    // plan() refuses this layout, so the lookup must not hand back a file that only exists
    // through the junction.
    let result = agora_core::game_deploy::visible_file_source(
        &ctx,
        &id,
        &def,
        DeployMode::Links,
        "SKSE/Plugins/Evil.ini",
    );
    assert!(
        result.is_err(),
        "visible_file_source answered {result:?} for a file outside the instance"
    );
}

#[test]
fn a_writable_copy_and_an_override_give_the_same_answer_in_every_strategy() {
    let (_tmp, ctx, def, id) = probe_fixture("ReviewWritableVsOverride");
    let rel = "SKSE/Plugins/SSEDisplayTweaks.ini";
    let item = add_content_folder(&ctx, "Tweak", &[(rel, b"[Display]\ngamma=1")]);
    add_content(&ctx, &id, &item, None, None).unwrap();
    game_mod_ini::set_mod_ini_value(&ctx, &id, rel, "Display", "gamma", "2").unwrap();

    let writable = instance_writable_dir(&ctx, &id).join(rel);
    std::fs::create_dir_all(writable.parent().unwrap()).unwrap();
    std::fs::write(&writable, b"[Display]\ngamma=3").unwrap();

    let seen = |mode| {
        visible_file_source(&ctx, &id, &def, mode, rel)
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        seen(DeployMode::Virtual),
        writable,
        "virtual reads writable"
    );
    assert_eq!(seen(DeployMode::Links), writable, "links read writable");
    assert_eq!(seen(DeployMode::Copies), writable, "copies read writable");

    for mode in [DeployMode::Links, DeployMode::Copies] {
        let planned = plan(&ctx, &id, &def, mode).unwrap();
        let file = find(&planned, rel).unwrap();
        assert!(matches!(file.source, FileSource::Writable { .. }));
    }
    let virtual_plan = plan(&ctx, &id, &def, DeployMode::Virtual).unwrap();
    assert!(
        matches!(
            find(&virtual_plan, rel).unwrap().source,
            FileSource::Override { .. }
        ),
        "the farm still holds the override under the VFS"
    );
    let paths = visible_paths(&ctx, &id, &def, DeployMode::Virtual).unwrap();
    assert_eq!(
        paths
            .iter()
            .filter(|path| path.eq_ignore_ascii_case(rel))
            .count(),
        1,
        "the VFS view lists the path once"
    );
}

#[test]
fn a_base_location_outside_agoras_roots_is_refused_before_a_deploy_or_undeploy() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "Tampered");

    let base_id = match &get_manifest(&ctx, &inst.instance_id).unwrap().base {
        BaseReference::Pinned { id, .. } => id.clone(),
        other => panic!("expected a pinned base, got {other:?}"),
    };
    let manifest_path = ctx.paths.base_manifest_path(&base_id);
    let mut manifest: agora_core::game_base::BaseManifest =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    let outside = tmp.path().join("outside").join("AgoraBases");
    let tampered = outside.join(&base_id);
    std::fs::create_dir_all(&tampered).unwrap();
    manifest.location = tampered.clone();
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let error = deploy(&ctx, &inst.instance_id, &def, DeployMode::Links).unwrap_err();
    assert!(
        error.to_string().contains("base folder Agora made"),
        "unexpected deploy error: {error}"
    );
    assert!(!outside.join("deployments").exists());

    let sentinel = outside
        .join("deployments")
        .join(&inst.instance_id)
        .join("game")
        .join("sentinel.txt");
    std::fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
    std::fs::write(&sentinel, b"keep").unwrap();
    let error = undeploy(&ctx, &inst.instance_id).unwrap_err();
    assert!(
        error.to_string().contains("base folder Agora made"),
        "unexpected undeploy error: {error}"
    );
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep");
}

/// S6: before starting the child, launch_with persists a spawn intent (both the runtime lease
/// and, when user files are mapped, the user-files `spawning` flag); and an unverified spawn on
/// a game with no user-file mappings still leaves a durable runtime record.
#[test]
fn launch_persists_spawn_intent_before_starting_and_keeps_unmapped_unverified_spawn() {
    let _user_data = USER_DATA.lock().unwrap_or_else(|e| e.into_inner());
    let user_root = TempDir::new().unwrap();
    std::env::set_var("AGORA_TEST_USER_DATA_ROOT", user_root.path());
    let real = user_root
        .path()
        .join("local")
        .join("TestGame")
        .join("config.txt");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, b"the player's original").unwrap();

    // Part 1: mapped user files -> spawning intent and runtime lease exist BEFORE Launcher::launch runs.
    let mut mapped_def = make_test_definition();
    mapped_def.user_files = vec![UserFileMapping {
        source: GamePath::UserData {
            location: UserDataLocation::LocalAppData,
            path: RelPath::new("TestGame/config.txt").unwrap(),
        },
        instance_path: RelPath::new("user/config.txt").unwrap(),
        strategy: UserFileStrategy::JournaledSwap,
        stores: vec![StoreId::new("steam").unwrap()],
    }];
    let tmp1 = TempDir::new().unwrap();
    let ctx1 = create_test_context(&tmp1, &mapped_def);
    let install_dir1 = tmp1.path().join("install");
    std::fs::create_dir_all(&install_dir1).unwrap();
    setup_fake_install(&install_dir1);
    let install1 = make_test_install(&install_dir1, true, true);
    let inst1 = create(
        &ctx1,
        &install1,
        &mapped_def,
        "SpawnIntent",
        None,
        BaseMode::Copied,
        &|_| {},
    )
    .expect("create instance");
    let instance_copy = ctx1
        .paths
        .instance_dir(&inst1.instance_id)
        .unwrap()
        .join("user")
        .join("config.txt");
    std::fs::create_dir_all(instance_copy.parent().unwrap()).unwrap();
    std::fs::write(&instance_copy, b"the instance's copy").unwrap();

    struct InspectBeforeSpawn {
        ctx: CoreContext,
        instance_id: String,
        journal_path: PathBuf,
        saw_spawning: std::sync::Mutex<Option<bool>>,
        saw_lease: std::sync::Mutex<Option<agora_core::instance_runtime::RuntimeState>>,
    }
    impl agora_core::game_launch::Launcher for InspectBeforeSpawn {
        fn locate_vfs_dll(&self) -> Result<PathBuf, String> {
            Err("no vfs".into())
        }
        fn launch(
            &self,
            _prepared: &agora_core::game_launch::PreparedLaunch,
        ) -> Result<agora_core::game_launch::LaunchedGame, agora_core::game_launch::LaunchError>
        {
            let value: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&self.journal_path).unwrap_or_default(),
            )
            .unwrap_or_default();
            *self.saw_spawning.lock().unwrap() = value["spawning"].as_bool();
            *self.saw_lease.lock().unwrap() =
                agora_core::instance_runtime::read(&self.ctx.paths, &self.instance_id)
                    .ok()
                    .flatten()
                    .map(|l| l.state);
            Err(agora_core::game_launch::LaunchError::ProcessCapture(
                "simulated unverified".into(),
            ))
        }
    }

    let inspector = InspectBeforeSpawn {
        ctx: ctx1.clone(),
        instance_id: inst1.instance_id.clone(),
        journal_path: ctx1
            .paths
            .user_files_journal_path(mapped_def.id.as_str(), "steam"),
        saw_spawning: std::sync::Mutex::new(None),
        saw_lease: std::sync::Mutex::new(None),
    };
    let _ = agora_core::game_instance::launch_with(
        &ctx1,
        &inst1.instance_id,
        &mapped_def,
        agora_core::game_instance::LaunchOptions {
            launch_anyway: true,
            plain: false,
            deployment: Some(DeployMode::Copies),
            on_vfs_failure: VfsFailure::FallBack,
            before_launch: Default::default(),
            redirects: Default::default(),
        },
        &DiscoveryReport::default,
        &inspector,
    );
    let saw_spawning = *inspector.saw_spawning.lock().unwrap();
    let saw_lease = *inspector.saw_lease.lock().unwrap();

    // Part 2: NO user-file mappings -> ProcessCapture still leaves a durable runtime record.
    let unmapped_def = make_test_definition();
    let tmp2 = TempDir::new().unwrap();
    let ctx2 = create_test_context(&tmp2, &unmapped_def);
    let install_dir2 = tmp2.path().join("install");
    std::fs::create_dir_all(&install_dir2).unwrap();
    setup_fake_install(&install_dir2);
    let install2 = make_test_install(&install_dir2, true, true);
    let inst2 = create(
        &ctx2,
        &install2,
        &unmapped_def,
        "UnmappedUnverified",
        None,
        BaseMode::Copied,
        &|_| {},
    )
    .expect("create instance");
    let inspector2 = InspectBeforeSpawn {
        ctx: ctx2.clone(),
        instance_id: inst2.instance_id.clone(),
        journal_path: ctx2
            .paths
            .user_files_journal_path(unmapped_def.id.as_str(), "steam"),
        saw_spawning: std::sync::Mutex::new(None),
        saw_lease: std::sync::Mutex::new(None),
    };
    let launch2 = agora_core::game_instance::launch_with(
        &ctx2,
        &inst2.instance_id,
        &unmapped_def,
        agora_core::game_instance::LaunchOptions {
            launch_anyway: true,
            plain: false,
            deployment: Some(DeployMode::Copies),
            on_vfs_failure: VfsFailure::FallBack,
            before_launch: Default::default(),
            redirects: Default::default(),
        },
        &DiscoveryReport::default,
        &inspector2,
    );
    let activity2 = agora_core::instance_runtime::game_activity(&ctx2, &inst2.instance_id);

    std::env::remove_var("AGORA_TEST_USER_DATA_ROOT");
    drop(tmp1);
    drop(tmp2);

    assert_eq!(
        saw_spawning,
        Some(true),
        "user-files spawning intent must be persisted before starting the child"
    );
    assert_eq!(
        saw_lease,
        Some(agora_core::instance_runtime::RuntimeState::Starting),
        "runtime Starting lease must be persisted before starting the child"
    );
    assert_eq!(
        activity2,
        agora_core::instance_runtime::GameActivity::Starting,
        "an unverified spawn with no user-file mappings must still keep a durable record"
    );
    let err2 = match launch2 {
        Ok(_) => panic!("expected ProcessCapture error"),
        Err(err) => err.to_string(),
    };
    assert!(
        err2.contains("clear the launch state"),
        "unverified launch error must name what to do, got: {err2}"
    );
    assert!(
        !err2.contains("agora instance") && !err2.contains(&inst2.instance_id),
        "unverified launch error must name no command and no instance id, got: {err2}"
    );
}

/// Regression for Item 3: VFS fallback (`VfsFailure::FallBack`) re-deploys after `publish_starting`,
/// and both that fallback path and `VfsFailure::Ask` / spawn failures must never leak a `Starting`
/// lease (tested end-to-end with `rung_fixture` outside the sandbox).
#[test]
fn vfs_fallback_launch_upgrades_lease_and_leaves_idle_after_exit() {
    let def = make_test_definition();
    let (_tmp, ctx, inst) = rung_fixture("FallbackLease", &def);
    let id = &inst.instance_id;

    let ask_launcher = FakeLauncher::new(
        Ok("C:/Agora/agora_vfs.dll".into()),
        Some("the game process could not load agora_vfs.dll"),
    );
    let err = launch_with_fake(&ctx, id, &def, None, &ask_launcher)
        .err()
        .expect("asking must fail");
    assert!(
        matches!(err, InstanceError::VfsUnavailable { .. }),
        "{err:?}"
    );
    assert_eq!(
        agora_core::instance_runtime::game_activity(&ctx, id),
        agora_core::instance_runtime::GameActivity::Idle
    );

    let fallback_launcher = FakeLauncher::new(
        Ok("C:/Agora/agora_vfs.dll".into()),
        Some("the game process could not load agora_vfs.dll"),
    );
    let mut launched = launch_with_fake_policy(
        &ctx,
        id,
        &def,
        None,
        VfsFailure::FallBack,
        &fallback_launcher,
    )
    .expect("VFS fallback launch must not trip on its own Starting lease");
    close_fake_session(&ctx, &mut launched);
    assert_eq!(
        agora_core::instance_runtime::game_activity(&ctx, id),
        agora_core::instance_runtime::GameActivity::Idle
    );
    agora_core::game_deploy::set_deployment(&ctx, id, Some(DeployMode::Virtual)).unwrap();
}

/// Sandbox-runnable test of `launch_with` exit paths (ordinary spawn failure and successful launch):
/// neither leaks a `Starting` lease, and a later `set_deployment` succeeds once the game ends.
#[test]
fn launch_with_error_and_normal_exit_never_leak_starting_lease() {
    struct FailLaunch;

    impl agora_core::game_launch::Launcher for FailLaunch {
        fn locate_vfs_dll(&self) -> Result<PathBuf, String> {
            Err("no vfs".into())
        }

        fn launch(
            &self,
            prepared: &agora_core::game_launch::PreparedLaunch,
        ) -> Result<agora_core::game_launch::LaunchedGame, agora_core::game_launch::LaunchError>
        {
            Err(agora_core::game_launch::LaunchError::ProgramMissing {
                path: prepared.resolved.program.clone(),
            })
        }
    }

    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create(
        &ctx,
        &install,
        &def,
        "CopyLaunch",
        None,
        BaseMode::Copied,
        &|_| {},
    )
    .expect("create instance");
    let id = &inst.instance_id;

    let options = agora_core::game_instance::LaunchOptions {
        launch_anyway: true,
        plain: false,
        deployment: Some(DeployMode::Copies),
        on_vfs_failure: VfsFailure::FallBack,
        before_launch: Default::default(),
        redirects: Default::default(),
    };

    let err = agora_core::game_instance::launch_with(
        &ctx,
        id,
        &def,
        options.clone(),
        &DiscoveryReport::default,
        &FailLaunch,
    )
    .err()
    .expect("missing program must fail");
    assert!(matches!(err, InstanceError::LaunchError(_)), "{err:?}");
    assert_eq!(
        agora_core::instance_runtime::game_activity(&ctx, id),
        agora_core::instance_runtime::GameActivity::Idle
    );
    agora_core::game_deploy::set_deployment(&ctx, id, Some(DeployMode::Copies)).unwrap();

    let fake = FakeLauncher::new(Err("no vfs".into()), None);
    let mut launched = agora_core::game_instance::launch_with(
        &ctx,
        id,
        &def,
        options,
        &DiscoveryReport::default,
        &fake,
    )
    .expect("copies launch succeeds");
    close_fake_session(&ctx, &mut launched);
    assert_eq!(
        agora_core::instance_runtime::game_activity(&ctx, id),
        agora_core::instance_runtime::GameActivity::Idle
    );
    agora_core::game_deploy::set_deployment(&ctx, id, Some(DeployMode::Copies)).unwrap();
}

// ---------------------------------------------------------------------------
// S1: the deployment folder's name, and renaming one an older release made
// ---------------------------------------------------------------------------

/// The bases root a pinned instance deploys under, read from its base record the way a person
/// would: `<base location>/..`.
fn bases_root_of(ctx: &CoreContext, id: &str) -> PathBuf {
    let manifest = get_manifest(ctx, id).unwrap();
    let BaseReference::Pinned { id: base_id, .. } = manifest.base else {
        panic!("the fixture's instance is pinned");
    };
    let text = std::fs::read_to_string(ctx.paths.base_manifest_path(&base_id)).unwrap();
    let base: serde_json::Value = serde_json::from_str(&text).unwrap();
    PathBuf::from(base["location"].as_str().unwrap())
        .parent()
        .unwrap()
        .to_path_buf()
}

/// The game folder the instance's deployment runs from.
fn deployed_game_dir(ctx: &CoreContext, id: &str) -> PathBuf {
    deployment_dir(ctx, id)
        .expect("the deployment can be read")
        .expect("the instance is deployed")
}

#[test]
fn the_deployment_folder_name_is_short_stable_and_one_per_instance() {
    use agora_core::game_deploy::deployment_leaf;

    // The same id answers the same name every time: a launch, a tool run and a deletion each
    // derive it, and they have to agree.
    assert_eq!(
        deployment_leaf("skyrim-se-6f2a1b"),
        deployment_leaf("skyrim-se-6f2a1b")
    );
    // The longest id an instance can have (40 characters of slug, a dash, 6 hex) gets a name of
    // sixteen characters, so 31 of them leave every deployed path, and every id gets the same
    // width: the name is a function of the id, never of what else is on disk.
    let longest = format!("{}-abc123", "a".repeat(40));
    assert_eq!(longest.len(), 47);
    assert_eq!(deployment_leaf(&longest).len(), 16);
    assert_eq!(deployment_leaf("one-abc123").len(), 16);
    // Two instances never share a name by accident: a different id, a different folder.
    assert_ne!(deployment_leaf("one-abc123"), deployment_leaf("two-abc123"));
    // The name is a file name a person can type: lowercase hex.
    assert!(deployment_leaf("one-abc123")
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
}

/// Deploy the fixture's instance in `Copies`, have the game write a file into the deployed folder,
/// and rename that folder the way a release before S1 named it. Answers both folder paths.
fn deploy_then_name_it_the_old_way(
    ctx: &CoreContext,
    def: &GameDefinition,
    id: &str,
) -> (PathBuf, PathBuf) {
    let item = add_content_folder(ctx, "OldNameMod", &[("Data/old_named.txt", b"mod file")]);
    add_content(ctx, id, &item, None, None).unwrap();
    deploy(ctx, id, def, DeployMode::Copies).expect("the first deploy");

    let game_dir = deployed_game_dir(ctx, id);
    let folder = game_dir.parent().unwrap().to_path_buf();
    // What the game itself writes: not in the record, so the next deploy harvests it into the
    // instance's writable layer rather than losing it.
    std::fs::write(game_dir.join("game_write.txt"), b"the game's own file").unwrap();

    let bases_root = bases_root_of(ctx, id);
    let legacy = bases_root.join("deployments").join(id);
    std::fs::rename(&folder, &legacy).expect("the folder is renamed to its old name");
    (folder, legacy)
}

#[test]
fn an_old_deployment_folder_is_renamed_and_its_files_and_writable_layer_survive() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "OldFolder");
    let id = inst.instance_id.clone();

    let (short_folder, legacy) = deploy_then_name_it_the_old_way(&ctx, &def, &id);
    assert!(
        legacy.is_dir(),
        "the fixture starts from an old-named folder"
    );
    assert!(!short_folder.exists());

    // A mod added since the last deploy makes this one update the folder in place, which is what
    // harvests the game's own write.
    let added = add_content_folder(
        &ctx,
        "AddedLater",
        &[("Data/added_later.txt", b"newer mod")],
    );
    add_content(&ctx, &inst.instance_id, &added, None, None).unwrap();

    let outcome = deploy(&ctx, &inst.instance_id, &def, DeployMode::Copies).expect("the deploy");
    assert!(
        outcome.note().is_none(),
        "a rename that worked says nothing: {outcome:?}"
    );

    // The folder is the short-named one, the old name is gone, and the deploy used it.
    assert!(short_folder.is_dir(), "the deployment folder was renamed");
    assert!(!legacy.exists(), "no second folder is left behind");
    assert_eq!(deployed_game_dir(&ctx, &id), short_folder.join("game"));

    // The mod's file is where it was, and so is the file the game wrote.
    assert_eq!(
        std::fs::read(short_folder.join("game").join("Data").join("old_named.txt")).unwrap(),
        b"mod file"
    );
    assert_eq!(
        std::fs::read(short_folder.join("game").join("game_write.txt")).unwrap(),
        b"the game's own file"
    );
    // The mod added after the first deploy is in the same folder.
    assert_eq!(
        std::fs::read(
            short_folder
                .join("game")
                .join("Data")
                .join("added_later.txt")
        )
        .unwrap(),
        b"newer mod"
    );
    // The game's write was harvested into the instance's writable layer, so it survives the folder
    // being rebuilt later.
    let writable = ctx
        .paths
        .instance_dir(&id)
        .unwrap()
        .join("writable")
        .join("game_write.txt");
    assert_eq!(
        std::fs::read(&writable).unwrap(),
        b"the game's own file",
        "the game's write is in the writable layer"
    );
}

#[test]
fn a_rename_that_cannot_be_made_keeps_the_old_folder_and_says_so() {
    use agora_core::test_seams::RenameFaultHook;
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "BusyFolder");
    let id = inst.instance_id.clone();

    let (short_folder, legacy) = deploy_then_name_it_the_old_way(&ctx, &def, &id);

    // A file the game or a tool holds open refuses the rename on Windows; the seam stands in for
    // it so this runs on every platform.
    let hook: RenameFaultHook = Arc::new(|_folder: &Path| true);
    ctx.test_seams.set_rename_fault_hook(Some(hook));

    let outcome = deploy(&ctx, &inst.instance_id, &def, DeployMode::Copies).expect("the deploy");

    assert_eq!(ctx.test_seams.rename_fault_hits(), 1, "the seam fired once");
    let note = outcome
        .note()
        .expect("the result says the folder kept its old name");
    assert!(
        note.contains("old, longer name"),
        "the note says what happened: {note}"
    );
    // The old folder is still the one in use, with the game's file harvested from it: one folder,
    // never half of each.
    assert!(legacy.is_dir(), "the old folder is still there");
    assert!(!short_folder.exists(), "no half-deployment was made");
    assert_eq!(deployed_game_dir(&ctx, &id), legacy.join("game"));
    assert_eq!(
        std::fs::read(legacy.join("game").join("game_write.txt")).unwrap(),
        b"the game's own file"
    );
    ctx.test_seams.clear_rename_fault_hook();
}

#[test]
fn recovery_finds_a_deployment_folder_named_by_an_older_release() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "RecoverOld");
    let id = inst.instance_id.clone();

    let (short_folder, legacy) = deploy_then_name_it_the_old_way(&ctx, &def, &id);

    // A read that runs before any deploy (a launch, a deletion, the crash answer) still answers
    // with the folder the files are really in.
    assert_eq!(deployed_game_dir(&ctx, &id), legacy.join("game"));
    assert_eq!(
        agora_core::game_deploy::game_folder(&ctx, &id)
            .unwrap()
            .expect("a pinned instance has a game folder"),
        legacy.join("game")
    );
    // The short name is where a deploy will put it, and it is not there yet.
    assert!(!short_folder.exists());
}

#[test]
fn deleting_an_instance_takes_its_old_named_deployment_folder_too() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "DeleteOld");
    let id = inst.instance_id.clone();

    let (_, legacy) = deploy_then_name_it_the_old_way(&ctx, &def, &id);
    let bases_root = bases_root_of(&ctx, &id);
    agora_core::game_instance::delete_permanently(&ctx, &id).expect("the deletion");
    assert!(
        !legacy.exists(),
        "the old-named folder went with the instance"
    );
    assert!(!bases_root.join("deployments").join(&id).exists());
}

#[test]
fn deleting_an_instance_takes_its_new_named_deployment_folder_too() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "DeleteNew");
    let id = inst.instance_id.clone();

    let item = add_content_folder(&ctx, "DeleteMod", &[("Data/keep.txt", b"mod file")]);
    add_content(&ctx, &id, &item, None, None).unwrap();
    deploy(&ctx, &id, &def, DeployMode::Copies).expect("the deploy");
    let folder = deployed_game_dir(&ctx, &id).parent().unwrap().to_path_buf();
    let bases_root = bases_root_of(&ctx, &id);

    agora_core::game_instance::delete_permanently(&ctx, &id).expect("the deletion");
    assert!(
        !folder.exists(),
        "the short-named folder went with the instance"
    );
    assert!(!bases_root.join("deployments").join(&id).exists());
}

// ---------------------------------------------------------------------------
// S1: the pre-launch check for a game that cannot open a long path
// ---------------------------------------------------------------------------

/// A game-relative path whose full path under `folder` is exactly `length` characters, as nested
/// folders so no single name is long. Counts ASCII only, which is what the test writes.
fn content_path_of_length(length: usize) -> String {
    let mut rel = String::from("Data");
    let mut remaining = length - rel.len();
    while remaining > 1 + 40 + 1 + 6 {
        rel.push('/');
        rel.push_str(&"d".repeat(40));
        remaining -= 41;
    }
    let pad = remaining - 7;
    rel.push('/');
    rel.push_str(&"p".repeat(pad));
    rel.push_str("/f.txt");
    rel
}

/// The length of a path as the game's own code measures it: UTF-16 code units.
fn path_length(path: &Path) -> usize {
    path.display().to_string().encode_utf16().count()
}

/// The characters a game-relative path has room for under `game_folder` at `total` characters.
fn room_for(game_folder: &Path, total: usize) -> usize {
    total - path_length(game_folder) - 1
}

fn prepare_for_check(
    ctx: &CoreContext,
    install: &IdentifiedInstall,
    def: &GameDefinition,
    id: &str,
    launch_anyway: bool,
) -> Result<agora_core::game_launch::PreparedLaunch, InstanceError> {
    let report = DiscoveryReport {
        installs: vec![install.discovered.clone()],
        warnings: vec![],
    };
    agora_core::game_instance::prepare_launch_with(
        ctx,
        id,
        def,
        agora_core::game_instance::LaunchOptions {
            launch_anyway,
            on_vfs_failure: VfsFailure::FallBack,
            ..Default::default()
        },
        &|| report.clone(),
        &agora_core::game_launch::SystemLauncher,
    )
}

#[test]
fn a_deployed_file_past_259_characters_stops_the_launch_and_is_named() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "LongPaths");
    let id = inst.instance_id.clone();

    let game_folder = agora_core::game_deploy::game_folder(&ctx, &id)
        .unwrap()
        .expect("a pinned instance has a game folder");
    let past = content_path_of_length(room_for(&game_folder, 260));
    let item = add_content_folder(&ctx, "DeepMod", &[(&past, b"deep file")]);
    add_content(&ctx, &id, &item, None, None).unwrap();

    let error = prepare_for_check(&ctx, &install, &def, &id, false)
        .expect_err("a path of 260 characters stops the launch");
    let InstanceError::LaunchError(agora_core::game_launch::LaunchError::PathsTooLong { finding }) =
        error
    else {
        panic!("not a path-length refusal: {error:?}");
    };
    // The check names the longest path, how many files are over, and what to do about it.
    assert!(finding.longest.ends_with("f.txt"), "{}", finding.longest);
    assert_eq!(finding.longest_length, 260);
    assert_eq!(finding.files_over, 1);
    let message = finding.message();
    assert!(message.contains(&finding.longest), "{message}");
    assert!(message.contains("259"), "{message}");
    assert!(message.contains("Move Agora's data folder"), "{message}");

    // Nothing was deployed, so a refused launch leaves the instance as it was.
    assert!(deployment_dir(&ctx, &id).unwrap().is_none());
}

#[test]
fn a_deployed_file_at_259_characters_launches_quietly() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "JustFits");
    let id = inst.instance_id.clone();

    let game_folder = agora_core::game_deploy::game_folder(&ctx, &id)
        .unwrap()
        .expect("a pinned instance has a game folder");
    let at_limit = content_path_of_length(room_for(&game_folder, 259));
    let item = add_content_folder(&ctx, "DeepMod", &[(&at_limit, b"deep file")]);
    add_content(&ctx, &id, &item, None, None).unwrap();

    let prepared = prepare_for_check(&ctx, &install, &def, &id, false)
        .expect("a path of 259 characters is one the game can open");
    assert!(
        prepared
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != agora_core::deployed_paths::DIAGNOSTIC_CODE),
        "a path at the limit says nothing"
    );
    // The deployed file is 259 characters, which is the case this test is about.
    let deployed = deployment_dir(&ctx, &id).unwrap().unwrap().join(&at_limit);
    assert_eq!(path_length(&deployed), 259, "{}", deployed.display());
    assert!(deployed.is_file());
    // The launch kept what it found for the crash answer: nothing over the limit.
    let record =
        agora_core::deployed_paths::read_record(&ctx.paths.instance_dir(&id).unwrap()).unwrap();
    assert!(record.is_none());
}

#[test]
fn a_game_that_reads_long_paths_is_not_checked() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "ReadsLong");
    let id = inst.instance_id.clone();

    let game_folder = agora_core::game_deploy::game_folder(&ctx, &id)
        .unwrap()
        .expect("a pinned instance has a game folder");
    let past = content_path_of_length(room_for(&game_folder, 260));
    let item = add_content_folder(&ctx, "DeepMod", &[(&past, b"deep file")]);
    add_content(&ctx, &id, &item, None, None).unwrap();

    let aware = GameDefinition {
        long_path_aware: true,
        ..def.clone()
    };
    prepare_for_check(&ctx, &install, &aware, &id, false)
        .expect("a game that reads long paths is not measured");
}

#[test]
fn the_path_check_may_be_passed_and_the_crash_answer_then_quotes_it() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "PassedAnyway");
    let id = inst.instance_id.clone();

    let game_folder = agora_core::game_deploy::game_folder(&ctx, &id)
        .unwrap()
        .expect("a pinned instance has a game folder");
    let past = content_path_of_length(room_for(&game_folder, 300));
    let item = add_content_folder(&ctx, "DeepMod", &[(&past, b"deep file")]);
    add_content(&ctx, &id, &item, None, None).unwrap();

    // The player's own choice: the same check, passed with "launch anyway".
    let prepared = prepare_for_check(&ctx, &install, &def, &id, true)
        .expect("launch anyway starts the game past the check");
    let finding = prepared
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == agora_core::deployed_paths::DIAGNOSTIC_CODE)
        .expect("the launch still says what the check found");
    assert_eq!(finding.severity, agora_game_api::DiagnosticSeverity::Error);
    assert!(finding.message.contains("Move Agora's data folder"));

    // The crash answer reads this back, so a run that dies opening a long file names the length
    // instead of the mods.
    let record = agora_core::deployed_paths::read_record(&ctx.paths.instance_dir(&id).unwrap())
        .unwrap()
        .expect("the launch kept what it found");
    assert_eq!(record.files_over, 1);
    assert!(record.longest.ends_with("f.txt"));

    let fact = agora_core::crash_engine::path_length::fact(&record);
    let answer_finding =
        agora_core::crash_engine::path_length::finding(&[fact]).expect("a crash answer finding");
    assert_eq!(
        answer_finding.level,
        agora_game_api::crash::Level::Likely,
        "a likely cause, so a bisect is not offered first"
    );
    assert!(answer_finding
        .headline
        .get("en")
        .expect("English")
        .contains(&record.longest));
}

// ---------------------------------------------------------------------------
// S1 follow-up: one name width, the folder's owner, and the note a launch shows
// ---------------------------------------------------------------------------

#[test]
fn a_folder_whose_marker_names_another_instance_is_neither_renamed_nor_used() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "NotOurs");
    let id = inst.instance_id.clone();

    let (short_folder, legacy) = deploy_then_name_it_the_old_way(&ctx, &def, &id);
    // Whoever makes an instance chooses its id, so a folder named after this instance's id can
    // belong to another one. Its marker is what says whose it is.
    let other = "somebody-else-4c1d2e";
    std::fs::write(legacy.join("deployment.json.farm"), other.as_bytes()).unwrap();

    let error = deploy(&ctx, &id, &def, DeployMode::Copies)
        .expect_err("the folder says it is not this instance's, so the deploy refuses");
    let message = error.to_string();
    assert!(message.contains("another game instance"), "{message}");
    assert!(message.contains("neither renamed nor used"), "{message}");

    // The folder is where it was, with what was in it: not renamed, not rebuilt, not harvested.
    assert!(legacy.is_dir(), "the folder that is not ours is left alone");
    assert!(
        !short_folder.exists(),
        "nothing was built under the short name"
    );
    assert_eq!(
        std::fs::read(legacy.join("game").join("game_write.txt")).unwrap(),
        b"the game's own file"
    );
    assert_eq!(
        std::fs::read(legacy.join("game").join("Data").join("old_named.txt")).unwrap(),
        b"mod file"
    );
}

#[test]
fn a_short_folder_and_an_older_long_named_one_use_the_short_one_and_name_the_other() {
    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "BothNames");
    let id = inst.instance_id.clone();

    let item = add_content_folder(&ctx, "BothMod", &[("Data/keep.txt", b"mod file")]);
    add_content(&ctx, &id, &item, None, None).unwrap();
    deploy(&ctx, &id, &def, DeployMode::Copies).expect("the first deploy");
    let short_folder = deployed_game_dir(&ctx, &id).parent().unwrap().to_path_buf();
    let bases_root = bases_root_of(&ctx, &id);

    // Going back to a version from before S1 left a long-named folder behind beside the short one:
    // this instance's, by its marker, with a file the short one does not have.
    let legacy = bases_root.join("deployments").join(&id);
    std::fs::create_dir_all(legacy.join("game")).unwrap();
    std::fs::write(legacy.join("deployment.json.farm"), id.as_bytes()).unwrap();
    std::fs::write(
        legacy.join("game").join("kept_by_hand.txt"),
        b"an older copy",
    )
    .unwrap();

    let outcome = deploy(&ctx, &id, &def, DeployMode::Copies).expect("the deploy again");
    let note = outcome
        .note()
        .expect("the deploy says an older copy of the game folder was left behind");
    assert!(
        note.contains(&legacy.display().to_string()),
        "the note says where the older copy is: {note}"
    );
    assert!(
        note.contains("delete it once you have checked it"),
        "the note leaves the decision to the player: {note}"
    );

    // The short-named folder is the one in use; the other is exactly as it was left.
    assert_eq!(
        short_folder,
        bases_root
            .join("deployments")
            .join(agora_core::game_deploy::deployment_leaf(&id))
    );
    assert_eq!(deployed_game_dir(&ctx, &id), short_folder.join("game"));
    assert!(legacy.is_dir(), "the older copy is not deleted or renamed");
    assert_eq!(
        std::fs::read(legacy.join("game").join("kept_by_hand.txt")).unwrap(),
        b"an older copy"
    );
}

#[test]
fn a_launch_says_the_folder_kept_its_old_name() {
    use agora_core::test_seams::RenameFaultHook;
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "LaunchNote");
    let id = inst.instance_id.clone();

    let (_short_folder, legacy) = deploy_then_name_it_the_old_way(&ctx, &def, &id);
    // A file held open refuses the rename on Windows; the seam stands in for it so this runs
    // everywhere.
    let hook: RenameFaultHook = Arc::new(|_folder: &Path| true);
    ctx.test_seams.set_rename_fault_hook(Some(hook));

    let prepared = prepare_for_check(&ctx, &install, &def, &id, false);
    ctx.test_seams.clear_rename_fault_hook();

    // The launch goes ahead from the folder it kept, and says so: the deploy's note was printed by
    // the deploy command alone, so a launch used to drop it.
    let prepared = prepared.expect("the launch goes on from the folder it kept");
    let note = prepared
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.message.contains("old, longer name"))
        .expect("the launch result says the folder kept its old, longer name");
    assert_eq!(
        note.severity,
        agora_game_api::DiagnosticSeverity::Warning,
        "a warning, so it never stops the launch"
    );
    assert!(
        note.message.contains("Close anything using the folder"),
        "the way out is closing what holds it: {}",
        note.message
    );
    assert_eq!(deployed_game_dir(&ctx, &id), legacy.join("game"));
}

#[test]
fn a_path_check_on_a_folder_that_could_not_be_renamed_says_to_close_it() {
    use agora_core::test_seams::RenameFaultHook;
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let def = make_test_definition();
    let ctx = create_test_context(&tmp, &def);
    let install_dir = tmp.path().join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    setup_fake_install(&install_dir);
    let install = make_test_install(&install_dir, true, true);
    let inst = create_pinned_instance(&ctx, &install, &def, "StuckOldName");
    let id = inst.instance_id.clone();

    let (_short_folder, legacy) = deploy_then_name_it_the_old_way(&ctx, &def, &id);
    // A mod whose deployed path reaches 260 characters under the folder that is in use, whose name
    // the next launch cannot shorten.
    let game_folder = agora_core::game_deploy::game_folder(&ctx, &id)
        .unwrap()
        .expect("a pinned instance has a game folder");
    assert_eq!(game_folder, legacy.join("game"));
    let past = content_path_of_length(room_for(&game_folder, 260));
    let item = add_content_folder(&ctx, "DeepMod", &[(&past, b"deep file")]);
    add_content(&ctx, &id, &item, None, None).unwrap();

    let hook: RenameFaultHook = Arc::new(|_folder: &Path| true);
    ctx.test_seams.set_rename_fault_hook(Some(hook));
    let checked = prepare_for_check(&ctx, &install, &def, &id, false);
    ctx.test_seams.clear_rename_fault_hook();

    let error = checked.expect_err("a path of 260 characters stops the launch");
    let InstanceError::LaunchError(agora_core::game_launch::LaunchError::PathsTooLong { finding }) =
        error
    else {
        panic!("not a path-length refusal: {error:?}");
    };
    let message = finding.message();
    // The folder's own name is what makes these paths long, so moving the data folder is not the
    // advice: closing what holds the folder is.
    assert!(
        message.contains("Close anything using the game's folder"),
        "{message}"
    );
    assert!(
        !message.contains("Move Agora's data folder"),
        "the data folder is not the problem here: {message}"
    );
    // It still names the longest path, how long it is and how many are over.
    assert!(message.contains(&finding.longest), "{message}");
    assert_eq!(finding.longest_length, 260);
    assert_eq!(finding.files_over, 1);
    assert!(legacy.is_dir(), "the folder stayed where it was");
}
