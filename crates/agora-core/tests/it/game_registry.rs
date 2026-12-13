use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agora_core::game_discovery::{DiscoveredInstall, DiscoveryReport};
use agora_core::game_registry::{
    identify_installs, make_install_id, GameRegistry, GameRegistryError, PackageSource,
};
use agora_game_api::{
    DeploymentStrategy, FrameworkDefinition, FrameworkId, GameDefinition, GameId, GamePackage,
    GamePath, IniCheck, InstallCapabilities, InstallKind, PackageDefinition, RelPath, StoreId,
    StoreIdentifier, ToolDefinition, ToolId, ToolOutput, UserDataLocation, UserFileMapping,
    UserFileStrategy, VersionSource,
};

struct TestPackage(PackageDefinition);

impl GamePackage for TestPackage {
    fn definition(&self) -> &PackageDefinition {
        &self.0
    }
}

fn make_package(
    id: &str,
    games: Vec<GameDefinition>,
    frameworks: Vec<FrameworkDefinition>,
    tools: Vec<ToolDefinition>,
) -> Arc<dyn GamePackage> {
    Arc::new(TestPackage(PackageDefinition {
        id: id.to_string(),
        version: semver::Version::new(0, 1, 0),
        api_range: semver::VersionReq::parse(">=0.1, <0.2").unwrap(),
        parents: vec![],
        game_templates: std::collections::BTreeMap::new(),
        behaviours: None,
        games,
        frameworks,
        tools,
    }))
}

fn dummy_game(id: &str, stores: Vec<(&str, &str)>) -> GameDefinition {
    GameDefinition {
        long_path_aware: false,
        snapshot: None,
        mo2_game_name: None,
        import_ids: Default::default(),
        session: Default::default(),
        id: GameId::new(id).unwrap(),
        extends: None,
        name: id.to_string(),
        stores: stores
            .into_iter()
            .map(|(s, p)| StoreIdentifier {
                store: StoreId::new(s).unwrap(),
                product: p.to_string(),
                install_markers: Vec::new(),
            })
            .collect(),
        version_sources: vec![VersionSource::StoreRecord],
        deployment: DeploymentStrategy::Redirect,
        content_rules: vec![],
        framework_ids: vec![],
        tool_ids: vec![],
        launch: None,
        user_files: vec![],
        save_paths: vec![],
        linked_archive_patterns: vec![],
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

fn dummy_launch_recipe() -> agora_game_api::LaunchRecipe {
    agora_game_api::LaunchRecipe {
        executable: agora_game_api::GamePath::Runtime {
            path: RelPath::new("tool.exe").unwrap(),
        },
        arguments: vec![],
        environment: BTreeMap::new(),
        working_directory: agora_game_api::GamePath::Runtime {
            path: RelPath::new("").unwrap(),
        },
    }
}

#[test]
fn registry_rejects_incompatible_api_range_leaving_registry_unchanged() {
    let mut builder = GameRegistry::builder();
    let pkg = Arc::new(TestPackage(PackageDefinition {
        id: "bad-api".to_string(),
        version: semver::Version::new(0, 1, 0),
        api_range: semver::VersionReq::parse(">=0.2, <0.3").unwrap(),
        parents: vec![],
        game_templates: std::collections::BTreeMap::new(),
        behaviours: None,
        games: vec![dummy_game("game1", vec![("steam", "100")])],
        frameworks: vec![],
        tools: vec![],
    }));

    let err = builder
        .add(
            PackageSource::Compiled {
                crate_name: "test".into(),
            },
            pkg,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GameRegistryError::IncompatibleApiRange { .. }
    ));

    let reg = builder.build();
    assert_eq!(reg.games().count(), 0);
}

#[test]
fn registry_rejects_no_games_defined_leaving_registry_unchanged() {
    let mut builder = GameRegistry::builder();
    let pkg = make_package("no-games", vec![], vec![], vec![]);

    let err = builder
        .add(
            PackageSource::Compiled {
                crate_name: "test".into(),
            },
            pkg,
        )
        .unwrap_err();
    assert!(matches!(err, GameRegistryError::NoGamesDefined { .. }));

    let reg = builder.build();
    assert_eq!(reg.games().count(), 0);
}

#[test]
fn registry_rejects_game_already_registered_leaving_registry_unchanged() {
    let mut builder = GameRegistry::builder();
    let pkg1 = make_package(
        "pkg1",
        vec![dummy_game("dup-game", vec![("steam", "100")])],
        vec![],
        vec![],
    );
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "p1".into(),
            },
            pkg1,
        )
        .unwrap();

    // Second package with same GameId
    let pkg2 = make_package(
        "pkg2",
        vec![dummy_game("dup-game", vec![("steam", "200")])],
        vec![],
        vec![],
    );
    let err = builder
        .add(
            PackageSource::Compiled {
                crate_name: "p2".into(),
            },
            pkg2,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GameRegistryError::GameAlreadyRegistered { ref game_id } if game_id.as_str() == "dup-game"
    ));

    let reg = builder.build();
    assert_eq!(reg.games().count(), 1);
    assert_eq!(
        reg.game_for_store_product(&StoreId::new("steam").unwrap(), "100"),
        Some(&GameId::new("dup-game").unwrap())
    );
    assert!(reg
        .game_for_store_product(&StoreId::new("steam").unwrap(), "200")
        .is_none());
}

#[test]
fn registry_rejects_store_product_already_claimed_leaving_registry_unchanged() {
    let mut builder = GameRegistry::builder();
    let pkg1 = make_package(
        "pkg1",
        vec![dummy_game("game1", vec![("steam", "shared-prod")])],
        vec![],
        vec![],
    );
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "p1".into(),
            },
            pkg1,
        )
        .unwrap();

    let pkg2 = make_package(
        "pkg2",
        vec![dummy_game("game2", vec![("steam", "shared-prod")])],
        vec![],
        vec![],
    );
    let err = builder
        .add(
            PackageSource::Compiled {
                crate_name: "p2".into(),
            },
            pkg2,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GameRegistryError::StoreProductAlreadyClaimed { ref store, ref product, ref claimed_by }
        if store.as_str() == "steam" && product == "shared-prod" && claimed_by.as_str() == "game1"
    ));

    let reg = builder.build();
    assert_eq!(reg.games().count(), 1);
    assert!(reg.game(&GameId::new("game2").unwrap()).is_none());
}

#[test]
fn registry_rejects_undefined_game_in_framework_leaving_registry_unchanged() {
    let mut builder = GameRegistry::builder();
    let framework = FrameworkDefinition {
        id: FrameworkId::new("fw1").unwrap(),
        game: GameId::new("undefined-game").unwrap(),
        name: "Framework 1".into(),
        version: "1.0.0".into(),
        supported_runtimes: vec![],
        required_frameworks: vec![],
        content: vec![],
        launch: None,
        detection: None,
    };
    let pkg = make_package(
        "pkg-bad-fw",
        vec![dummy_game("game1", vec![("steam", "101")])],
        vec![framework],
        vec![],
    );
    let err = builder
        .add(
            PackageSource::Compiled {
                crate_name: "p".into(),
            },
            pkg,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GameRegistryError::UndefinedGameInFramework { ref framework_id, ref game_id }
        if framework_id.as_str() == "fw1" && game_id.as_str() == "undefined-game"
    ));

    let reg = builder.build();
    assert_eq!(reg.games().count(), 0);
}

#[test]
fn registry_rejects_undefined_game_in_tool_leaving_registry_unchanged() {
    let mut builder = GameRegistry::builder();
    let tool = ToolDefinition {
        output: ToolOutput::GeneratedLayer,
        output_arg: None,
        linux_build: None,
        output_patterns: Vec::new(),
        id: ToolId::new("tool1").unwrap(),
        game: GameId::new("undefined-game").unwrap(),
        name: "Tool 1".into(),
        launch: dummy_launch_recipe(),
        relevant_settings: vec![],
        after_tools: vec![],
        conflicts_with: vec![],
        uses_install_path: false,
        scales_with_screen: true,
        required_outputs: Vec::new(),
        failure_markers: Vec::new(),
        required_magic: Vec::new(),
        run_only: false,
        executable_names: Vec::new(),
        inputs: Vec::new(),
        scope: Default::default(),
        input_files: Vec::new(),
        before_launch: None,
    };
    let pkg = make_package(
        "pkg-bad-tool",
        vec![dummy_game("game1", vec![("steam", "101")])],
        vec![],
        vec![tool],
    );
    let err = builder
        .add(
            PackageSource::Compiled {
                crate_name: "p".into(),
            },
            pkg,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GameRegistryError::UndefinedGameInTool { ref tool_id, ref game_id }
        if tool_id.as_str() == "tool1" && game_id.as_str() == "undefined-game"
    ));

    let reg = builder.build();
    assert_eq!(reg.games().count(), 0);
}

#[test]
fn linux_tool_hardening_rejects_malformed_linux_build_at_package_load() {
    use serde_json::json;

    let mut accepted = Vec::new();
    for (field, recipe) in [
        (
            "flag",
            json!({"kind": "argument", "flag": " ", "mount": "Data"}),
        ),
        (
            "game",
            json!({"kind": "json", "path": "settings.json", "game": [], "output": ["output"]}),
        ),
        (
            "output",
            json!({"kind": "json", "path": "settings.json", "game": ["game"], "output": []}),
        ),
        (
            "output",
            json!({"kind": "json", "path": "settings.json", "game": ["game"], "output": [""]}),
        ),
        (
            "path",
            json!({"kind": "json", "path": "cfg/settings.json.", "game": ["game"], "output": ["output"]}),
        ),
        (
            "path",
            json!({"kind": "json", "path": "", "game": ["game"], "output": ["output"]}),
        ),
        (
            "path",
            json!({"kind": "json", "path": "/etc/settings.json", "game": ["game"], "output": ["output"]}),
        ),
    ] {
        let tool = serde_json::from_value(json!({
            "id": "test-tool",
            "game": "game1",
            "name": "Test tool",
            "launch": dummy_launch_recipe(),
            "linux_build": recipe,
        }))
        .unwrap();
        let package = make_package(
            "pkg-bad-linux-tool",
            vec![dummy_game("game1", vec![("steam", "101")])],
            vec![],
            vec![tool],
        );
        let mut builder = GameRegistry::builder();
        match builder.add(
            PackageSource::Compiled {
                crate_name: "p".into(),
            },
            package,
        ) {
            Ok(()) => accepted.push(field),
            Err(error) => {
                let message = error.to_string();
                assert!(
                    message.contains("test-tool") && message.contains(field),
                    "{message}"
                );
                assert_eq!(builder.build().games().count(), 0);
            }
        }
    }
    assert!(
        accepted.is_empty(),
        "accepted malformed fields: {accepted:?}"
    );
}

#[test]
fn install_id_sanitizing_and_uniqueness() {
    let store_ms = StoreId::new("microsoft-store").unwrap();
    let store_steam = StoreId::new("steam").unwrap();
    let store_epic = StoreId::new("epic").unwrap();

    // Products that are already valid id parts are kept as they are.
    assert_eq!(
        make_install_id(&store_steam, "489830").as_str(),
        "steam:489830"
    );
    assert_eq!(
        make_install_id(&StoreId::gog(), "1711230643").as_str(),
        "gog:1711230643"
    );

    // Anything else is sanitised and suffixed with a hash of the original.
    let hashed = |store: &StoreId, product: &str, prefix: &str| {
        let id = make_install_id(store, product);
        let (head, hash) = id.as_str().rsplit_once('-').unwrap();
        assert_eq!(head, prefix, "{id}");
        assert_eq!(hash.len(), 8, "{id}");
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
    };
    hashed(
        &store_ms,
        "ParadoxInteractive.ProjectTitus",
        "microsoft-store:paradoxinteractive-projecttitus",
    );
    hashed(
        &store_ms,
        "19886SeavenStudio.Brotato",
        "microsoft-store:19886seavenstudio-brotato",
    );
    hashed(&store_epic, "UE_5.6", "epic:ue_5-6");
    hashed(&store_epic, "Eel", "epic:eel");

    // Two products that sanitise alike must not share an id.
    assert_ne!(
        make_install_id(&store_epic, "A.B"),
        make_install_id(&store_epic, "a-b")
    );
    assert_ne!(
        make_install_id(&store_epic, "A.B"),
        make_install_id(&store_epic, "a.b")
    );

    // Hostile products never panic and always give a valid, bounded id.
    for product in [
        "",
        "_",
        "-",
        "_x",
        "...",
        "日本語",
        "a:b",
        &"é".repeat(200),
        &"_".repeat(90),
    ] {
        let id = make_install_id(&store_ms, product);
        assert!(id.as_str().len() <= agora_game_api::MAX_ID_LEN, "{id}");
    }

    // Long product id hash & truncation test
    let long_product = "A".repeat(80);
    let id_long = make_install_id(&store_steam, &long_product);
    assert!(id_long.as_str().len() <= agora_game_api::MAX_ID_LEN);
    assert!(id_long.as_str().starts_with("steam:a"));

    // Ensure two long products with same prefix but different ends produce distinct IDs
    let long1 = format!("{}1", "a".repeat(70));
    let long2 = format!("{}2", "a".repeat(70));
    assert_ne!(
        make_install_id(&store_steam, &long1),
        make_install_id(&store_steam, &long2)
    );

    // Uniqueness across sample products
    let sample_products = [
        ("microsoft-store", "ParadoxInteractive.ProjectTitus"),
        ("microsoft-store", "19886SeavenStudio.Brotato"),
        ("epic", "UE_5.6"),
        ("steam", "489830"),
        ("gog", "1711230643"),
        ("gog", "1162721350"),
    ];
    let mut seen = std::collections::HashSet::new();
    for (store, product) in sample_products {
        let id = make_install_id(&StoreId::new(store).unwrap(), product);
        assert!(seen.insert(id), "id must be unique across installs");
    }
}

#[test]
fn spike_machine_skyrim_steam_and_gog_identification() {
    let mut builder = GameRegistry::builder();
    let skyrim_def = GameDefinition {
        long_path_aware: false,
        snapshot: None,
        mo2_game_name: None,
        import_ids: Default::default(),
        session: Default::default(),
        id: GameId::new("skyrim-se").unwrap(),
        extends: None,
        name: "The Elder Scrolls V: Skyrim Special Edition".into(),
        stores: vec![
            StoreIdentifier {
                store: StoreId::steam(),
                product: "489830".into(),
                install_markers: Vec::new(),
            },
            StoreIdentifier {
                store: StoreId::gog(),
                product: "1711230643".into(),
                install_markers: Vec::new(),
            },
        ],
        version_sources: vec![
            VersionSource::Executable {
                path: RelPath::new("SkyrimSE.exe").unwrap(),
            },
            VersionSource::StoreRecord,
        ],
        deployment: DeploymentStrategy::VirtualFileSystem,
        content_rules: vec![],
        framework_ids: vec![],
        tool_ids: vec![],
        launch: None,
        user_files: vec![],
        save_paths: vec![],
        linked_archive_patterns: vec![],
        declared_writes: vec![],
        excluded_paths: vec![],
        load_orders: Vec::new(),
        runtime_files: Vec::new(),
        save_location: Vec::new(),
        ini_checks: Vec::new(),
        launch_alternatives: Vec::new(),
        content_layout: None,
        copy_patterns: Vec::new(),
    };

    builder
        .add(
            PackageSource::Compiled {
                crate_name: "skyrim".into(),
            },
            make_package("pkg", vec![skyrim_def], vec![], vec![]),
        )
        .unwrap();
    let registry = builder.build();

    let steam_install = DiscoveredInstall {
        store: StoreId::steam(),
        product: "489830".into(),
        name: "Skyrim Special Edition".into(),
        kind: InstallKind::BaseGame,
        parent_product: None,
        location: PathBuf::from("C:\\Games\\Steam\\Skyrim Special Edition"),
        store_version: None,
        store_build: Some("24914197".into()),
        executables: vec!["SkyrimSE.exe".into()],
        capabilities: InstallCapabilities {
            executables_readable: true,
            accepts_new_files: true,
            relocatable: true,
        },
        volume: None,
    };

    let gog_install = DiscoveredInstall {
        store: StoreId::gog(),
        product: "1711230643".into(),
        name: "Skyrim Special Edition GOG".into(),
        kind: InstallKind::BaseGame,
        parent_product: None,
        location: PathBuf::from("C:\\Games\\GOG\\Skyrim Special Edition"),
        store_version: Some("1.6.1179".into()),
        store_build: Some("57252778576965358".into()),
        executables: vec!["SkyrimSE.exe".into()],
        capabilities: InstallCapabilities {
            executables_readable: true,
            accepts_new_files: true,
            relocatable: true,
        },
        volume: None,
    };

    let gog_addon = DiscoveredInstall {
        store: StoreId::gog(),
        product: "1162721350".into(),
        name: "Anniversary Upgrade".into(),
        kind: InstallKind::AddOn,
        parent_product: Some("1711230643".into()),
        location: PathBuf::from("C:\\Games\\GOG\\Skyrim Special Edition"),
        store_version: None,
        store_build: None,
        executables: vec![],
        capabilities: InstallCapabilities {
            executables_readable: true,
            accepts_new_files: true,
            relocatable: true,
        },
        volume: None,
    };

    let report = DiscoveryReport {
        installs: vec![steam_install, gog_install, gog_addon],
        warnings: vec![],
    };

    let read_version = |path: &Path| -> Option<String> {
        let s = path.to_string_lossy();
        if s.contains("Steam") && s.ends_with("SkyrimSE.exe") {
            Some("1.6.1170.0".into())
        } else if s.contains("GOG") && s.ends_with("SkyrimSE.exe") {
            Some("1.6.1179.0".into())
        } else {
            None
        }
    };

    let inventory = identify_installs(&registry, &report, &read_version);
    assert_eq!(inventory.installs.len(), 2);
    assert!(inventory.unsupported.is_empty());

    let steam_identified = inventory
        .installs
        .iter()
        .find(|i| i.discovered.store == StoreId::steam())
        .unwrap();
    assert_eq!(steam_identified.add_ons.len(), 0);
    match &steam_identified.runtime {
        agora_core::game_registry::RuntimeResolution::Identified { runtime, source } => {
            assert_eq!(runtime.version, "1.6.1170.0");
            assert_eq!(runtime.build.as_deref(), Some("24914197"));
            assert_eq!(source, "executable");
        }
        _ => panic!("steam install should be identified"),
    }
    assert!(steam_identified.game_install().is_some());

    let gog_identified = inventory
        .installs
        .iter()
        .find(|i| i.discovered.store == StoreId::gog())
        .unwrap();
    assert_eq!(gog_identified.add_ons.len(), 1);
    assert_eq!(gog_identified.add_ons[0].product, "1162721350");
    match &gog_identified.runtime {
        agora_core::game_registry::RuntimeResolution::Identified { runtime, source } => {
            assert_eq!(runtime.version, "1.6.1179.0");
            assert_eq!(runtime.build.as_deref(), Some("57252778576965358"));
            assert_eq!(source, "executable");
        }
        _ => panic!("gog install should be identified"),
    }
    assert!(gog_identified.game_install().is_some());
}

#[test]
fn unreadable_executable_falls_back_to_store_record_and_nothing_usable_gives_unidentified() {
    let mut builder = GameRegistry::builder();
    let game = GameDefinition {
        long_path_aware: false,
        snapshot: None,
        mo2_game_name: None,
        import_ids: Default::default(),
        session: Default::default(),
        id: GameId::new("test-game").unwrap(),
        extends: None,
        name: "Test Game".into(),
        stores: vec![StoreIdentifier {
            store: StoreId::microsoft_store(),
            product: "prod1".into(),
            install_markers: Vec::new(),
        }],
        version_sources: vec![
            VersionSource::Executable {
                path: RelPath::new("game.exe").unwrap(),
            },
            VersionSource::StoreRecord,
        ],
        deployment: DeploymentStrategy::Redirect,
        content_rules: vec![],
        framework_ids: vec![],
        tool_ids: vec![],
        launch: None,
        user_files: vec![],
        save_paths: vec![],
        linked_archive_patterns: vec![],
        declared_writes: vec![],
        excluded_paths: vec![],
        load_orders: Vec::new(),
        runtime_files: Vec::new(),
        save_location: Vec::new(),
        ini_checks: Vec::new(),
        launch_alternatives: Vec::new(),
        content_layout: None,
        copy_patterns: Vec::new(),
    };
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "test".into(),
            },
            make_package("pkg", vec![game], vec![], vec![]),
        )
        .unwrap();
    let registry = builder.build();

    // 1. Fallback to store_record when executables unreadable
    let install_fallback = DiscoveredInstall {
        store: StoreId::microsoft_store(),
        product: "prod1".into(),
        name: "Game With Store Version".into(),
        kind: InstallKind::BaseGame,
        parent_product: None,
        location: PathBuf::from("C:\\XboxGames\\Test"),
        store_version: Some("2.0.0".into()),
        store_build: Some("build42".into()),
        executables: vec!["game.exe".into()],
        capabilities: InstallCapabilities {
            executables_readable: false, // unreadable MS Store style
            accepts_new_files: true,
            relocatable: false,
        },
        volume: None,
    };

    let report = DiscoveryReport {
        installs: vec![install_fallback],
        warnings: vec![],
    };

    let read_version = |_p: &Path| -> Option<String> { None };
    let inventory = identify_installs(&registry, &report, &read_version);
    assert_eq!(inventory.installs.len(), 1);
    match &inventory.installs[0].runtime {
        agora_core::game_registry::RuntimeResolution::Identified { runtime, source } => {
            assert_eq!(runtime.version, "2.0.0");
            assert_eq!(runtime.build.as_deref(), Some("build42"));
            assert_eq!(source, "store_record");
        }
        _ => panic!("should identify from store_record"),
    }

    // 2. Nothing usable -> Unidentified with one reason per source
    let install_empty = DiscoveredInstall {
        store: StoreId::microsoft_store(),
        product: "prod1".into(),
        name: "Game With No Version".into(),
        kind: InstallKind::BaseGame,
        parent_product: None,
        location: PathBuf::from("C:\\XboxGames\\Test"),
        store_version: None,
        store_build: None,
        executables: vec!["game.exe".into()],
        capabilities: InstallCapabilities {
            executables_readable: false,
            accepts_new_files: true,
            relocatable: false,
        },
        volume: None,
    };

    let report_empty = DiscoveryReport {
        installs: vec![install_empty],
        warnings: vec![],
    };

    let inventory_empty = identify_installs(&registry, &report_empty, &read_version);
    assert_eq!(inventory_empty.installs.len(), 1);
    match &inventory_empty.installs[0].runtime {
        agora_core::game_registry::RuntimeResolution::Unidentified { reasons } => {
            assert_eq!(reasons.len(), 2);
            assert!(reasons[0].contains("executables not readable"));
            assert!(reasons[1].contains("store record missing version"));
        }
        _ => panic!("should be unidentified"),
    }
    assert!(inventory_empty.installs[0].game_install().is_none());
}

#[test]
fn escaping_executable_path_cannot_reach_a_definition() {
    // `RelPath` is checked on construction and on deserialization, so neither a
    // compiled package nor a JSON one can name a version source outside the
    // install; `identify_installs` only ever joins a checked relative path.
    for path in [
        "../x.exe",
        "game/../../x.exe",
        "C:/Windows/x.exe",
        "/bin/x",
        r"\\server\x.exe",
    ] {
        let json = serde_json::json!({"kind": "executable", "path": path});
        assert!(
            serde_json::from_value::<VersionSource>(json).is_err(),
            "{path} must not deserialize"
        );
    }
}

#[test]
fn unsupported_base_games_are_listed_addons_and_tools_are_not() {
    let mut builder = GameRegistry::builder();
    let game = dummy_game("known-game", vec![("steam", "100")]);
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "p".into(),
            },
            make_package("pkg", vec![game], vec![], vec![]),
        )
        .unwrap();
    let registry = builder.build();

    let known_base = DiscoveredInstall {
        store: StoreId::steam(),
        product: "100".into(),
        name: "Known Game".into(),
        kind: InstallKind::BaseGame,
        parent_product: None,
        location: PathBuf::from("C:\\Games\\Known"),
        store_version: Some("1.0".into()),
        store_build: None,
        executables: vec![],
        capabilities: InstallCapabilities {
            executables_readable: true,
            accepts_new_files: true,
            relocatable: true,
        },
        volume: None,
    };

    let unknown_base = DiscoveredInstall {
        store: StoreId::steam(),
        product: "999".into(),
        name: "Unknown Base Game".into(),
        kind: InstallKind::BaseGame,
        parent_product: None,
        location: PathBuf::from("C:\\Games\\Unknown"),
        store_version: Some("1.0".into()),
        store_build: None,
        executables: vec![],
        capabilities: InstallCapabilities {
            executables_readable: true,
            accepts_new_files: true,
            relocatable: true,
        },
        volume: None,
    };

    let unknown_addon = DiscoveredInstall {
        store: StoreId::steam(),
        product: "998".into(),
        name: "Unknown DLC".into(),
        kind: InstallKind::AddOn,
        parent_product: Some("999".into()),
        location: PathBuf::from("C:\\Games\\Unknown\\DLC"),
        store_version: None,
        store_build: None,
        executables: vec![],
        capabilities: InstallCapabilities {
            executables_readable: true,
            accepts_new_files: true,
            relocatable: true,
        },
        volume: None,
    };

    let tool = DiscoveredInstall {
        store: StoreId::steam(),
        product: "997".into(),
        name: "Proton".into(),
        kind: InstallKind::Tool,
        parent_product: None,
        location: PathBuf::from("C:\\Tools\\Proton"),
        store_version: None,
        store_build: None,
        executables: vec![],
        capabilities: InstallCapabilities {
            executables_readable: true,
            accepts_new_files: true,
            relocatable: true,
        },
        volume: None,
    };

    let report = DiscoveryReport {
        installs: vec![known_base, unknown_base, unknown_addon, tool],
        warnings: vec![],
    };

    let read_version = |_p: &Path| -> Option<String> { None };
    let inventory = identify_installs(&registry, &report, &read_version);

    assert_eq!(inventory.installs.len(), 1);
    assert_eq!(inventory.installs[0].discovered.product, "100");

    assert_eq!(inventory.unsupported.len(), 1);
    assert_eq!(inventory.unsupported[0].product, "999");
    assert_eq!(inventory.unsupported[0].name, "Unknown Base Game");
}

#[test]
fn a_package_whose_second_game_conflicts_registers_none_of_its_games() {
    let mut builder = GameRegistry::builder();
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "first".into(),
            },
            make_package(
                "first",
                vec![dummy_game("taken", vec![("steam", "1")])],
                vec![],
                vec![],
            ),
        )
        .unwrap();
    let err = builder
        .add(
            PackageSource::Plugin {
                plugin_id: "community".into(),
            },
            make_package(
                "community",
                vec![
                    dummy_game("fresh", vec![("gog", "9")]),
                    dummy_game("squatter", vec![("steam", "1")]),
                ],
                vec![],
                vec![],
            ),
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GameRegistryError::StoreProductAlreadyClaimed { ref claimed_by, .. } if claimed_by.as_str() == "taken"
    ));
    let reg = builder.build();
    let ids: Vec<_> = reg.games().map(|g| g.id.as_str().to_string()).collect();
    assert_eq!(ids, ["taken"]);
    assert!(reg.game_for_store_product(&StoreId::gog(), "9").is_none());
}

#[test]
fn an_add_on_from_another_store_does_not_attach() {
    let mut builder = GameRegistry::builder();
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "p".into(),
            },
            make_package(
                "p",
                vec![dummy_game("g", vec![("steam", "42")])],
                vec![],
                vec![],
            ),
        )
        .unwrap();
    let registry = builder.build();
    let install = |store: StoreId, product: &str, kind: InstallKind, parent: Option<&str>| {
        DiscoveredInstall {
            store,
            product: product.into(),
            name: product.into(),
            kind,
            parent_product: parent.map(Into::into),
            location: PathBuf::from("games"),
            store_version: Some("1".into()),
            store_build: None,
            executables: vec![],
            capabilities: InstallCapabilities {
                executables_readable: true,
                accepts_new_files: true,
                relocatable: true,
            },
            volume: None,
        }
    };
    let report = DiscoveryReport {
        installs: vec![
            install(StoreId::steam(), "42", InstallKind::BaseGame, None),
            install(StoreId::steam(), "43", InstallKind::AddOn, Some("42")),
            install(StoreId::gog(), "44", InstallKind::AddOn, Some("42")),
        ],
        warnings: vec![],
    };
    let inventory = identify_installs(&registry, &report, &|_| None);
    assert_eq!(inventory.installs.len(), 1);
    let add_ons: Vec<_> = inventory.installs[0]
        .add_ons
        .iter()
        .map(|a| a.product.as_str())
        .collect();
    assert_eq!(add_ons, ["43"]);
    assert!(inventory.installs[0]
        .game_install()
        .unwrap()
        .volume
        .is_none());
}

#[test]
fn a_registry_without_instance_services_says_so() {
    let error = match GameRegistry::empty().instance_backend() {
        Ok(_) => panic!("no package provides instances"),
        Err(error) => error,
    };
    assert_eq!(error.code(), "ERR_NO_GAME_PACKAGE");
}

#[test]
fn a_refused_compiled_package_attaches_no_services() {
    struct Loud;
    impl agora_core::game_hooks::CompiledServices for Loud {
        fn recover_at_startup(&self, _: &agora_core::ctx::CoreContext) -> Vec<String> {
            vec!["ran".into()]
        }
    }
    let mut builder = GameRegistry::builder();
    builder
        .add_compiled(
            "first",
            make_package("first", vec![dummy_game("same", vec![])], vec![], vec![]),
            Arc::new(Loud),
        )
        .unwrap();
    assert!(builder
        .add_compiled(
            "second",
            make_package("second", vec![dummy_game("same", vec![])], vec![], vec![]),
            Arc::new(Loud),
        )
        .is_err());
    let registry = builder.build();
    let tmp = tempfile::tempdir().unwrap();
    let ctx = agora_core::ctx::CoreContext::for_testing(tmp.path().to_path_buf());
    assert_eq!(registry.recover_at_startup(&ctx), ["ran"]);
}

fn game_with_ini_check(check: IniCheck) -> GameDefinition {
    let mut game = dummy_game("game", vec![("steam", "100")]);
    game.user_files = vec![UserFileMapping::new(
        GamePath::UserData {
            location: UserDataLocation::Documents,
            path: RelPath::new("My Games/Game/Game.ini").unwrap(),
        },
        RelPath::new("user/Game.ini").unwrap(),
        UserFileStrategy::JournaledSwap,
    )];
    game.ini_checks = vec![check];
    game
}

fn an_ini_check(file: &str, expect: Option<&str>) -> IniCheck {
    IniCheck {
        file: file.into(),
        section: "General".into(),
        key: "uGridsToLoad".into(),
        default: Some("5".into()),
        expect: expect.map(str::to_string),
        one_of: Vec::new(),
        odd: expect.is_some(),
        at_least: None,
        at_least_from: None,
        message: "The value is {value}.".into(),
        source: "https://example.invalid/rule".into(),
    }
}

#[test]
fn an_ini_check_naming_a_file_the_game_does_not_keep_is_refused() {
    let mut builder = GameRegistry::builder();
    let err = builder
        .add(
            PackageSource::Compiled {
                crate_name: "test".into(),
            },
            make_package(
                "pkg",
                vec![game_with_ini_check(an_ini_check(
                    "user/Other.ini",
                    Some("5"),
                ))],
                vec![],
                vec![],
            ),
        )
        .unwrap_err();
    assert!(
        matches!(err, GameRegistryError::InvalidIniCheck { .. }),
        "{err:?}"
    );
}

#[test]
fn an_ini_check_with_no_condition_is_refused() {
    let mut builder = GameRegistry::builder();
    let err = builder
        .add(
            PackageSource::Compiled {
                crate_name: "test".into(),
            },
            make_package(
                "pkg",
                vec![game_with_ini_check(an_ini_check("user/Game.ini", None))],
                vec![],
                vec![],
            ),
        )
        .unwrap_err();
    assert!(
        matches!(err, GameRegistryError::InvalidIniCheck { .. }),
        "{err:?}"
    );
}

#[test]
fn an_import_id_claimed_by_two_games_is_refused() {
    let mut first = dummy_game("import-game-a", vec![]);
    first.import_ids.insert("vortex".into(), "shared-id".into());
    let mut second = dummy_game("import-game-b", vec![]);
    second
        .import_ids
        .insert("vortex".into(), "shared-id".into());
    let mut builder = GameRegistry::builder();
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "first".into(),
            },
            make_package("import-first", vec![first], vec![], vec![]),
        )
        .expect("the first game registers");
    let err = builder
        .add(
            PackageSource::Compiled {
                crate_name: "second".into(),
            },
            make_package("import-second", vec![second], vec![], vec![]),
        )
        .unwrap_err();
    assert!(
        matches!(err, GameRegistryError::ImportIdAlreadyClaimed { .. }),
        "{err:?}"
    );
}

#[test]
fn an_empty_import_id_is_refused() {
    let mut game = dummy_game("import-empty", vec![]);
    game.import_ids.insert("vortex".into(), " ".into());
    let mut builder = GameRegistry::builder();
    let err = builder
        .add(
            PackageSource::Compiled {
                crate_name: "test".into(),
            },
            make_package("import-empty-pkg", vec![game], vec![], vec![]),
        )
        .unwrap_err();
    assert!(
        matches!(err, GameRegistryError::InvalidImportId { .. }),
        "{err:?}"
    );
}

#[test]
fn the_repo_skyrim_package_keeps_its_vortex_import_id() {
    use agora_core::game_registry::inherit::{self, PackageInput};
    use serde_json::Value;

    let packages = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/official");
    let read = |relative: &str| -> Value {
        let path = packages.join(relative);
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the package file is read"))
            .expect("the package file is JSON")
    };
    let input = |plugin: &str, relative: &str| PackageInput {
        source: PackageSource::Plugin {
            plugin_id: plugin.to_string(),
        },
        blocked: false,
        label: format!("Plugin {plugin}, game package {relative}"),
        json: read(relative),
    };
    let inputs = vec![
        input(
            "agora.creation-engine",
            "creation-engine/games/package.json",
        ),
        input("agora.skyrim-se", "skyrim-se/games/package.json"),
    ];
    let (resolved, warnings) = inherit::resolve(inputs);
    assert!(warnings.is_empty(), "{warnings:?}");
    let skyrim = resolved
        .iter()
        .find(|package| {
            package
                .definition
                .games
                .iter()
                .any(|game| game.id.as_str() == "skyrim-se")
        })
        .expect("the Skyrim package resolves");
    let game = skyrim
        .definition
        .games
        .iter()
        .find(|game| game.id.as_str() == "skyrim-se")
        .unwrap();
    assert_eq!(
        game.import_ids.get("vortex").map(String::as_str),
        Some("skyrimse")
    );
}

// -- declared snapshot scope (MASTER_SPEC §32.7) -------------------------------------------------

/// A package that declares a snapshot scope, valid or not.
struct ScopePackage {
    definition: PackageDefinition,
}

impl GamePackage for ScopePackage {
    fn definition(&self) -> &PackageDefinition {
        &self.definition
    }
}

/// A scope built field by field, so a test can declare something the checked constructor refuses.
fn scope(tracked: &[&str]) -> agora_game_api::SnapshotScope {
    agora_game_api::SnapshotScope {
        tracked: tracked
            .iter()
            .map(|folder| RelPath::new(*folder).unwrap())
            .collect(),
        prelaunch: None,
    }
}

fn register_with_scope(scope: agora_game_api::SnapshotScope) -> Result<(), GameRegistryError> {
    let mut builder = GameRegistry::builder();
    let mut game = dummy_game("scope-game", vec![]);
    game.snapshot = Some(scope);
    let definition = PackageDefinition {
        id: "test.scope".into(),
        version: semver::Version::new(0, 1, 0),
        api_range: semver::VersionReq::parse(">=0.1, <0.2").unwrap(),
        parents: vec![],
        game_templates: BTreeMap::new(),
        behaviours: None,
        games: vec![game],
        frameworks: vec![],
        tools: vec![],
    };
    builder.add(
        PackageSource::Compiled {
            crate_name: "test".into(),
        },
        Arc::new(ScopePackage { definition }),
    )
}

#[test]
fn a_package_declaring_the_instance_root_as_a_snapshot_folder_is_refused_at_load() {
    let refused = register_with_scope(scope(&["mods", ""]))
        .expect_err("the instance root is not a folder a snapshot can own");
    assert!(
        matches!(refused, GameRegistryError::InvalidSnapshotScope { .. }),
        "{refused:?}"
    );
    assert!(refused.to_string().contains("instance root"), "{refused}");
}

#[test]
fn a_package_declaring_no_snapshot_folder_is_refused_at_load() {
    let refused =
        register_with_scope(scope(&[])).expect_err("an empty declaration captures nothing");
    assert!(
        matches!(refused, GameRegistryError::InvalidSnapshotScope { .. }),
        "{refused:?}"
    );
}

#[test]
fn a_package_declaring_a_folder_that_leaves_the_instance_cannot_even_build_one() {
    // `..`, an absolute path and a drive letter are refused when the value is read, so a package
    // cannot hand one to the registry in the first place.
    for listed in ["..", "../elsewhere", "/etc", "D:/elsewhere"] {
        assert!(
            agora_game_api::SnapshotScope::declared(&[listed], None).is_err(),
            "'{listed}' must be refused"
        );
    }
}
