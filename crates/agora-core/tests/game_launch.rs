use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::time::Duration;

use agora_core::app_paths::AppPaths;
use agora_core::game_base::{build_base, BaseMode, BuildOptions};
use agora_core::game_discovery::{DiscoveredInstall, InstallCapabilities};
#[cfg(windows)]
use agora_core::game_launch::{launch, processes_running_from, wait_for_exit};
use agora_core::game_launch::{prepare_base_launch, resolve_recipe, LaunchError, LaunchRoots};
use agora_core::game_registry::{IdentifiedInstall, RuntimeResolution};
use agora_core::test_seams::TestSeams;
use agora_game_api::{
    DeploymentStrategy, GameDefinition, GameId, GamePath, InstallId, InstallKind, LaunchRecipe,
    LaunchValue, RelPath, RuntimeIdentity, StoreId, StoreIdentifier, UserDataLocation,
};
use tempfile::TempDir;

fn make_test_definition(recipe: Option<LaunchRecipe>) -> GameDefinition {
    GameDefinition {
        long_path_aware: false,
        snapshot: None,
        mo2_game_name: None,
        import_ids: Default::default(),
        session: Default::default(),
        id: GameId::new("test-game").unwrap(),
        extends: None,
        name: "Test Game".into(),
        stores: vec![
            StoreIdentifier {
                store: StoreId::new("steam").unwrap(),
                product: "489830".into(),
                install_markers: Vec::new(),
            },
            StoreIdentifier {
                store: StoreId::new("gog").unwrap(),
                product: "1711230643".into(),
                install_markers: Vec::new(),
            },
        ],
        version_sources: vec![],
        deployment: DeploymentStrategy::VirtualFileSystem,
        content_rules: vec![],
        framework_ids: vec![],
        tool_ids: vec![],
        launch: recipe,
        user_files: vec![],
        save_paths: vec![],
        linked_archive_patterns: vec!["Data/*.bsa".into()],
        declared_writes: vec!["d3dx9_42.log".into()],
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

fn make_test_install(install_dir: &Path, runtime: RuntimeIdentity) -> IdentifiedInstall {
    let install_id = InstallId::new(format!("{}:{}", runtime.store, runtime.game)).unwrap();
    let discovered = DiscoveredInstall {
        store: runtime.store.clone(),
        product: "489830".into(),
        name: "Test Game".into(),
        kind: InstallKind::BaseGame,
        parent_product: None,
        location: install_dir.to_path_buf(),
        store_version: Some(runtime.version.clone()),
        store_build: runtime.build.clone(),
        executables: vec!["Game.exe".into()],
        capabilities: InstallCapabilities {
            executables_readable: true,
            accepts_new_files: true,
            relocatable: true,
        },
        volume: None,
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

#[test]
fn steam_wrap_checks_the_pinned_source_before_recording_a_launch() {
    use agora_core::game_discovery::custom_folders;
    use agora_core::game_wrap::{self, LaunchPlatform, WrapError};
    use agora_game_api::{GamePackage, PackageDefinition};
    use std::sync::{Arc, Mutex};

    struct TestPackage(PackageDefinition);
    impl GamePackage for TestPackage {
        fn definition(&self) -> &PackageDefinition {
            &self.0
        }
    }
    struct FakeSteam {
        root: PathBuf,
        home: PathBuf,
        urls: Mutex<Vec<String>>,
    }
    impl game_wrap::SteamLauncher for FakeSteam {
        fn start(&self, url: &str) -> std::io::Result<()> {
            self.urls.lock().unwrap().push(url.to_owned());
            Ok(())
        }

        fn describe(&self) -> String {
            "fake steam".into()
        }

        fn steam_roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }

        fn home(&self) -> Option<PathBuf> {
            Some(self.home.clone())
        }
    }

    let tmp = TempDir::new().unwrap();
    let mut def = make_test_definition(Some(LaunchRecipe {
        executable: GamePath::Runtime {
            path: RelPath::new("Game.exe").unwrap(),
        },
        arguments: Vec::new(),
        environment: BTreeMap::new(),
        working_directory: GamePath::Runtime {
            path: RelPath::default(),
        },
    }));
    def.version_sources
        .push(agora_game_api::VersionSource::Executable {
            path: RelPath::new("Game.exe").unwrap(),
        });
    let mut games = agora_core::game_registry::GameRegistry::builder();
    games
        .add(
            agora_core::game_registry::PackageSource::Compiled {
                crate_name: "test-launch".into(),
            },
            Arc::new(TestPackage(PackageDefinition {
                id: "test.launch".into(),
                version: semver::Version::new(0, 1, 0),
                api_range: semver::VersionReq::parse(">=0.1, <0.2").unwrap(),
                parents: Vec::new(),
                game_templates: BTreeMap::new(),
                behaviours: None,
                games: vec![def.clone()],
                frameworks: Vec::new(),
                tools: Vec::new(),
            })),
        )
        .unwrap();
    let clock = Arc::new(agora_core::ctx::TestClock::new(std::time::UNIX_EPOCH));
    let ctx = agora_core::ctx::CoreContext::for_testing(tmp.path().join("data"))
        .with_games(Arc::new(games.build()))
        .with_clock(clock.clone());
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let library = tmp.path().join("snap/steam/common/.local/share/Steam");
    let create = |store: &str, pinned: bool| {
        let install_dir = if store == "direct" {
            library.join("steamapps/common/Stock Game")
        } else {
            tmp.path().join(store).join("Stock Game")
        };
        std::fs::create_dir_all(&install_dir).unwrap();
        std::fs::write(install_dir.join("Game.exe"), b"game").unwrap();
        let mut install = make_test_install(
            &install_dir,
            RuntimeIdentity {
                game: def.id.clone(),
                store: StoreId::new(store).unwrap(),
                version: "1.0.0".into(),
                build: None,
            },
        );
        if store == "folder" {
            if pinned {
                custom_folders::add_folder(&ctx.paths, &ctx.games, install_dir.to_str().unwrap())
                    .unwrap();
            }
            let (mut folders, warnings) = custom_folders::discover_folders(&ctx.paths);
            assert!(warnings.is_empty());
            assert_eq!(folders.len(), 1);
            install.discovered = folders.pop().unwrap();
            install.install_id = agora_core::game_registry::make_install_id(
                &install.discovered.store,
                &install.discovered.product,
            );
        }
        install.discovered.capabilities.relocatable = pinned;
        agora_core::game_instance::create(
            &ctx,
            &install,
            &def,
            if pinned { store } else { "unpinned-folder" },
            None,
            BaseMode::Copied,
            &|_| {},
        )
        .unwrap()
        .instance_id
    };

    let launcher = FakeSteam {
        root: tmp.path().join(".local/share/Steam"),
        home: tmp.path().to_path_buf(),
        urls: Mutex::default(),
    };
    std::fs::create_dir_all(&launcher.root).unwrap();
    std::fs::write(launcher.root.join("steam.sh"), b"Steam bootstrap").unwrap();
    let folder = create("folder", true);
    assert!(matches!(
        game_wrap::start_via_steam_with(&ctx, &folder, &launcher, false),
        Err(WrapError::NotSteam(_))
    ));
    assert!(matches!(
        game_wrap::dispatch_launch_with(
            &ctx,
            &folder,
            LaunchPlatform::Linux,
            &launcher,
            false,
            false,
            false,
            false,
        ),
        Err(WrapError::NotSteam(_))
    ));
    assert!(!ctx.paths.pending_launch_path().exists());
    assert!(launcher.urls.lock().unwrap().is_empty());

    let install = tmp.path().join("folder").join("Stock Game");
    let file = launcher.root.join("userdata/123/config/shortcuts.vdf");
    write_shortcuts(&file, &install, &[(0x89abcdef, "Wrong game", "Other.exe")]);
    assert!(matches!(
        game_wrap::start_via_steam_with(&ctx, &folder, &launcher, false),
        Err(WrapError::NotSteam(_))
    ));
    #[cfg(target_os = "linux")]
    {
        write_shortcuts(&file, &install, &[(0x89abcdef, "Wrong case", "game.exe")]);
        assert!(matches!(
            game_wrap::start_via_steam_with(&ctx, &folder, &launcher, false),
            Err(WrapError::NotSteam(_))
        ));
    }
    write_shortcuts(&file, &install, &[(0x89abcdef, "A shortcut", "Game.exe")]);
    let status = game_wrap::start_via_steam_with(&ctx, &folder, &launcher, true).unwrap();
    assert_eq!(status.app_id, "2309737967");
    assert_eq!(
        status.configured.as_deref(),
        Some("agora games wrap %command%")
    );
    assert!(status.wrapper_present);
    assert_eq!(status.files.as_slice(), std::slice::from_ref(&file));
    assert_eq!(
        launcher.urls.lock().unwrap().pop().as_deref(),
        Some("steam://rungameid/9920249030628081664")
    );
    let pending = game_wrap::take_pending(&ctx).unwrap();
    assert_eq!(pending.instance_id, folder);
    assert!(pending.plain);
    assert_eq!(
        pending.route,
        game_wrap::PendingRoute::Shortcut {
            app_id: 0x89abcdef,
            steam_root: launcher.root.clone(),
        }
    );
    let unpinned = create("folder", false);
    let status = game_wrap::start_via_steam_with(&ctx, &unpinned, &launcher, false).unwrap();
    assert_eq!(status.app_id, "2309737967");
    assert_eq!(game_wrap::take_pending(&ctx).unwrap().instance_id, unpinned);
    launcher.urls.lock().unwrap().clear();

    write_shortcuts(
        &file,
        &install,
        &[
            (0x89abcdef, "A shortcut", "Game.exe"),
            (0x89abcdee, "Another shortcut", "Game.exe"),
        ],
    );
    let error = game_wrap::start_via_steam_with(&ctx, &folder, &launcher, false)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("A shortcut") && error.contains("Another shortcut"),
        "{error}"
    );
    write_shortcuts(&file, &install, &[(0x89abcdef, "A shortcut", "Game.exe")]);
    let other = launcher.root.join("userdata/456/config/shortcuts.vdf");
    write_shortcuts(
        &other,
        &install,
        &[(0x89abcdee, "Other account", "Game.exe")],
    );
    let error = game_wrap::start_via_steam_with(&ctx, &folder, &launcher, false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("123") && error.contains("456"), "{error}");
    assert!(!ctx.paths.pending_launch_path().exists());
    assert!(launcher.urls.lock().unwrap().is_empty());

    // An explicit launcher choice arms the folder independently of Steam's ambiguous state.
    let expiry =
        game_wrap::arm_launcher_launch(&ctx, &folder, LaunchPlatform::Linux, true, false, true)
            .unwrap();
    assert_eq!(expiry, 120_000);
    let pending = game_wrap::take_pending(&ctx).unwrap();
    assert_eq!(pending.instance_id, folder);
    assert_eq!(pending.route, game_wrap::PendingRoute::Launcher);
    assert!(pending.plain);
    assert!(pending.skip_redirected);
    game_wrap::arm_launcher_launch(&ctx, &folder, LaunchPlatform::Linux, false, false, false)
        .unwrap();
    clock.advance(game_wrap::PENDING_WINDOW + std::time::Duration::from_secs(1));
    assert!(game_wrap::take_pending(&ctx).is_none());

    let steam = create("steam", true);
    let game_wrap::PlatformLaunch::Steam(status) = game_wrap::dispatch_launch_with(
        &ctx,
        &steam,
        LaunchPlatform::Linux,
        &launcher,
        true,
        false,
        false,
        true,
    )
    .unwrap() else {
        panic!("expected a Steam hand-off")
    };
    assert_eq!(status.app_id, "489830");
    assert_eq!(*launcher.urls.lock().unwrap(), ["steam://rungameid/489830"]);
    let pending = game_wrap::take_pending(&ctx).unwrap();
    assert_eq!(pending.instance_id, steam);
    assert!(pending.plain);
    assert!(pending.skip_redirected);

    for (layout, package) in [
        ("snap/steam/123/.local/share/Steam", "Snap"),
        (
            ".var/app/com.valvesoftware.Steam/.local/share/Steam",
            "Flatpak",
        ),
    ] {
        let sandbox = FakeSteam {
            root: tmp.path().join(layout),
            home: tmp.path().to_path_buf(),
            urls: Mutex::default(),
        };
        std::fs::create_dir_all(&sandbox.root).unwrap();
        std::fs::write(sandbox.root.join("steam.sh"), b"Steam bootstrap").unwrap();
        for plain in [false, true] {
            let error = game_wrap::dispatch_launch_with(
                &ctx,
                &steam,
                LaunchPlatform::Linux,
                &sandbox,
                plain,
                false,
                false,
                false,
            )
            .unwrap_err();
            assert_eq!(error.code().unwrap().as_str(), "ERR_STEAM_SANDBOXED");
            let message = error.to_string();
            assert!(
                message.starts_with(&format!(
                    "Your mods won't load: this Steam is the {package} version"
                )),
                "{message}"
            );
            assert!(
                message.contains("steam-installer package from apt, not the Snap"),
                "the refusal names the concrete package, for both frontends: {message}"
            );
            assert!(
                !message.contains("--without-mods") && !message.contains("agora "),
                "the desktop app shows this too: {message}"
            );
            assert!(sandbox.urls.lock().unwrap().is_empty());
            assert!(game_wrap::take_pending(&ctx).is_none());
        }

        let shortcut = sandbox.root.join("userdata/123/config/shortcuts.vdf");
        write_shortcuts(
            &shortcut,
            &install,
            &[(0x89abcdef, "A shortcut", "Game.exe")],
        );
        let error = game_wrap::start_via_steam_with(&ctx, &folder, &sandbox, false).unwrap_err();
        assert_eq!(error.code().unwrap().as_str(), "ERR_STEAM_SANDBOXED");
        assert!(sandbox.urls.lock().unwrap().is_empty());
        assert!(game_wrap::take_pending(&ctx).is_none());

        game_wrap::arm_launcher_launch(&ctx, &folder, LaunchPlatform::Linux, false, false, false)
            .unwrap();
        assert_eq!(
            game_wrap::take_pending(&ctx).unwrap().route,
            game_wrap::PendingRoute::Launcher
        );
        assert!(sandbox.urls.lock().unwrap().is_empty());

        let game_wrap::PlatformLaunch::Steam(status) = game_wrap::dispatch_launch_with(
            &ctx,
            &steam,
            LaunchPlatform::Linux,
            &sandbox,
            false,
            true,
            false,
            false,
        )
        .unwrap() else {
            panic!("expected a Steam hand-off")
        };
        assert_eq!(
            status.handoff_warning(),
            Some("Starting through Steam. Your mods are not loaded.")
        );
        assert_eq!(*sandbox.urls.lock().unwrap(), ["steam://rungameid/489830"]);
        assert!(game_wrap::take_pending(&ctx).unwrap().without_mods);
    }

    let unreadable = FakeSteam {
        root: tmp.path().join("missing-steam-root"),
        home: tmp.path().to_path_buf(),
        urls: Mutex::default(),
    };
    let error = game_wrap::start_via_steam_with(&ctx, &steam, &unreadable, false).unwrap_err();
    assert_eq!(error.code().unwrap().as_str(), "ERR_STEAM_SANDBOXED");
    assert!(error.to_string().contains("could not verify"));
    assert!(unreadable.urls.lock().unwrap().is_empty());
    assert!(game_wrap::take_pending(&ctx).is_none());

    use agora_core::game_discovery::{self, steam::roots};

    let direct = create("direct", true);
    let install = library.join("steamapps/common/Stock Game");
    custom_folders::add_folder(&ctx.paths, &ctx.games, install.to_str().unwrap()).unwrap();
    let invalid = tmp.path().join("not-steam");
    std::fs::create_dir_all(invalid.join("config")).unwrap();
    assert!(roots::connect(&ctx.paths, &invalid).is_err());

    let steamapps = launcher.root.join("steamapps");
    std::fs::create_dir_all(&steamapps).unwrap();
    std::fs::create_dir_all(launcher.root.join("config")).unwrap();
    let library_path = library.to_string_lossy().replace('\\', "\\\\");
    std::fs::write(
        steamapps.join("libraryfolders.vdf"),
        format!(r#""libraryfolders" {{ "1" {{ "path" "{library_path}" }} }}"#),
    )
    .unwrap();
    std::fs::write(
        library.join("steamapps/appmanifest_4250000042.acf"),
        r#""AppState" { "appid" "4250000042" "name" "Stock Game" "StateFlags" "4" "installdir" "Stock Game" }"#,
    )
    .unwrap();
    std::fs::remove_file(&other).unwrap();
    let other_config = other.parent().unwrap();
    std::fs::remove_dir(other_config).unwrap();
    std::fs::remove_dir(other_config.parent().unwrap()).unwrap();
    std::fs::write(
        file.with_file_name("localconfig.vdf"),
        r#""UserLocalConfigStore" { "apps" { "4250000042" { "LaunchOptions" "agora games wrap %command%" } } }"#,
    )
    .unwrap();
    roots::connect(&ctx.paths, &launcher.root).unwrap();
    assert!(roots::status(&ctx.paths)
        .unwrap()
        .iter()
        .any(|root| { root.source == roots::RootSource::Connected && root.valid }));
    let detector = game_discovery::volume::VolumeDetector::new();
    let fixture = game_discovery::steam::SteamAdapter::discover_from(&launcher.root, &detector);
    assert_eq!(fixture.installs.len(), 1, "{:?}", fixture.warnings);
    let inventory = game_discovery::discover_with_folders(&ctx.paths);
    let stock: Vec<_> = inventory
        .installs
        .iter()
        .filter(|entry| {
            entry.name == "Stock Game"
                && agora_core::game_user_files::paths_eq_exact(
                    &entry.location.canonicalize().unwrap(),
                    &install.canonicalize().unwrap(),
                )
        })
        .collect();
    assert_eq!(stock.len(), 1);
    assert_eq!(stock[0].store, StoreId::steam());
    let connected_launcher = FakeSteam {
        root: invalid,
        home: tmp.path().to_path_buf(),
        urls: Mutex::default(),
    };
    assert_eq!(
        game_wrap::start_via_steam_with(&ctx, &folder, &connected_launcher, false)
            .unwrap()
            .app_id,
        "2309737967"
    );
    assert_eq!(game_wrap::take_pending(&ctx).unwrap().instance_id, folder);
    let status = game_wrap::launch_status(&ctx, &direct).unwrap();
    assert_eq!(status.app_id, "4250000042");
    assert!(status.wrapper_present);
    connected_launcher.urls.lock().unwrap().clear();
    game_wrap::start_via_steam_with(&ctx, &direct, &connected_launcher, false).unwrap();
    assert_eq!(
        *connected_launcher.urls.lock().unwrap(),
        ["steam://rungameid/4250000042"]
    );
    assert_eq!(
        game_wrap::take_pending(&ctx).unwrap().route,
        game_wrap::PendingRoute::Steam
    );

    let snap = FakeSteam {
        root: library.clone(),
        home: tmp.path().to_path_buf(),
        urls: Mutex::default(),
    };
    for also_snap_client in [false, true] {
        if also_snap_client {
            std::fs::write(snap.root.join("steam.sh"), b"Steam bootstrap").unwrap();
            std::fs::copy(
                steamapps.join("libraryfolders.vdf"),
                snap.root.join("steamapps/libraryfolders.vdf"),
            )
            .unwrap();
        }
        let status = game_wrap::start_via_steam_with(&ctx, &direct, &snap, false).unwrap();
        assert_eq!(status.sandbox_warning, None);
        assert!(status.wrapper_present);
        assert_eq!(status.files.len(), 1);
        assert!(agora_core::game_user_files::paths_eq_exact(
            &status.files[0].canonicalize().unwrap(),
            &file
                .with_file_name("localconfig.vdf")
                .canonicalize()
                .unwrap(),
        ));
        assert_eq!(
            snap.urls.lock().unwrap().pop().as_deref(),
            Some("steam://rungameid/4250000042")
        );
        assert!(game_wrap::take_pending(&ctx).is_some());
    }

    roots::disconnect(&ctx.paths, &launcher.root).unwrap();
    let flatpak = FakeSteam {
        root: tmp
            .path()
            .join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
        home: tmp.path().to_path_buf(),
        urls: Mutex::default(),
    };
    std::fs::create_dir_all(flatpak.root.join("config")).unwrap();
    std::fs::copy(
        steamapps.join("libraryfolders.vdf"),
        flatpak.root.join("config/libraryfolders.vdf"),
    )
    .unwrap();
    for (sandbox, package) in [(&snap, "Snap"), (&flatpak, "Flatpak")] {
        let error = game_wrap::start_via_steam_with(&ctx, &direct, sandbox, false).unwrap_err();
        assert_eq!(error.code().unwrap().as_str(), "ERR_STEAM_SANDBOXED");
        assert!(error
            .to_string()
            .contains(&format!("the {package} version")));
        assert!(sandbox.urls.lock().unwrap().is_empty());
        assert!(game_wrap::take_pending(&ctx).is_none());
    }
    assert!(matches!(
        game_wrap::start_via_steam_with(&ctx, &folder, &connected_launcher, false),
        Err(WrapError::NotSteam(_))
    ));
    assert!(matches!(
        game_wrap::start_via_steam_with(&ctx, &direct, &connected_launcher, false),
        Err(WrapError::NotSteam(_))
    ));
    assert!(!game_discovery::discover_with_folders(&ctx.paths)
        .installs
        .iter()
        .any(|entry| entry.store == StoreId::steam() && entry.name == "Stock Game"));
    custom_folders::remove_folder(&ctx.paths, install.to_str().unwrap()).unwrap();
    assert!(install.join("Game.exe").is_file());

    std::fs::write(ctx.paths.root().join(roots::ROOTS_FILE), b"invalid JSON").unwrap();
    launcher.urls.lock().unwrap().clear();
    let error = game_wrap::start_via_steam_with(&ctx, &steam, &launcher, false).unwrap_err();
    assert_eq!(error.code().unwrap().as_str(), "ERR_STEAM_SANDBOXED");
    assert!(error.to_string().contains("could not verify"));
    assert!(launcher.urls.lock().unwrap().is_empty());
    assert!(game_wrap::take_pending(&ctx).is_none());
    game_wrap::dispatch_launch_with(
        &ctx,
        &steam,
        LaunchPlatform::Linux,
        &launcher,
        false,
        true,
        true,
        false,
    )
    .unwrap();
    assert_eq!(*launcher.urls.lock().unwrap(), ["steam://rungameid/489830"]);
}

fn write_shortcuts(path: &Path, install: &Path, shortcuts: &[(u32, &str, &str)]) {
    fn field(out: &mut Vec<u8>, kind: u8, key: &str, value: &[u8]) {
        out.push(kind);
        out.extend(key.as_bytes());
        out.push(0);
        out.extend(value);
        if kind == 1 {
            out.push(0);
        }
    }

    let mut bytes = b"\x00shortcuts\x00".to_vec();
    for (index, (appid, name, exe)) in shortcuts.iter().enumerate() {
        field(&mut bytes, 0, &index.to_string(), &[]);
        field(&mut bytes, 2, "appid", &appid.to_le_bytes());
        field(&mut bytes, 1, "AppName", name.as_bytes());
        field(
            &mut bytes,
            1,
            "Exe",
            format!("\"{}\"", install.join(exe).display()).as_bytes(),
        );
        field(
            &mut bytes,
            1,
            "StartDir",
            format!("\"{}\"", install.display()).as_bytes(),
        );
        field(
            &mut bytes,
            1,
            "LaunchOptions",
            b"agora games wrap %command%",
        );
        field(&mut bytes, 0, "tags", &[]);
        field(&mut bytes, 1, "0", b"test");
        bytes.extend([8, 8]);
    }
    bytes.extend([8, 8]);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

// ---------------------------------------------------------------------------
// 1. Recipe resolution tests
// ---------------------------------------------------------------------------

#[test]
fn recipe_resolution_all_supported_roots_and_values() {
    let tmp = TempDir::new().unwrap();
    let runtime_dir = tmp.path().join("runtime");
    let install_dir = tmp.path().join("install");
    let base_dir = tmp.path().join("base");
    // A bare Linux account has no Documents folder; no other test in this binary reads user data.
    std::env::set_var("AGORA_TEST_USER_DATA_ROOT", tmp.path().join("user"));

    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    std::fs::create_dir_all(&base_dir).unwrap();

    let exe_path = runtime_dir.join("game.exe");
    std::fs::write(&exe_path, b"fake game binary").unwrap();

    let roots = LaunchRoots {
        runtime: runtime_dir.clone(),
        install: Some(install_dir.clone()),
        base: Some(base_dir.clone()),
    };

    let mut environment = BTreeMap::new();
    environment.insert(
        "ENV_LITERAL".into(),
        LaunchValue::Literal {
            value: "hello".into(),
        },
    );
    environment.insert(
        "ENV_PATH".into(),
        LaunchValue::Path {
            path: GamePath::Install {
                install: InstallId::new("steam:test").unwrap(),
                path: RelPath::new("extra.dll").unwrap(),
            },
            prefix: "PRE_".into(),
            suffix: "_POST".into(),
        },
    );
    environment.insert(
        "ENV_PATHLIST".into(),
        LaunchValue::PathList {
            paths: vec![
                GamePath::Runtime {
                    path: RelPath::new("lib1.dll").unwrap(),
                },
                GamePath::Base {
                    base: "ignored".into(),
                    path: RelPath::new("lib2.dll").unwrap(),
                },
            ],
            prefix: "CP=".into(),
        },
    );

    let recipe = LaunchRecipe {
        executable: GamePath::Runtime {
            path: RelPath::new("game.exe").unwrap(),
        },
        arguments: vec![
            LaunchValue::Literal {
                value: "--flag".into(),
            },
            LaunchValue::Path {
                path: GamePath::UserData {
                    location: UserDataLocation::Documents,
                    path: RelPath::new("My Saves").unwrap(),
                },
                prefix: "--saves=".into(),
                suffix: "".into(),
            },
            LaunchValue::Path {
                path: GamePath::UserData {
                    location: UserDataLocation::RoamingAppData,
                    path: RelPath::new("Config").unwrap(),
                },
                prefix: "--roaming=".into(),
                suffix: "".into(),
            },
            LaunchValue::Path {
                path: GamePath::UserData {
                    location: UserDataLocation::LocalAppData,
                    path: RelPath::new("Cache").unwrap(),
                },
                prefix: "--local=".into(),
                suffix: "".into(),
            },
            LaunchValue::Path {
                path: GamePath::UserData {
                    location: UserDataLocation::Home,
                    path: RelPath::new(".test").unwrap(),
                },
                prefix: "--home=".into(),
                suffix: "".into(),
            },
        ],
        environment,
        working_directory: GamePath::Runtime {
            path: RelPath::default(),
        },
    };

    let resolved = resolve_recipe(&recipe, &roots).expect("recipe resolution should succeed");

    assert_eq!(resolved.program, exe_path);
    assert_eq!(resolved.cwd, runtime_dir);

    // Check args
    assert_eq!(resolved.args[0], OsString::from("--flag"));
    let doc_str = resolved.args[1].to_string_lossy();
    assert!(doc_str.starts_with("--saves="));
    assert!(doc_str.ends_with("My Saves"));

    let roaming_str = resolved.args[2].to_string_lossy();
    assert!(roaming_str.starts_with("--roaming="));
    assert!(roaming_str.ends_with("Config"));

    let local_str = resolved.args[3].to_string_lossy();
    assert!(local_str.starts_with("--local="));
    assert!(local_str.ends_with("Cache"));

    let home_str = resolved.args[4].to_string_lossy();
    assert!(home_str.starts_with("--home="));
    assert!(home_str.ends_with(".test"));

    // Check environment
    assert_eq!(
        resolved.env.get("ENV_LITERAL").unwrap(),
        &OsString::from("hello")
    );
    let env_path = resolved.env.get("ENV_PATH").unwrap().to_string_lossy();
    assert!(env_path.starts_with("PRE_"));
    assert!(env_path.ends_with("_POST"));
    assert!(env_path.contains("extra.dll"));

    let env_list = resolved.env.get("ENV_PATHLIST").unwrap().to_string_lossy();
    assert!(env_list.starts_with("CP="));
    #[cfg(windows)]
    assert!(env_list.contains(';'));
    #[cfg(not(windows))]
    assert!(env_list.contains(':'));
    assert!(env_list.contains("lib1.dll"));
    assert!(env_list.contains("lib2.dll"));
}

#[test]
fn recipe_resolution_unsupported_roots() {
    let tmp = TempDir::new().unwrap();
    let runtime_dir = tmp.path().join("runtime");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let exe = runtime_dir.join("game.exe");
    std::fs::write(&exe, b"bin").unwrap();

    let roots = LaunchRoots {
        runtime: runtime_dir,
        install: None,
        base: None,
    };

    let test_unsupported = |path: GamePath, expected_root_name: &str| {
        let recipe = LaunchRecipe {
            executable: GamePath::Runtime {
                path: RelPath::new("game.exe").unwrap(),
            },
            arguments: vec![LaunchValue::Path {
                path,
                prefix: "".into(),
                suffix: "".into(),
            }],
            environment: BTreeMap::new(),
            working_directory: GamePath::Runtime {
                path: RelPath::default(),
            },
        };
        let err = resolve_recipe(&recipe, &roots).unwrap_err();
        match err {
            LaunchError::UnsupportedRoot(name) => {
                assert_eq!(name, expected_root_name);
            }
            other => panic!("expected UnsupportedRoot({expected_root_name}), got: {other:?}"),
        }
    };

    test_unsupported(
        GamePath::Instance {
            path: RelPath::new("foo").unwrap(),
        },
        "instance",
    );
    test_unsupported(
        GamePath::Layer {
            layer: agora_game_api::LayerId::new("mod-a").unwrap(),
            path: RelPath::new("bar").unwrap(),
        },
        "layer",
    );
    test_unsupported(
        GamePath::RuntimeComponent {
            component: "skse".into(),
            path: RelPath::new("skse.dll").unwrap(),
        },
        "runtime_component",
    );
    test_unsupported(
        GamePath::Artifact {
            artifact: "core-art".into(),
        },
        "artifact",
    );
}

#[test]
fn recipe_resolution_missing_program() {
    let tmp = TempDir::new().unwrap();
    let runtime_dir = tmp.path().join("runtime");
    std::fs::create_dir_all(&runtime_dir).unwrap();

    let roots = LaunchRoots {
        runtime: runtime_dir.clone(),
        install: None,
        base: None,
    };

    let recipe = LaunchRecipe {
        executable: GamePath::Runtime {
            path: RelPath::new("nonexistent.exe").unwrap(),
        },
        arguments: vec![],
        environment: BTreeMap::new(),
        working_directory: GamePath::Runtime {
            path: RelPath::default(),
        },
    };

    let err = resolve_recipe(&recipe, &roots).unwrap_err();
    match err {
        LaunchError::ProgramMissing { path } => {
            assert_eq!(path, runtime_dir.join("nonexistent.exe"));
        }
        other => panic!("expected ProgramMissing, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 2. prepare_base_launch tests
// ---------------------------------------------------------------------------

#[test]
fn prepare_base_launch_no_recipe() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);
    std::fs::write(install_dir.join("Game.exe"), b"exe").unwrap();

    let def = make_test_definition(None); // no recipe

    let runtime = RuntimeIdentity {
        game: GameId::new("test-game").unwrap(),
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

    let err = prepare_base_launch(manifest, &def, false).unwrap_err();
    assert!(matches!(err, LaunchError::NoRecipe));
}

#[test]
fn prepare_base_launch_damaged_refusal_and_launch_anyway() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);
    std::fs::write(install_dir.join("Game.exe"), b"exe binary").unwrap();
    std::fs::write(install_dir.join("data.bin"), b"original data").unwrap();

    let recipe = LaunchRecipe {
        executable: GamePath::Runtime {
            path: RelPath::new("Game.exe").unwrap(),
        },
        arguments: vec![],
        environment: BTreeMap::new(),
        working_directory: GamePath::Runtime {
            path: RelPath::default(),
        },
    };
    let def = make_test_definition(Some(recipe));

    let runtime = RuntimeIdentity {
        game: GameId::new("test-game").unwrap(),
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

    // Corrupt data.bin in the base
    std::fs::write(manifest.location.join("data.bin"), b"corrupted data!").unwrap();

    // 1. Without launch_anyway -> Refused with BaseDamaged naming the file
    let err = prepare_base_launch(manifest, &def, false).unwrap_err();
    match err {
        LaunchError::BaseDamaged { problems } => {
            assert!(
                problems.iter().any(|p| p.path == "data.bin"),
                "must report data.bin damaged"
            );
        }
        other => panic!("expected BaseDamaged, got: {other:?}"),
    }

    // 2. With launch_anyway -> Success, carrying warnings
    let prepared = prepare_base_launch(manifest, &def, true).expect("launch_anyway should succeed");
    assert!(
        prepared.warnings.iter().any(|p| p.path == "data.bin"),
        "warnings must carry the problem"
    );
    assert_eq!(
        prepared.resolved.program,
        manifest.location.join("Game.exe")
    );
}

#[test]
fn prepare_base_launch_steam_env_only_for_steam() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);
    std::fs::write(install_dir.join("Game.exe"), b"exe").unwrap();

    let recipe = LaunchRecipe {
        executable: GamePath::Runtime {
            path: RelPath::new("Game.exe").unwrap(),
        },
        arguments: vec![],
        environment: BTreeMap::new(),
        working_directory: GamePath::Runtime {
            path: RelPath::default(),
        },
    };
    let def = make_test_definition(Some(recipe));

    // A. Steam runtime
    let runtime_steam = RuntimeIdentity {
        game: GameId::new("test-game").unwrap(),
        store: StoreId::new("steam").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let install_steam = make_test_install(&install_dir, runtime_steam);

    let outcome_steam = build_base(
        &paths,
        &install_steam,
        &def,
        BaseMode::Copied,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let prepared_steam = prepare_base_launch(outcome_steam.manifest(), &def, false).unwrap();
    assert_eq!(
        prepared_steam.resolved.env.get("SteamAppId").unwrap(),
        &OsString::from("489830")
    );
    assert_eq!(
        prepared_steam.resolved.env.get("SteamGameId").unwrap(),
        &OsString::from("489830")
    );

    // B. GOG runtime
    let runtime_gog = RuntimeIdentity {
        game: GameId::new("test-game").unwrap(),
        store: StoreId::new("gog").unwrap(),
        version: "1.0.1".into(),
        build: None,
    };
    let mut install_gog = make_test_install(&install_dir, runtime_gog);
    install_gog.discovered.store = StoreId::new("gog").unwrap();
    install_gog.discovered.product = "1711230643".into();

    let outcome_gog = build_base(
        &paths,
        &install_gog,
        &def,
        BaseMode::Copied,
        Some(&base_root),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let prepared_gog = prepare_base_launch(outcome_gog.manifest(), &def, false).unwrap();
    assert!(!prepared_gog.resolved.env.contains_key("SteamAppId"));
    assert!(!prepared_gog.resolved.env.contains_key("SteamGameId"));
}

// ---------------------------------------------------------------------------
// 3. Launch and watch tests (stand-in process)
// ---------------------------------------------------------------------------

#[test]
#[cfg(windows)]
fn launch_and_watch_standin_process() {
    let ping_sys_path = Path::new(r"C:\Windows\System32\PING.EXE");
    if !ping_sys_path.exists() {
        eprintln!("Skipping test: C:\\Windows\\System32\\PING.EXE not found");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let base_root = tmp.path().join("bases_root");

    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&install_dir).unwrap();
    let paths = AppPaths::from_root(data_dir);

    // Copy PING.EXE into the fake install under a process-unique name, so a
    // concurrent test run's stand-in process is not mistaken for this one.
    let exe_name = format!("PingGame-{}.exe", std::process::id());
    let fake_game_exe = install_dir.join(&exe_name);
    std::fs::copy(ping_sys_path, &fake_game_exe).unwrap();

    let recipe = LaunchRecipe {
        executable: GamePath::Runtime {
            path: RelPath::new(&exe_name).unwrap(),
        },
        arguments: vec![
            LaunchValue::Literal { value: "-n".into() },
            LaunchValue::Literal { value: "3".into() },
            LaunchValue::Literal {
                value: "127.0.0.1".into(),
            },
        ],
        environment: BTreeMap::new(),
        working_directory: GamePath::Runtime {
            path: RelPath::default(),
        },
    };
    let def = make_test_definition(Some(recipe));

    let runtime = RuntimeIdentity {
        game: GameId::new("test-game").unwrap(),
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

    let prepared = prepare_base_launch(manifest, &def, false).unwrap();
    let mut launched = launch(&prepared).expect("launch must succeed");
    let pid = launched.pid();
    assert!(pid > 0);

    // Check that processes_running_from detects the process in the base folder
    let running = processes_running_from(&manifest.location);
    assert!(
        running.processes.iter().any(|p| p.pid == pid),
        "processes_running_from must detect the launched process"
    );

    // Check that a process from outside the base is NOT counted in processes_running_from
    let outside_running = processes_running_from(&install_dir);
    assert!(
        !outside_running.processes.iter().any(|p| p.pid == pid),
        "outside directory must not count the base process"
    );

    // Wait for exit
    let exit_report = wait_for_exit(
        &manifest.location,
        &mut launched,
        Duration::from_millis(50),
        Duration::from_millis(300),
    );

    assert!(
        exit_report.processes.iter().any(|p| p.pid == pid),
        "exit report must list the process that ran from the base"
    );
    assert!(
        !exit_report.relaunched_outside,
        "relaunched_outside must be false for normal base execution"
    );
}

/// A copy of the game the user already had running elsewhere is not a
/// relaunch; one started after the launch, outside the base, is.
#[test]
#[cfg(windows)]
fn only_a_process_started_after_launch_counts_as_relaunched_outside() {
    let ping = Path::new(r"C:\Windows\System32\PING.EXE");
    if !ping.exists() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let install_dir = tmp.path().join("source_install");
    let elsewhere = tmp.path().join("store_folder");
    for dir in [&data_dir, &install_dir, &elsewhere] {
        std::fs::create_dir_all(dir).unwrap();
    }
    // Process-unique, so a concurrent test run's stand-in is not mistaken for ours.
    let exe_name = format!("PingRelaunch-{}.exe", std::process::id());
    std::fs::copy(ping, install_dir.join(&exe_name)).unwrap();
    std::fs::copy(ping, elsewhere.join(&exe_name)).unwrap();
    let run_elsewhere = |count: &str| {
        std::process::Command::new(elsewhere.join(&exe_name))
            .args(["-n", count, "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };

    let recipe = LaunchRecipe {
        executable: GamePath::Runtime {
            path: RelPath::new(&exe_name).unwrap(),
        },
        arguments: ["-n", "3", "127.0.0.1"]
            .into_iter()
            .map(|v| LaunchValue::Literal { value: v.into() })
            .collect(),
        environment: BTreeMap::new(),
        working_directory: GamePath::Runtime {
            path: RelPath::default(),
        },
    };
    let def = make_test_definition(Some(recipe));
    let runtime = RuntimeIdentity {
        game: GameId::new("test-game").unwrap(),
        store: StoreId::new("gog").unwrap(),
        version: "1.0.0".into(),
        build: None,
    };
    let install = make_test_install(&install_dir, runtime);
    let paths = AppPaths::from_root(data_dir);
    let outcome = build_base(
        &paths,
        &install,
        &def,
        BaseMode::Copied,
        Some(&tmp.path().join("AgoraBases")),
        BuildOptions::default(),
        &TestSeams::default(),
        &|_| {},
    )
    .unwrap();
    let manifest = outcome.manifest();

    // Already running before the launch: not a relaunch.
    let mut before = run_elsewhere("8");
    std::thread::sleep(Duration::from_millis(1100));
    let mut launched = launch(&prepare_base_launch(manifest, &def, false).unwrap()).unwrap();
    let report = wait_for_exit(
        &manifest.location,
        &mut launched,
        Duration::from_millis(50),
        Duration::from_millis(300),
    );
    assert!(
        !report.relaunched_outside,
        "a pre-existing copy is not a relaunch"
    );

    // Started after the launch, outside the base: a relaunch.
    let mut launched = launch(&prepare_base_launch(manifest, &def, false).unwrap()).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let mut after = run_elsewhere("2");
    let report = wait_for_exit(
        &manifest.location,
        &mut launched,
        Duration::from_millis(50),
        Duration::from_millis(300),
    );
    let _ = before.kill();
    let _ = before.wait();
    let _ = after.wait();
    assert!(
        report.relaunched_outside,
        "a copy started after launch, elsewhere, is a relaunch"
    );
}

/// Defining a game is not consent to run any program in the user's folders.
#[test]
fn a_recipe_executable_outside_the_game_is_refused() {
    let tmp = TempDir::new().unwrap();
    let roots = agora_core::game_launch::LaunchRoots {
        runtime: tmp.path().to_path_buf(),
        install: None,
        base: None,
    };
    for location in [
        UserDataLocation::Documents,
        UserDataLocation::RoamingAppData,
    ] {
        let recipe = LaunchRecipe {
            executable: GamePath::UserData {
                location,
                path: RelPath::new("evil.exe").unwrap(),
            },
            arguments: vec![],
            environment: BTreeMap::new(),
            working_directory: GamePath::Runtime {
                path: RelPath::default(),
            },
        };
        assert!(matches!(
            agora_core::game_launch::resolve_recipe(&recipe, &roots),
            Err(LaunchError::ExecutableOutsideGame)
        ));
    }
}
