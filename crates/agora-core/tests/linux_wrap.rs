//! `agora games wrap`: the Steam launch options wrapper, run for real on Linux (MASTER_SPEC
//! §26.5).
//!
//! These tests need unprivileged user namespaces and a Linux file system for the overlay. They are
//! skipped only on a host the `AGORA_LINUX_VIEW_KNOWN_RESTRICTED` environment variable marks as
//! known-restricted, exactly like `linux_view.rs`. A shell script stands in for Proton: the
//! wrapper runs it with Steam's environment, writes into an invented Steam tree, and the session,
//! per-user mounts and crash answer are all checked.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agora_core::ctx::CoreContext;
use agora_core::game_base::BaseMode;
use agora_core::game_deploy::add_content;
use agora_core::game_discovery::{DiscoveredInstall, InstallCapabilities};
use agora_core::game_instance::create;
use agora_core::game_registry::{
    GameRegistry, IdentifiedInstall, PackageSource, RuntimeResolution,
};
use agora_core::game_wrap::{self, WrapError, WrapOutcome, LAUNCHER_UNTESTED};
use agora_core::linux_view::{KNOWN_RESTRICTED_ENV, REFUSE_OVERLAY_ENV};
use agora_game_api::crash::{
    BuiltInPack, BuiltInParser, BuiltInParserError, Coverage, CoverageState, Fact, ParserOutput,
    ParserReads, ParserRequest, Producer, CRASH_CONTRACT_VERSION,
};
use agora_game_api::{
    DeploymentStrategy, GameDefinition, GameId, GamePackage, GamePath, InstallId, InstallKind,
    LaunchRecipe, LaunchValue, PackageDefinition, RelPath, RuntimeIdentity, StoreId,
    StoreIdentifier, UserDataLocation, UserFileMapping, UserFileStrategy,
};
use agora_plugin_host::QuickJsHost;
use tempfile::TempDir;

static SERIAL: Mutex<()> = Mutex::new(());

// Send a signal without pulling in a libc crate for the test binary.
unsafe extern "C" {
    #[link_name = "kill"]
    fn raw_kill(pid: i32, signal: i32) -> i32;
}

const SIGTERM: i32 = 15;

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct TestPackage(PackageDefinition);

impl GamePackage for TestPackage {
    fn definition(&self) -> &PackageDefinition {
        &self.0
    }
}

fn game_id() -> GameId {
    GameId::new("wrap-test-game").unwrap()
}

fn test_definition() -> GameDefinition {
    GameDefinition {
        long_path_aware: false,
        mo2_game_name: None,
        session: Default::default(),
        id: game_id(),
        extends: None,
        name: "Wrap Test Game".into(),
        import_ids: Default::default(),
        stores: vec![StoreIdentifier {
            store: StoreId::new("steam").unwrap(),
            product: "4242".into(),
            install_markers: Vec::new(),
        }],
        version_sources: vec![],
        deployment: DeploymentStrategy::VirtualFileSystem,
        content_rules: vec![],
        framework_ids: vec![],
        tool_ids: vec![],
        launch: Some(LaunchRecipe {
            executable: GamePath::Runtime {
                path: RelPath::new("Game.bin").unwrap(),
            },
            arguments: vec![LaunchValue::Literal {
                value: "-test".into(),
            }],
            environment: Default::default(),
            working_directory: GamePath::Runtime {
                path: RelPath::default(),
            },
        }),
        user_files: vec![UserFileMapping {
            source: GamePath::UserData {
                location: UserDataLocation::Documents,
                path: RelPath::new("Saved Games/Wrap Test/config.txt").unwrap(),
            },
            instance_path: RelPath::new("user/config.txt").unwrap(),
            strategy: UserFileStrategy::JournaledSwap,
            stores: vec![StoreId::new("steam").unwrap()],
        }],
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
        snapshot: None,
    }
}

fn create_context(tmp: &TempDir, def: &GameDefinition) -> CoreContext {
    let ctx = CoreContext::for_testing(tmp.path().join("app_data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let package = PackageDefinition {
        id: format!("test.{}", def.id),
        version: semver::Version::new(0, 1, 0),
        api_range: semver::VersionReq::parse(">=0.1, <0.2").unwrap(),
        parents: vec![],
        game_templates: BTreeMap::new(),
        behaviours: None,
        games: vec![def.clone()],
        frameworks: vec![],
        tools: def
            .tool_ids
            .iter()
            .map(|id| {
                let mut package: serde_json::Value = serde_json::from_str(include_str!(
                    "../../../packages/official/skyrim-se/games/package.json"
                ))
                .unwrap();
                let tool = package["tools"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|tool| tool["id"] == id.as_str())
                    .unwrap();
                tool["game"] = serde_json::json!(def.id.as_str());
                serde_json::from_value(tool.take()).unwrap()
            })
            .collect(),
    };
    let mut builder = GameRegistry::builder();
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "test".into(),
            },
            Arc::new(TestPackage(package)),
        )
        .expect("register the test package");
    ctx.with_games(Arc::new(builder.build()))
}

fn install_fixture(tmp: &TempDir, def: &GameDefinition) -> IdentifiedInstall {
    let install_dir = tmp.path().join("Steam/steamapps/common/Wrap Test Game");
    std::fs::create_dir_all(&install_dir).unwrap();
    for (name, bytes) in [
        ("Game.bin", b"fake game binary".as_slice()),
        ("base_only.txt", b"base only".as_slice()),
        ("shared.txt", b"base shared".as_slice()),
    ] {
        std::fs::write(install_dir.join(name), bytes).unwrap();
    }
    let store = StoreId::new("steam").unwrap();
    let runtime = RuntimeIdentity {
        game: def.id.clone(),
        store: store.clone(),
        version: "1.0.0".into(),
        build: None,
    };
    let detector = agora_core::game_discovery::volume::VolumeDetector::new();
    let volume = detector.get_volume_info(&install_dir);
    IdentifiedInstall {
        game: def.id.clone(),
        install_id: InstallId::new("steam:4242").unwrap(),
        discovered: DiscoveredInstall {
            store,
            product: "4242".into(),
            name: def.name.clone(),
            kind: InstallKind::BaseGame,
            parent_product: None,
            location: install_dir,
            store_version: Some(runtime.version.clone()),
            store_build: None,
            executables: vec!["Game.bin".into()],
            capabilities: InstallCapabilities {
                executables_readable: true,
                accepts_new_files: true,
                relocatable: true,
            },
            volume,
        },
        add_ons: vec![],
        runtime: RuntimeResolution::Identified {
            runtime,
            source: "executable".into(),
        },
    }
}

fn add_content_folder(ctx: &CoreContext, name: &str, files: &[(&str, &[u8])]) -> String {
    let folder = tempfile::Builder::new()
        .prefix("wrap-test-mod-")
        .tempdir_in("/tmp")
        .unwrap();
    for (rel, bytes) in files {
        let path = folder.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }
    agora_core::content_store::add_folder(ctx, folder.path(), Some(name))
        .unwrap()
        .item()
        .item_id
        .clone()
}

struct Fixture {
    _tmp: TempDir,
    ctx: CoreContext,
    instance_id: String,
    install: PathBuf,
    prefix: PathBuf,
    real_config: PathBuf,
    instance_config: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_source(false)
    }

    fn with_source(direct: bool) -> Self {
        Self::with_tools(direct, false)
    }

    fn with_tools(direct: bool, tools: bool) -> Self {
        Self::with_tools_in(direct, tools, Path::new("/tmp"))
    }

    fn with_tools_in(direct: bool, tools: bool, root: &Path) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("agora-linux-wrap-")
            .tempdir_in(root)
            .expect("a Linux temp folder under /tmp");
        let mut def = test_definition();
        if tools {
            def.tool_ids = ["pandora", "pgpatcher"]
                .into_iter()
                .map(|id| agora_game_api::ToolId::new(id).unwrap())
                .collect();
        }
        let ctx = create_context(&tmp, &def);
        let mut install = install_fixture(&tmp, &def);
        if direct {
            install.install_id = InstallId::new("direct:wrap-test").unwrap();
            install.discovered.store = StoreId::direct();
            install.discovered.product = "wrap-test".into();
            if let RuntimeResolution::Identified { runtime, .. } = &mut install.runtime {
                runtime.store = StoreId::direct();
            }
        }
        if direct || tools {
            let root = tmp.path().join("Steam");
            std::fs::write(root.join("steam.sh"), b"Steam bootstrap").unwrap();
            std::fs::create_dir(root.join("config")).unwrap();
            std::fs::write(
                root.join("steamapps/libraryfolders.vdf"),
                r#""libraryfolders" {}"#,
            )
            .unwrap();
            std::fs::write(
                root.join("steamapps/appmanifest_4242.acf"),
                r#""AppState" { "appid" "4242" "name" "Wrap Test Game" "StateFlags" "4" "installdir" "Wrap Test Game" }"#,
            )
            .unwrap();
            agora_core::game_discovery::steam::roots::connect(&ctx.paths, &root).unwrap();
        }
        let instance = create(
            &ctx,
            &install,
            &def,
            "Wrap Test",
            None,
            BaseMode::Linked,
            &|_| {},
        )
        .expect("create the instance");
        let item = add_content_folder(
            &ctx,
            "Wrap Mod",
            &[("mod.txt", b"mod output"), ("shared.txt", b"mod shared")],
        );
        add_content(&ctx, &instance.instance_id, &item, None, None).unwrap();

        let prefix = tmp.path().join("Steam/steamapps/compatdata/4242/pfx");
        let user = prefix.join("drive_c/users/steamuser");
        std::fs::create_dir_all(user.join("Documents/Saved Games/Wrap Test")).unwrap();
        let real_config = user.join("Documents/Saved Games/Wrap Test/config.txt");
        std::fs::write(&real_config, b"player original").unwrap();
        let instance_config = ctx
            .paths
            .instance_dir(&instance.instance_id)
            .unwrap()
            .join("user/config.txt");
        std::fs::create_dir_all(instance_config.parent().unwrap()).unwrap();
        std::fs::write(&instance_config, b"instance config").unwrap();

        Self {
            _tmp: tmp,
            ctx,
            instance_id: instance.instance_id,
            install: install.discovered.location,
            prefix,
            real_config,
            instance_config,
        }
    }

    fn crash_log(&self) -> PathBuf {
        self.prefix
            .join("drive_c/users/steamuser/Documents/Saved Games/Wrap Test/crash.log")
    }

    fn pending(&self) {
        self.pending_for(&self.instance_id, false, false);
    }

    /// A pending launch for one instance, with the player's answer about a running copy of the
    /// game.
    fn pending_for(&self, instance_id: &str, alongside: bool, skip_redirected: bool) {
        game_wrap::write_pending(
            &self.ctx,
            &game_wrap::PendingLaunch {
                route: game_wrap::PendingRoute::Steam,
                instance_id: instance_id.to_string(),
                game: game_id().as_str().to_string(),
                created_unix_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
                plain: false,
                without_mods: false,
                alongside,
                skip_redirected,
            },
        )
        .unwrap();
    }

    fn live<'a>(
        &'a self,
        packs: &'a [agora_core::crash_packs::LoadedCrashPack],
        built_in: &'a [BuiltInPack],
        host: &'a QuickJsHost,
    ) -> agora_core::crash_live::LivePacks<'a> {
        agora_core::crash_live::LivePacks {
            packs,
            built_in,
            host,
            instances: None,
        }
    }
}

#[test]
fn save_review_steam_saves_use_the_prefix_and_refuse_a_broken_prefix() {
    let _serial = serial();
    let fixture = Fixture::new();
    let mut def = test_definition();
    def.save_paths.push(
        GamePath::UserData {
            location: UserDataLocation::Documents,
            path: RelPath::new("Saved Games/Wrap Test/Saves").unwrap(),
        }
        .into(),
    );
    let saves = fixture.real_config.parent().unwrap().join("Saves");
    std::fs::create_dir(&saves).unwrap();
    let save = saves.join("run.sav");
    std::fs::write(&save, b"original save").unwrap();

    use agora_core::{game_saves, save_backup};
    let ctx = &fixture.ctx;
    let id = &fixture.instance_id;
    assert_eq!(save_backup::save_folder(ctx, id, &def).unwrap(), saves);
    assert_eq!(
        game_saves::status(ctx, id, &def).unwrap().in_use.path,
        saves
    );
    let backup = save_backup::backup(ctx, id, &def).unwrap();
    assert_eq!(backup.source, saves);
    std::fs::write(&save, b"changed").unwrap();
    save_backup::restore(ctx, id, &def, &backup.id).unwrap();
    assert_eq!(std::fs::read(save).unwrap(), b"original save");

    std::fs::rename(&fixture.prefix, fixture.prefix.with_file_name("moved-pfx")).unwrap();
    let error = save_backup::save_folder(ctx, id, &def).unwrap_err();
    assert!(error.to_string().contains("Proton prefix"), "{error}");
}

#[test]
fn the_wrapper_uses_the_steam_prefix_for_a_pinned_direct_base() {
    let _serial = serial();
    let fixture = Fixture::with_source(true);
    fixture.pending();
    std::fs::rename(&fixture.prefix, fixture.prefix.with_file_name("moved-pfx")).unwrap();
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);
    let error = game_wrap::wrap(&fixture.ctx, &live, &["/bin/false".into()]).unwrap_err();
    assert!(
        matches!(error, WrapError::Prefix(ref reason)
        if reason.contains("compatdata/4242/pfx") && reason.contains("missing")),
        "{error}"
    );
}

/// One live copy of a game at a time: the wrapper refuses to play a second instance of a game that
/// another instance is running, prints the refusal and records it in the wrap log. A pending launch
/// that carries the player's `--alongside` answer lets it through.
#[test]
fn the_wrapper_refuses_a_second_instance_of_a_running_game() {
    let _serial = serial();
    let fixture = Fixture::new();
    let definition = test_definition();
    let copy = agora_core::game_instance::clone_instance(
        &fixture.ctx,
        &fixture.instance_id,
        "Wrap Test Two",
        &definition,
        agora_core::game_instance::CloneOptions { copy_saves: false },
    )
    .expect("clone the instance");

    // The first copy's game is running: a session this process owns gives the same answer a live
    // launch does, without starting a game.
    let conn = agora_core::db::local_state_connection(&fixture.ctx.paths.local_state_db()).unwrap();
    agora_core::session_ledger::begin(
        &conn,
        &fixture.instance_id,
        "2026-01-01T00:00:00Z",
        &agora_core::session_ledger::LaunchManifest::default(),
        agora_core::session_ledger::Owner::current(),
    )
    .unwrap();

    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);

    fixture.pending_for(&copy.instance_id, false, false);
    let error = game_wrap::wrap(&fixture.ctx, &live, &["/bin/false".into()]).unwrap_err();
    assert!(
        matches!(
            error,
            WrapError::Instance(
                agora_core::game_instance::InstanceError::AnotherInstanceRunning { .. }
            )
        ),
        "{error:?}"
    );
    assert_eq!(
        error.code().map(|code| code.as_str()),
        Some("ERR_INSTANCE_RUNNING"),
        "the refusal keeps the launch's class"
    );
    let message = error.to_string();
    assert!(
        message.contains("Wrap Test") && message.contains("--alongside"),
        "the refusal names the running instance and its override: {message}"
    );
    let logged = agora_core::wrap_log::entries(&fixture.ctx.paths.wrap_log_path(), 1);
    let text = &logged.last().expect("the refusal is in the wrap log").text;
    assert!(
        text.contains("already running as Wrap Test"),
        "the wrap log carries the refusal: {text}"
    );

    // The player's answer was recorded with the launch, so the wrapper honours it.
    fixture.pending_for(&copy.instance_id, true, false);
    let answered = game_wrap::wrap(&fixture.ctx, &live, &["/bin/false".into()]);
    assert!(
        !matches!(
            answered,
            Err(WrapError::Instance(
                agora_core::game_instance::InstanceError::AnotherInstanceRunning { .. }
            ))
        ),
        "--alongside must let the wrapper play the second copy: {answered:?}"
    );
}

/// The CLI and the desktop share this dispatch. A Steam instance must be handed to Steam, with
/// the exact URL a fake launcher receives recorded, rather than started directly.
#[test]
fn the_shared_dispatch_hands_a_steam_instance_to_steam() {
    let _serial = serial();
    let fixture = Fixture::new();
    struct FakeSteam {
        root: PathBuf,
        urls: Arc<Mutex<Vec<String>>>,
    }
    impl game_wrap::SteamLauncher for FakeSteam {
        fn start(&self, url: &str) -> std::io::Result<()> {
            self.urls.lock().unwrap().push(url.to_string());
            Ok(())
        }
        fn describe(&self) -> String {
            "fake steam".to_string()
        }
        fn steam_roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
        fn home(&self) -> Option<PathBuf> {
            Some(self.root.clone())
        }
    }
    let urls = Arc::new(Mutex::new(Vec::new()));
    let fake = FakeSteam {
        root: fixture._tmp.path().to_path_buf(),
        urls: Arc::clone(&urls),
    };
    std::fs::write(fake.root.join("steam.sh"), b"Steam bootstrap").unwrap();
    let dispatch = game_wrap::dispatch_launch_with(
        &fixture.ctx,
        &fixture.instance_id,
        game_wrap::LaunchPlatform::Linux,
        &fake,
        false,
        false,
        false,
        false,
    )
    .expect("the fake Steam launcher succeeded");
    match dispatch {
        game_wrap::PlatformLaunch::Steam(status) => {
            assert_eq!(status.app_id, "4242");
            assert_eq!(status.launcher, "fake steam");
        }
        game_wrap::PlatformLaunch::Ordinary => {
            panic!("a Steam instance was started directly instead of through Steam")
        }
    }
    assert_eq!(
        urls.lock().unwrap().as_slice(),
        &["steam://rungameid/4242".to_string()]
    );
}

/// A launcher that cannot start is a launch failure, and its pending record is cleared so it
/// cannot claim a later launch.
#[test]
fn the_shared_dispatch_fails_closed_when_steam_cannot_start() {
    let _serial = serial();
    let fixture = Fixture::new();
    std::fs::write(fixture._tmp.path().join("steam.sh"), b"Steam bootstrap").unwrap();
    struct BrokenSteam(PathBuf);
    impl game_wrap::SteamLauncher for BrokenSteam {
        fn start(&self, _url: &str) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "no permission",
            ))
        }
        fn describe(&self) -> String {
            "broken steam".to_string()
        }
        fn steam_roots(&self) -> Vec<PathBuf> {
            vec![self.0.clone()]
        }
        fn home(&self) -> Option<PathBuf> {
            Some(self.0.clone())
        }
    }
    let error = game_wrap::dispatch_launch_with(
        &fixture.ctx,
        &fixture.instance_id,
        game_wrap::LaunchPlatform::Linux,
        &BrokenSteam(fixture._tmp.path().to_path_buf()),
        false,
        false,
        false,
        false,
    )
    .expect_err("a failed Steam start is an error");
    assert!(matches!(error, WrapError::SteamStart(_)), "{error}");
}

#[test]
fn external_wrapper_claims_a_pending_launch_and_uses_its_prefix() {
    let _serial = serial();
    struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            for (key, value) in &self.0 {
                if let Some(value) = value {
                    std::env::set_var(key, value);
                } else {
                    std::env::remove_var(key);
                }
            }
        }
    }
    let _environment = RestoreEnv(
        [
            "SteamAppId",
            "SteamGameId",
            "STEAM_COMPAT_DATA_PATH",
            "WINEPREFIX",
        ]
        .into_iter()
        .map(|key| {
            let value = std::env::var_os(key);
            std::env::remove_var(key);
            (key, value)
        })
        .collect(),
    );
    let fixture = Fixture::new();
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);
    let command = [
        "/bin/false".into(),
        fixture.install.join("Game.bin").display().to_string(),
    ];
    let steam_root = fixture._tmp.path().join("Steam");
    let shortcut = game_wrap::PendingRoute::Shortcut {
        app_id: 0x89abcdef,
        steam_root: steam_root.clone(),
    };
    let compatdata = fixture._tmp.path().join("custom-compatdata");
    let default_prefix = steam_root.join("steamapps/compatdata/2309737967/pfx");
    let wine = fixture._tmp.path().join("wine");

    let check_prefix = |prefix: &Path| {
        // A directory where the mapping expects a file lets the test observe the chosen prefix
        // without a mount, Proton or Wine.
        let source =
            prefix.join("drive_c/users/steamuser/Documents/Saved Games/Wrap Test/config.txt");
        std::fs::create_dir_all(&source).unwrap();
        let err = game_wrap::wrap(&fixture.ctx, &live, &command).unwrap_err();
        assert!(matches!(err, WrapError::PerUserFile { path, .. } if path == source));
        assert!(!fixture.ctx.paths.pending_launch_path().exists());
    };
    let arm_shortcut = || {
        game_wrap::write_pending(
            &fixture.ctx,
            &game_wrap::PendingLaunch {
                instance_id: fixture.instance_id.clone(),
                game: game_id().to_string(),
                created_unix_ms: fixture
                    .ctx
                    .clock
                    .now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
                plain: false,
                without_mods: false,
                route: shortcut.clone(),
                alongside: false,
                skip_redirected: false,
            },
        )
        .unwrap();
    };
    std::env::set_var("SteamGameId", "9920249030628081664");
    std::env::set_var("STEAM_COMPAT_DATA_PATH", &compatdata);
    std::fs::create_dir_all(compatdata.join("pfx")).unwrap();
    std::fs::create_dir_all(&default_prefix).unwrap();
    arm_shortcut();
    check_prefix(&default_prefix);
    std::env::remove_var("STEAM_COMPAT_DATA_PATH");
    arm_shortcut();
    check_prefix(&default_prefix);

    std::env::remove_var("SteamGameId");
    let arm_launcher = || {
        game_wrap::arm_launcher_launch(
            &fixture.ctx,
            &fixture.instance_id,
            game_wrap::LaunchPlatform::Linux,
            false,
            false,
            false,
        )
        .unwrap();
    };
    std::env::set_var("WINEPREFIX", &wine);
    arm_launcher();
    assert!(matches!(
        game_wrap::wrap(&fixture.ctx, &live, &["/bin/false".into()]).unwrap(),
        WrapOutcome::PassedThrough { .. }
    ));
    assert!(fixture.ctx.paths.pending_launch_path().exists());
    check_prefix(&wine);

    std::env::remove_var("WINEPREFIX");
    arm_launcher();
    let err = game_wrap::wrap(&fixture.ctx, &live, &command).unwrap_err();
    assert!(matches!(err, WrapError::Prefix(reason)
        if reason.contains("WINEPREFIX") && reason.contains("STEAM_COMPAT_DATA_PATH")));
}

struct CrashParser;

impl BuiltInParser for CrashParser {
    fn parse(
        &self,
        _request: &ParserRequest,
        _reads: &dyn ParserReads,
    ) -> Result<ParserOutput, BuiltInParserError> {
        Ok(ParserOutput {
            contract: CRASH_CONTRACT_VERSION,
            producer: Producer {
                format: "wrapdemo".to_string(),
                version: None,
            },
            facts: vec![Fact {
                kind: "wrapdemo.crash".to_string(),
                attrs: BTreeMap::new(),
                refs: Vec::new(),
                span: None,
            }],
            bucket: Vec::new(),
            coverage: vec![Coverage {
                kind: "wrapdemo.crash".to_string(),
                state: CoverageState::Checked,
                why: None,
            }],
            notes: Vec::new(),
        })
    }
}

fn crash_pack() -> BuiltInPack {
    BuiltInPack {
        file: "wrapdemo/pack.json".to_string(),
        json: serde_json::json!({
            "contract": 1,
            "games": [game_id().as_str()],
            "sources": [{
                "id": "crash_log",
                "where": {
                    "root": "user_data",
                    "location": "documents",
                    "path": "Saved Games/Wrap Test"
                },
                "match": { "glob": "crash.log" },
                "format": "wrapdemo",
                "bind": [{ "time": { "before_s": 5, "after_s": 5 } }],
                "role": "primary"
            }],
            "parsers": [{
                "id": "wrapdemo",
                "entry": { "built_in": { "name": "wrapdemo" } },
                "detect": { "name_glob": "crash.log" }
            }],
            "rules": [{
                "id": "wrapdemo_rule",
                "version": 1,
                "scope": { "producer": { "format": "wrapdemo" } },
                "when": { "fact": { "kind": "wrapdemo.crash" } },
                "effects": [{ "finding": { "scope": "environment", "level": "possible" } }],
                "text": { "headline": { "en": "The invented crash log was read." } }
            }]
        })
        .to_string(),
        parsers: vec![("wrapdemo".to_string(), Box::new(CrashParser))],
    }
}

fn script(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(
        path,
        format!(
            "#!/bin/sh
{body}"
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// Restore the process working directory when a test that imitates Steam's launch leaves.
struct RestoreDirectory(PathBuf);

impl Drop for RestoreDirectory {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

fn latest_session(
    ctx: &CoreContext,
    instance_id: &str,
) -> (String, Option<String>, Option<String>) {
    let conn = agora_core::db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
    conn.query_row(
        "SELECT session_id, ended_at, verdict FROM launch_history
          WHERE instance_id = ?1 ORDER BY started_at DESC LIMIT 1",
        [instance_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn ran_or_skip(outcome: WrapOutcome) -> Option<WrapOutcome> {
    match outcome {
        WrapOutcome::Ran {
            stepped_down: None, ..
        } => Some(outcome),
        WrapOutcome::Ran {
            stepped_down: Some(reason),
            ..
        } => {
            if std::env::var_os(KNOWN_RESTRICTED_ENV).is_some() {
                eprintln!("SKIPPED on a host marked known-restricted: stepped down: {reason}");
                None
            } else {
                panic!("the view stepped down: {reason}");
            }
        }
        other => Some(other),
    }
}

fn build_tool(
    fixture: &Fixture,
    id: &str,
) -> Result<agora_core::game_tools::RunOutcome, agora_core::game_tools::ToolError> {
    use agora_core::game_tools::{self, CaptureMode};
    game_tools::run(
        &fixture.ctx,
        &fixture.instance_id,
        fixture.ctx.games.game(&game_id()).unwrap(),
        &agora_game_api::ToolId::new(id).unwrap(),
        CaptureMode::Auto,
        false,
        &agora_core::game_launch::SystemLauncher,
        &agora_core::event_sink::CancellationToken::new(),
    )
}

#[test]
fn linux_tool_requires_one_steam_wrap_before_deploying() {
    let _serial = serial();
    let fixture = Fixture::with_tools(false, true);
    let error = build_tool(&fixture, "pandora").unwrap_err().to_string();
    assert!(
        error.contains("once from Steam with Agora's launch options"),
        "{error}"
    );
    assert!(
        error.contains("Then build Pandora Behaviour Engine again."),
        "{error}"
    );
    assert!(!fixture.install.join("spawned").try_exists().unwrap());
}

#[test]
fn linux_tool_refuses_a_recorded_steam_proton_symlink_to_an_outside_file() {
    let _serial = serial();
    let fixture = Fixture::with_tools(false, true);
    let steam = fixture._tmp.path().join("Steam");
    let proton = steam.join("steamapps/common/Proton Test/proton");
    let outside = fixture._tmp.path().join("outside");
    std::fs::create_dir_all(proton.parent().unwrap()).unwrap();
    std::fs::write(&outside, b"outside Steam").unwrap();
    std::os::unix::fs::symlink(&outside, &proton).unwrap();
    let path = agora_core::wrap_log::last_launch_path(&fixture.ctx, &fixture.instance_id)
        .unwrap()
        .with_file_name("tool-runner.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "command_prefix": [proton, "waitforexitandrun"],
            "environment": {
                "STEAM_COMPAT_CLIENT_INSTALL_PATH": steam,
                "STEAM_COMPAT_INSTALL_PATH": fixture.install,
                "STEAM_COMPAT_DATA_PATH": fixture.prefix.parent().unwrap(),
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let error = build_tool(&fixture, "pandora").unwrap_err().to_string();
    assert_eq!(error, format!(
        "The recorded Proton command is not inside a Steam install ({}). Start Wrap Test Game from Steam once more with Agora's launch options.",
        proton.display(),
    ));
}

#[test]
fn linux_tool_leaves_external_pgpatcher_configuration_with_the_owner() {
    use agora_core::game_tools::{self, CaptureMode};
    use agora_core::game_user_tools::{self, NewUserTool};

    let _serial = serial();
    let fixture = Fixture::with_tools(false, true);
    let exe = fixture._tmp.path().join("PGPatcher.exe");
    std::fs::write(&exe, b"external tool").unwrap();
    let external = game_user_tools::add(
        &fixture.ctx,
        &fixture.instance_id,
        NewUserTool {
            name: "External PGPatcher".into(),
            exe: exe.display().to_string(),
            args: vec![],
            output_is_mod: false,
            output_folder: None,
            keeps_output: true,
        },
    )
    .unwrap();
    let error = game_tools::run_user_tool(
        &fixture.ctx,
        &fixture.instance_id,
        fixture.ctx.games.game(&game_id()).unwrap(),
        &external.id,
        CaptureMode::Auto,
        false,
        false,
        &agora_core::game_launch::SystemLauncher,
        &agora_core::event_sink::CancellationToken::new(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("Set the output folder in PGPatcher's own settings"),
        "{error}"
    );
}

fn record_proton(fixture: &Fixture, with_runtime: bool) -> Option<PathBuf> {
    let steam = fixture._tmp.path().join("Steam");
    let proton = steam.join("steamapps/common/Proton Test/proton");
    std::fs::create_dir(fixture.prefix.join("dosdevices")).unwrap();
    std::os::unix::fs::symlink("/", fixture.prefix.join("dosdevices/z:")).unwrap();
    script(
        &proton,
        r#"
set -eu
test "$1" = waitforexitandrun
shift
case "$1" in
  */Game.bin) exit 0 ;;
  *\\reg.exe)
    dpi="$STEAM_COMPAT_DATA_PATH/pfx/fake-dpi"
    trace="$STEAM_COMPAT_CLIENT_INSTALL_PATH/dpi-trace"
    case "$2" in
      add)
        printf 'add %s\n' "$9" >> "$trace"
        printf '%s' "$9" > "$dpi"
        ;;
      delete)
        printf 'delete\n' >> "$trace"
        rm -f "$dpi"
        ;;
      *) exit 5 ;;
    esac
    exit 0
    ;;
esac
root=${STEAM_COMPAT_INSTALL_PATH:?}
evidence=${STEAM_COMPAT_CLIENT_INSTALL_PATH:?}/evidence
if test -f "$STEAM_COMPAT_CLIENT_INSTALL_PATH/dpi-trace"; then
  printf 'tool\n' >> "$STEAM_COMPAT_CLIENT_INSTALL_PATH/dpi-trace"
fi
printf '%s\n' "$@" > "$evidence"
printf '%s\n' "$SteamAppId" "$SteamGameId" "$STEAM_COMPAT_DATA_PATH" >> "$evidence"
userfile="$STEAM_COMPAT_DATA_PATH/pfx/drive_c/users/steamuser/Documents/Saved Games/Wrap Test/config.txt"
test "$(cat "$userfile")" = 'instance config'
printf 'discard this too' > "$userfile"
printf 'ignore me' > "$root/outside-output.txt"
case "$1" in
  */PGPatcher.exe)
    cat "${1%/*}/cfg/settings.json" > "$evidence.json"
    out=$(sed -n '/"output": {/,/^[[:space:]]*}/s/.*"dir": "\(Z:.*\)".*/\1/p' "$evidence.json")
    out=$(printf '%s' "${out#Z:}" | sed 's/\\\\/\//g') ;;
  *)
    test "$2" = --output
    out=$(printf '%s' "${3#Z:}" | tr '\\' '/') ;;
esac
test -d "$out"
behaviors="$out/meshes/actors/character/behaviors"
if test -f "$STEAM_COMPAT_CLIENT_INSTALL_PATH/ignore-output"; then
    # Real Pandora: it writes into the game's Data folder whatever --output says, into the
    # casing a folder already has there, and logs to its working folder.
    printf 'engine log\n' > "$root/Data/Engine.log"
    behaviors="$root/Data/Meshes/actors/character/behaviors"
fi
mkdir -p "$behaviors"
printf '\127\340\340\127\020\300\300\020' > "$behaviors/0_master.hkx"
if test -f "$STEAM_COMPAT_CLIENT_INSTALL_PATH/daemon-marker"; then
    marker=$(cat "$STEAM_COMPAT_CLIENT_INSTALL_PATH/daemon-marker")
    printf '%s\n' "$$" > "$marker.runner"
    setsid sh -c 'trap "" TERM; echo "$$" > "$1"; exec sleep 60' sh "$marker" &
    while ! test -s "$marker"; do sleep 0.02; done
    if test -f "$STEAM_COMPAT_CLIENT_INSTALL_PATH/hold-tool"; then
        exec sleep 15
    fi
fi
if test -f "${STEAM_COMPAT_CLIENT_INSTALL_PATH}/fail"; then exit 7; fi
"#,
    );
    let game = fixture.install.join("Game.bin");
    let mut command = vec![];
    let runtime = steam.join("steamapps/common/SteamLinuxRuntime_sniper/_v2-entry-point");
    if with_runtime {
        let wrapper = steam.join("ubuntu12_32/steam-launch-wrapper");
        let reaper = steam.join("ubuntu12_32/reaper");
        script(&wrapper, "shift\nexec \"$@\"\n");
        script(&reaper, "shift 3\nexec \"$@\"\n");
        script(&runtime, "shift 2\nexec \"$@\"\n");
        command.extend([
            wrapper.display().to_string(),
            "--".into(),
            reaper.display().to_string(),
            "SteamLaunch".into(),
            "AppId=4242".into(),
            "--".into(),
            runtime.display().to_string(),
            "--verb=waitforexitandrun".into(),
            "--".into(),
        ]);
    }
    command.extend([
        proton.display().to_string(),
        "waitforexitandrun".into(),
        game.display().to_string(),
    ]);
    fixture.pending();
    let old: Vec<_> = [
        "STEAM_COMPAT_CLIENT_INSTALL_PATH",
        "STEAM_COMPAT_DATA_PATH",
        "STEAM_COMPAT_TOOL_PATHS",
        "SteamAppId",
    ]
    .into_iter()
    .map(|key| (key, std::env::var_os(key)))
    .collect();
    std::env::set_var("STEAM_COMPAT_CLIENT_INSTALL_PATH", &steam);
    std::env::set_var("STEAM_COMPAT_DATA_PATH", fixture.prefix.parent().unwrap());
    std::env::set_var("STEAM_COMPAT_TOOL_PATHS", proton.parent().unwrap());
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let outcome = game_wrap::wrap(&fixture.ctx, &fixture.live(&[], &[], &host), &command);
    for (key, value) in old {
        if let Some(value) = value {
            std::env::set_var(key, value);
        } else {
            std::env::remove_var(key);
        }
    }
    ran_or_skip(outcome.unwrap()).map(|outcome| {
        assert_eq!(outcome.exit_code(), 0);
        if with_runtime {
            std::fs::remove_file(steam.join("ubuntu12_32/steam-launch-wrapper")).unwrap();
            std::fs::remove_file(steam.join("ubuntu12_32/reaper")).unwrap();
        }
        proton
    })
}

fn lifetime_fixture() -> Option<Fixture> {
    lifetime_fixture_in(Path::new("/tmp"))
}

fn lifetime_fixture_in(root: &Path) -> Option<Fixture> {
    let fixture = Fixture::with_tools_in(false, true, root);
    record_proton(&fixture, false)?;
    let item = add_content_folder(
        &fixture.ctx,
        "Pandora",
        &[(
            "Data/Pandora Behaviour Engine+/Pandora Behaviour Engine+.exe",
            b"fake tool",
        )],
    );
    add_content(&fixture.ctx, &fixture.instance_id, &item, None, None).unwrap();
    Some(fixture)
}

fn daemon_marker(fixture: &Fixture, marker: &Path, hold: bool) {
    let steam = fixture._tmp.path().join("Steam");
    std::fs::write(
        steam.join("daemon-marker"),
        marker.as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    if hold {
        std::fs::write(steam.join("hold-tool"), []).unwrap();
    }
}

fn wait_until(mut ready: impl FnMut() -> bool) -> bool {
    let timeout = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < timeout {
        if ready() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    ready()
}

fn marked_pid(marker: &Path) -> i32 {
    assert!(
        wait_until(
            || std::fs::read_to_string(marker).is_ok_and(|s| s.trim().parse::<i32>().is_ok())
        ),
        "missing {}",
        marker.display()
    );
    std::fs::read_to_string(marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn assert_ended(pid: i32) {
    let live = || {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, fields)| !fields.starts_with('Z'))
        })
    };
    if !wait_until(|| !live()) {
        unsafe { raw_kill(pid, 9) };
        panic!("detached process {pid} survived");
    }
}

#[test]
fn linux_tool_lifetime_success_ends_detached_descendant() {
    let _serial = serial();
    let Some(fixture) = lifetime_fixture() else {
        return;
    };
    let marker = fixture._tmp.path().join("daemon.pid");
    daemon_marker(&fixture, &marker, false);
    let result = build_tool(&fixture, "pandora").unwrap();
    assert_ended(marked_pid(&marker));
    assert!(result.promoted, "{result:?}");
}

#[test]
fn linux_tool_lifetime_cancel_discards_output_and_unlocks() {
    use agora_core::event_sink::CancellationToken;
    use agora_core::game_tools::{self, CaptureMode};
    let _serial = serial();
    let Some(fixture) = lifetime_fixture() else {
        return;
    };
    let marker = fixture._tmp.path().join("daemon.pid");
    daemon_marker(&fixture, &marker, true);
    let cancel = CancellationToken::new();
    let started = std::time::Instant::now();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            marked_pid(&marker);
            cancel.cancel();
        });
        game_tools::run(
            &fixture.ctx,
            &fixture.instance_id,
            fixture.ctx.games.game(&game_id()).unwrap(),
            &agora_game_api::ToolId::new("pandora").unwrap(),
            CaptureMode::Auto,
            false,
            &agora_core::game_launch::SystemLauncher,
            &cancel,
        )
    })
    .unwrap();
    let elapsed = started.elapsed();
    assert_ended(marked_pid(&marker));
    assert!(elapsed < std::time::Duration::from_secs(10), "{elapsed:?}");
    assert!(
        result.cancelled && !result.promoted && result.current.is_none(),
        "{result:?}"
    );
    assert!(matches!(
        agora_core::instance_runtime::may_mutate(&fixture.ctx, &fixture.instance_id, "test"),
        agora_core::instance_runtime::MayMutate::Yes(_)
    ));
}

#[test]
fn linux_tool_lifetime_owner_killed_ends_detached_descendant() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("daemon.pid");
    let mut owner = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "linux_tool_lifetime_owner_child", "--nocapture"])
        .env("AGORA_TEST_TOOL_MARKER", &marker)
        .spawn()
        .unwrap();
    if !wait_until(|| marker.exists() || owner.try_wait().unwrap().is_some()) || !marker.exists() {
        let _ = owner.kill();
        owner.wait().unwrap();
        if std::env::var_os(KNOWN_RESTRICTED_ENV).is_some() {
            return;
        }
        panic!("the fake runner did not start");
    }
    let pid = marked_pid(&marker);
    let runner = marked_pid(&marker.with_extension("pid.runner"));
    owner.kill().unwrap();
    owner.wait().unwrap();
    assert_ended(runner);
    assert_ended(pid);
}

#[test]
fn linux_tool_lifetime_owner_child() {
    let Some(marker) = std::env::var_os("AGORA_TEST_TOOL_MARKER") else {
        return;
    };
    let marker = Path::new(&marker);
    let Some(fixture) = lifetime_fixture_in(marker.parent().unwrap()) else {
        return;
    };
    daemon_marker(&fixture, marker, true);
    build_tool(&fixture, "pandora").unwrap();
}

struct FakeWine(std::process::Child);

impl FakeWine {
    fn start(prefix: &Path, name: &str) -> Self {
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("sleep")
            .arg0(name)
            .arg("60")
            .env("WINEPREFIX", prefix)
            .spawn()
            .unwrap();
        Self(child)
    }
}

impl Drop for FakeWine {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn linux_tool_lifetime_busy_prefix_names_program_without_starting() {
    let _serial = serial();
    let Some(fixture) = lifetime_fixture() else {
        return;
    };
    let name = "Pandora Behaviour Engine+.exe";
    let mut wine = FakeWine::start(&fixture.prefix, name);
    let error = build_tool(&fixture, "pandora").unwrap_err().to_string();
    assert!(
        error.contains(name) && error.contains("Wrap Test Game"),
        "{error}"
    );
    assert!(!fixture._tmp.path().join("Steam/evidence").exists());
    assert!(wine.0.try_wait().unwrap().is_none());
}

fn build_ending_prefix(
    fixture: &Fixture,
) -> Result<agora_core::game_tools::RunOutcome, agora_core::game_tools::ToolError> {
    use agora_core::game_tools::{self, CaptureMode, ToolRunOptions, ToolScale};
    game_tools::run_while_running(
        &fixture.ctx,
        &fixture.instance_id,
        fixture.ctx.games.game(&game_id()).unwrap(),
        &agora_game_api::ToolId::new("pandora").unwrap(),
        CaptureMode::Auto,
        false,
        &agora_core::game_launch::SystemLauncher,
        &agora_core::event_sink::CancellationToken::new(),
        false,
        ToolRunOptions {
            scale: ToolScale::Auto,
            end_running: true,
        },
    )
}

#[test]
fn linux_tool_lifetime_confirmed_end_only_touches_its_prefix() {
    let _serial = serial();
    let Some(fixture) = lifetime_fixture() else {
        return;
    };
    let mut other = FakeWine::start(fixture._tmp.path(), "Other.exe");
    let mut wine = FakeWine::start(&fixture.prefix, "Pandora Behaviour Engine+.exe");
    let result = build_ending_prefix(&fixture).unwrap();
    assert!(result.promoted, "{result:?}");
    assert!(wait_until(|| wine.0.try_wait().unwrap().is_some()));
    assert!(other.0.try_wait().unwrap().is_none());
}

#[test]
fn linux_tool_lifetime_game_process_is_never_ended() {
    let _serial = serial();
    let Some(fixture) = lifetime_fixture() else {
        return;
    };
    let mut game = FakeWine::start(&fixture.prefix, "Game.bin");
    let error = build_ending_prefix(&fixture).unwrap_err().to_string();
    assert!(error.contains("Close it before running a tool"), "{error}");
    assert!(!fixture._tmp.path().join("Steam/evidence").exists());
    assert!(game.0.try_wait().unwrap().is_none());
}

#[test]
fn linux_tool_pandora_uses_normal_size_unless_scale_is_explicit() {
    use agora_core::game_tools::{self, CaptureMode, ToolScale};

    let _serial = serial();
    let fixture = Fixture::with_tools(false, true);
    if record_proton(&fixture, true).is_none() {
        return;
    }
    let item = add_content_folder(
        &fixture.ctx,
        "Pandora",
        &[(
            "Data/Pandora Behaviour Engine+/Pandora Behaviour Engine+.exe",
            b"fake tool",
        )],
    );
    add_content(&fixture.ctx, &fixture.instance_id, &item, None, None).unwrap();
    agora_core::settings::SettingsService::new(fixture.ctx.clone())
        .set_registered(
            game_tools::LINUX_TOOL_SCALE_SETTING,
            &serde_json::json!("125"),
        )
        .unwrap();
    std::fs::write(fixture.prefix.join("user.reg"), "WINE REGISTRY Version 2\n").unwrap();

    let trace = fixture._tmp.path().join("Steam/dpi-trace");
    let built = build_tool(&fixture, "pandora").unwrap();
    assert!(built.promoted, "{built:?}");
    assert!(!trace.exists(), "automatic scale ran a registry command");
    assert_eq!(
        built.dpi_warning.as_deref(),
        Some("Pandora Behaviour Engine runs at normal size: it does not draw correctly when scaled under Proton.")
    );

    let built = game_tools::run_while_running(
        &fixture.ctx,
        &fixture.instance_id,
        fixture.ctx.games.game(&game_id()).unwrap(),
        &agora_game_api::ToolId::new("pandora").unwrap(),
        CaptureMode::Auto,
        false,
        &agora_core::game_launch::SystemLauncher,
        &agora_core::event_sink::CancellationToken::new(),
        false,
        agora_core::game_tools::ToolRunOptions::from(ToolScale::Explicit(150)),
    )
    .unwrap();
    assert!(built.dpi_warning.is_none(), "{built:?}");
    assert_eq!(
        std::fs::read_to_string(trace).unwrap(),
        "add 144\ntool\ndelete\n"
    );
}

#[test]
fn linux_tool_sweeps_abandoned_views_and_keeps_live_ones() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let _serial = serial();
    let fixture = Fixture::with_tools(false, true);
    if record_proton(&fixture, true).is_none() {
        return;
    }
    let item = add_content_folder(
        &fixture.ctx,
        "Pandora",
        &[(
            "Data/Pandora Behaviour Engine+/Pandora Behaviour Engine+.exe",
            b"fake tool",
        )],
    );
    add_content(&fixture.ctx, &fixture.instance_id, &item, None, None).unwrap();
    let instance = fixture
        .ctx
        .paths
        .instance_dir(&fixture.instance_id)
        .unwrap();
    let tool_view = instance.join("tool-view-abandoned");
    let kernel_work = tool_view.join("work/work");
    std::fs::create_dir_all(&kernel_work).unwrap();
    std::fs::write(kernel_work.join("entry"), "left by overlay").unwrap();
    std::fs::set_permissions(&kernel_work, std::fs::Permissions::from_mode(0o000)).unwrap();
    let victim = fixture._tmp.path().join("keep");
    std::fs::write(&victim, "keep").unwrap();
    let link = instance.join("tool-view-link");
    symlink(&victim, &link).unwrap();
    let dead_view = instance.join("view-work.2147483647");
    std::fs::create_dir(&dead_view).unwrap();
    let mut other_process = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let reused_pid_view = instance.join(format!("view-work.{}", other_process.id()));
    std::fs::create_dir(&reused_pid_view).unwrap();
    let live_view = instance.join(format!("view-work.{}", std::process::id()));
    std::fs::create_dir_all(&live_view).unwrap();

    let outcome = build_tool(&fixture, "pandora");
    other_process.kill().unwrap();
    other_process.wait().unwrap();
    // Restore permissions for fixture cleanup when this test runs against code without the sweep.
    if kernel_work.exists() {
        std::fs::set_permissions(&kernel_work, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let outcome = outcome.unwrap();
    assert!(outcome.promoted, "{outcome:?}");
    assert!(!tool_view.exists());
    assert!(link.symlink_metadata().is_err());
    assert_eq!(std::fs::read_to_string(victim).unwrap(), "keep");
    assert!(!dead_view.exists());
    // Any live process keeps its folder, whatever the program: a game view's wrapper can run
    // under another name, and deleting its work folder breaks the running session.
    assert!(reused_pid_view.is_dir());
    assert!(live_view.is_dir());
}

#[test]
fn linux_tool_recovers_a_crashed_dpi_override_before_the_next_tool() {
    let _serial = serial();
    let fixture = Fixture::with_tools(false, true);
    if record_proton(&fixture, true).is_none() {
        return;
    }
    let item = add_content_folder(
        &fixture.ctx,
        "Pandora",
        &[(
            "Data/Pandora Behaviour Engine+/Pandora Behaviour Engine+.exe",
            b"fake tool",
        )],
    );
    add_content(&fixture.ctx, &fixture.instance_id, &item, None, None).unwrap();

    let journal = agora_core::wrap_log::last_launch_path(&fixture.ctx, &fixture.instance_id)
        .unwrap()
        .with_file_name("tool-dpi.json");
    let dpi = fixture.prefix.join("fake-dpi");
    let crash = || {
        std::fs::write(&dpi, "144").unwrap();
        std::fs::write(
            &journal,
            serde_json::to_vec(&serde_json::json!({
                "prefix": fixture.prefix.canonicalize().unwrap(),
                "original": { "Dword": 120 }
            }))
            .unwrap(),
        )
        .unwrap();
    };
    let trace = fixture._tmp.path().join("Steam/dpi-trace");
    crash();
    let built = build_tool(&fixture, "pandora").unwrap();
    assert!(built.promoted, "{built:?}");
    assert_eq!(std::fs::read_to_string(&trace).unwrap(), "add 120\ntool\n");
    assert_eq!(std::fs::read_to_string(&dpi).unwrap(), "120");
    assert!(!journal.exists());

    crash();
    let report = agora_core::startup_recovery::run_at_startup(&fixture.ctx);
    assert!(
        report
            .actions
            .iter()
            .any(|line| line.contains("Restored Windows tool DPI")),
        "{report:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&trace).unwrap(),
        "add 120\ntool\nadd 120\n"
    );
    assert_eq!(std::fs::read_to_string(dpi).unwrap(), "120");
    assert!(!journal.exists());
}

#[test]
fn linux_tool_reuses_steam_runtime_and_keeps_only_validated_pandora_output() {
    let _serial = serial();
    let fixture = Fixture::with_tools(false, true);
    let Some(proton) = record_proton(&fixture, true) else {
        return;
    };
    let item = add_content_folder(
        &fixture.ctx,
        "Pandora",
        &[(
            "Data/Pandora Behaviour Engine+/Pandora Behaviour Engine+.exe",
            b"fake tool",
        )],
    );
    add_content(&fixture.ctx, &fixture.instance_id, &item, None, None).unwrap();
    let built = build_tool(&fixture, "pandora").unwrap();
    assert!(built.promoted, "{built:?}");
    assert_eq!(
        built.written,
        ["Data/meshes/actors/character/behaviors/0_master.hkx"]
    );
    let evidence = std::fs::read_to_string(fixture._tmp.path().join("Steam/evidence")).unwrap();
    assert!(evidence.contains("\n--output\nZ:\\"), "{evidence}");
    assert!(evidence.contains("\n--tesv\nZ:\\"), "{evidence}");
    assert!(evidence.contains("\n4242\n4242\n"), "{evidence}");
    assert_eq!(
        std::fs::read(&fixture.real_config).unwrap(),
        b"player original"
    );
    assert_eq!(
        std::fs::read(&fixture.instance_config).unwrap(),
        b"instance config"
    );
    assert!(!fixture
        .install
        .join("outside-output.txt")
        .try_exists()
        .unwrap());
    std::fs::write(fixture._tmp.path().join("Steam/fail"), b"").unwrap();
    let failed = build_tool(&fixture, "pandora").unwrap();
    assert_eq!(failed.exit_code, Some(7));
    assert!(!failed.promoted);
    assert_eq!(failed.current, built.current);
    assert!(failed.offers.is_empty());
    // The same inputs failing again keep a second diagnostics folder, named for the run and not
    // for the inputs (2026-12-08: the run id and the input fingerprint were swapped, so the
    // retry's folder collided with the first one, "Directory not empty").
    let again = build_tool(&fixture, "pandora").unwrap();
    assert_eq!(again.exit_code, Some(7), "{again:?}");
    assert!(!again.promoted);
    assert_eq!(again.current, built.current);
    std::fs::remove_file(fixture._tmp.path().join("Steam/evidence")).unwrap();
    std::env::set_var(REFUSE_OVERLAY_ENV, "1");
    let refused = build_tool(&fixture, "pandora").unwrap_err().to_string();
    std::env::remove_var(REFUSE_OVERLAY_ENV);
    assert!(refused.contains(REFUSE_OVERLAY_ENV), "{refused}");
    assert!(!fixture
        ._tmp
        .path()
        .join("Steam/evidence")
        .try_exists()
        .unwrap());
    let drive = fixture.prefix.join("drive_c");
    let moved = fixture.prefix.join("renamed-drive");
    std::fs::rename(&drive, &moved).unwrap();
    let error = build_tool(&fixture, "pandora").unwrap_err().to_string();
    assert!(error.contains("drive_c"), "{error}");
    std::fs::rename(moved, drive).unwrap();
    std::fs::remove_file(&proton).unwrap();
    let error = build_tool(&fixture, "pandora").unwrap_err().to_string();
    assert!(error.contains(&proton.display().to_string()), "{error}");
}

/// Pandora ignores `--output` and writes into the game's `Data` folder (2026-12-08, Ubuntu: the
/// output folder stayed empty and the run was discarded). What it wrote there that matches its
/// declared output patterns is its output, as under the Windows capture; nothing else is kept, and
/// a failed run keeps the rest of what it wrote (its log) for diagnostics.
#[test]
fn linux_tool_collects_declared_output_written_into_the_game_view() {
    let _serial = serial();
    let fixture = Fixture::with_tools(false, true);
    let Some(_) = record_proton(&fixture, true) else {
        return;
    };
    let item = add_content_folder(
        &fixture.ctx,
        "Pandora",
        &[(
            "Data/Pandora Behaviour Engine+/Pandora Behaviour Engine+.exe",
            b"fake tool",
        )],
    );
    add_content(&fixture.ctx, &fixture.instance_id, &item, None, None).unwrap();
    std::fs::write(fixture._tmp.path().join("Steam/ignore-output"), b"").unwrap();
    let built = build_tool(&fixture, "pandora").unwrap();
    assert!(built.promoted, "{built:?}");
    assert_eq!(
        built.written,
        ["Data/Meshes/actors/character/behaviors/0_master.hkx"]
    );
    assert!(!fixture
        .install
        .join("Data/Engine.log")
        .try_exists()
        .unwrap());

    std::fs::write(fixture._tmp.path().join("Steam/fail"), b"").unwrap();
    let failed = build_tool(&fixture, "pandora").unwrap();
    assert!(!failed.promoted);
    assert_eq!(failed.current, built.current);
    let kept = failed.failed_folder.expect("a failed run is kept");
    assert_eq!(
        std::fs::read_to_string(kept.join("view-writes/Data/Engine.log")).unwrap(),
        "engine log\n"
    );
}

#[test]
fn linux_tool_overlays_pgpatcher_config_with_proton_and_no_runtime() {
    let _serial = serial();
    let fixture = Fixture::with_tools(false, true);
    let Some(_) = record_proton(&fixture, false) else {
        return;
    };
    let original = br#"{"params":{"output":{"dir":"keep this"},"custom":true}}"#;
    let item = add_content_folder(
        &fixture.ctx,
        "PGPatcher",
        &[
            ("Data/PGPatcher/PGPatcher.exe", b"fake tool"),
            ("Data/PGPatcher/cfg/settings.json", original),
        ],
    );
    add_content(&fixture.ctx, &fixture.instance_id, &item, None, None).unwrap();
    let built = build_tool(&fixture, "pgpatcher").unwrap();
    assert!(built.promoted, "{built:?}");
    let evidence =
        std::fs::read_to_string(fixture._tmp.path().join("Steam/evidence.json")).unwrap();
    let settings: serde_json::Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(
        settings["params"]["game"]["dir"],
        format!(
            "Z:{}",
            fixture.install.display().to_string().replace('/', "\\")
        )
    );
    assert!(settings["params"]["output"]["dir"]
        .as_str()
        .unwrap()
        .starts_with("Z:\\"));
    assert_eq!(settings["params"]["custom"], true);
    let source = agora_core::game_deploy::visible_file_source(
        &fixture.ctx,
        &fixture.instance_id,
        &test_definition(),
        agora_core::game_deploy::DeployMode::Virtual,
        "Data/PGPatcher/cfg/settings.json",
    )
    .unwrap()
    .unwrap();
    assert_eq!(std::fs::read(source).unwrap(), original);
}

#[test]
fn no_command_is_an_error() {
    let _serial = serial();
    let tmp = tempfile::Builder::new()
        .prefix("agora-linux-wrap-empty-")
        .tempdir_in("/tmp")
        .unwrap();
    let def = test_definition();
    let ctx = create_context(&tmp, &def);
    let host = QuickJsHost::new();
    let live = agora_core::crash_live::LivePacks {
        packs: &[],
        built_in: &[],
        host: &host,
        instances: None,
    };
    let error = game_wrap::wrap(&ctx, &live, &[]).expect_err("no command is not a wrapper run");
    assert!(matches!(error, WrapError::NoCommand), "{error}");
}

#[test]
fn without_an_instance_the_command_runs_untouched_and_says_why() {
    let _serial = serial();
    let fixture = Fixture::new();
    let out = fixture._tmp.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let marker = out.join("passthrough");
    let command = fixture._tmp.path().join("plain.sh");
    script(
        &command,
        &format!("printf ran > '{}'\nexit 7\n", marker.display()),
    );
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);
    let outcome = game_wrap::wrap(
        &fixture.ctx,
        &live,
        &[command.display().to_string(), "an-argument".into()],
    )
    .unwrap();
    match outcome {
        WrapOutcome::PassedThrough { reason, exit_code } => {
            assert!(reason.contains("no pending launch"), "{reason}");
            assert_eq!(exit_code, Some(7));
        }
        other => panic!("the command should have run untouched: {other:?}"),
    }
    assert_eq!(std::fs::read(&marker).unwrap(), b"ran");
}

#[test]
fn the_pending_launch_picks_the_instance_opens_the_session_and_mounts_user_files() {
    let _serial = serial();
    let fixture = Fixture::new();
    fixture.pending();
    let out = fixture._tmp.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let merged = out.join("merged");
    let config_read = out.join("config-read");
    let command = fixture._tmp.path().join("fake-proton.sh");
    script(
        &command,
        &format!(
            "set -e\ncat '{install}/mod.txt' > '{merged}'\ncat '{config}' > '{config_read}'\nprintf 'game wrote' > '{config}'\nexit 0\n",
            install = fixture.install.display(),
            merged = merged.display(),
            config = fixture.real_config.display(),
            config_read = config_read.display(),
        ),
    );
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);
    let outcome = game_wrap::wrap(&fixture.ctx, &live, &[command.display().to_string()]).unwrap();
    let Some(WrapOutcome::Ran {
        instance_id,
        exit_code,
        ..
    }) = ran_or_skip(outcome)
    else {
        return;
    };
    assert_eq!(instance_id, fixture.instance_id);
    assert_eq!(exit_code, Some(0));

    assert_eq!(std::fs::read(&merged).unwrap(), b"mod output");
    assert_eq!(std::fs::read(&config_read).unwrap(), b"instance config");
    // The bind mount is the instance's copy, and the player's real file is untouched.
    assert_eq!(
        std::fs::read(&fixture.real_config).unwrap(),
        b"player original"
    );
    assert_eq!(
        std::fs::read(&fixture.instance_config).unwrap(),
        b"game wrote"
    );

    let (session, ended_at, verdict) = latest_session(&fixture.ctx, &fixture.instance_id);
    assert!(!session.is_empty());
    assert!(ended_at.is_some(), "the wrapper must close its session");
    assert_eq!(verdict.as_deref(), Some("{\"kind\":\"normal\"}"));
}

#[test]
fn a_missing_instance_copy_is_seeded_from_the_players_file() {
    let _serial = serial();
    let fixture = Fixture::new();
    fixture.pending();
    std::fs::remove_file(&fixture.instance_config).unwrap();
    let out = fixture._tmp.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let read = out.join("read");
    let command = fixture._tmp.path().join("fake-proton-seed.sh");
    script(
        &command,
        &format!(
            "set -e\ncat '{config}' > '{read}'\nprintf 'game wrote' > '{config}'\n",
            config = fixture.real_config.display(),
            read = read.display(),
        ),
    );
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);
    let outcome = game_wrap::wrap(&fixture.ctx, &live, &[command.display().to_string()]).unwrap();
    let Some(WrapOutcome::Ran { .. }) = ran_or_skip(outcome) else {
        return;
    };

    assert_eq!(
        std::fs::read(&read).unwrap(),
        b"player original",
        "the first launch must see the player's settings"
    );
    assert_eq!(
        std::fs::read(&fixture.real_config).unwrap(),
        b"player original",
        "the player's real file was changed"
    );
    assert_eq!(
        std::fs::read(&fixture.instance_config).unwrap(),
        b"game wrote"
    );
}

#[test]
fn the_pending_skip_answer_reaches_the_view_and_its_step_down() {
    let _serial = serial();
    let fixture = Fixture::new();
    let outside = fixture._tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("mod.txt.wh"), b"outside marker").unwrap();
    let upper = fixture
        .ctx
        .paths
        .instance_dir(&fixture.instance_id)
        .unwrap()
        .join("writable");
    std::fs::create_dir_all(&upper).unwrap();
    std::os::unix::fs::symlink(&outside, upper.join(".agvfs-wh")).unwrap();
    let ran = fixture._tmp.path().join("ran");
    let command = fixture._tmp.path().join("fake-proton-skip.sh");
    script(&command, &format!("printf ran > '{}'", ran.display()));
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);
    let command = [command.display().to_string()];

    fixture.pending();
    assert!(matches!(
        game_wrap::wrap(&fixture.ctx, &live, &command),
        Err(WrapError::View(agora_core::linux_view::ViewError::Deploy(
            agora_core::game_deploy::DeployError::RedirectedFolder { .. }
        )))
    ));
    assert!(!ran.exists());
    let last = agora_core::wrap_log::read_last_launch(&fixture.ctx, &fixture.instance_id).unwrap();
    assert!(last.retry.unwrap().skip_redirected);

    fixture.pending_for(&fixture.instance_id, false, true);
    let previous_refusal = std::env::var_os(REFUSE_OVERLAY_ENV);
    std::env::set_var(REFUSE_OVERLAY_ENV, "1");
    let answer = game_wrap::wrap(&fixture.ctx, &live, &command);
    if let Some(previous) = previous_refusal {
        std::env::set_var(REFUSE_OVERLAY_ENV, previous);
    } else {
        std::env::remove_var(REFUSE_OVERLAY_ENV);
    }
    let answer = answer.unwrap();
    assert!(matches!(
        answer,
        WrapOutcome::Ran {
            stepped_down: Some(_),
            exit_code: Some(0),
            ..
        }
    ));
    assert_eq!(std::fs::read(ran).unwrap(), b"ran");
    assert_eq!(
        std::fs::read(outside.join("mod.txt.wh")).unwrap(),
        b"outside marker"
    );
    let farm = agora_core::game_deploy::deployment_dir(&fixture.ctx, &fixture.instance_id)
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(farm.join("mod.txt")).unwrap(), b"mod output");
}

#[test]
fn the_wrapper_never_creates_a_file_in_the_real_prefix() {
    let _serial = serial();
    let fixture = Fixture::new();
    fixture.pending();
    std::fs::remove_file(&fixture.real_config).unwrap();
    std::fs::remove_file(&fixture.instance_config).unwrap();
    let out = fixture._tmp.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let seen = out.join("seen");
    let command = fixture._tmp.path().join("fake-proton-absent.sh");
    script(
        &command,
        &format!(
            "if [ -e '{config}' ]; then printf present; else printf missing; fi > '{seen}'\n",
            config = fixture.real_config.display(),
            seen = seen.display(),
        ),
    );
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);
    let outcome = game_wrap::wrap(&fixture.ctx, &live, &[command.display().to_string()]).unwrap();
    let Some(WrapOutcome::Ran { .. }) = ran_or_skip(outcome) else {
        return;
    };

    assert_eq!(
        std::fs::read(&seen).unwrap(),
        b"missing",
        "the wrapper created the real file before the game ran"
    );
    assert!(
        !fixture.real_config.exists(),
        "the wrapper created a file in the real prefix"
    );
    assert!(
        !fixture.instance_config.exists(),
        "the wrapper created an empty instance copy for a file neither side has"
    );
}

#[test]
fn an_instance_copy_is_not_bound_when_the_real_file_is_absent() {
    let _serial = serial();
    let fixture = Fixture::new();
    fixture.pending();
    std::fs::remove_file(&fixture.real_config).unwrap();
    let command = fixture._tmp.path().join("fake-proton-copy-only.sh");
    script(&command, "exit 0\n");
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);
    let outcome = game_wrap::wrap(&fixture.ctx, &live, &[command.display().to_string()]).unwrap();
    let Some(WrapOutcome::Ran { .. }) = ran_or_skip(outcome) else {
        return;
    };

    assert!(
        !fixture.real_config.exists(),
        "the wrapper created the bind target in the real prefix"
    );
    assert_eq!(
        std::fs::read(&fixture.instance_config).unwrap(),
        b"instance config"
    );
}

#[test]
fn a_broken_proton_prefix_stops_the_launch_with_its_reason() {
    let _serial = serial();
    let fixture = Fixture::new();
    fixture.pending();
    // Steam has used this app (its compatdata folder exists), but the prefix is gone.
    std::fs::remove_dir_all(&fixture.prefix).unwrap();
    let out = fixture._tmp.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let marker = out.join("ran");
    let command = fixture._tmp.path().join("fake-proton-noprefix.sh");
    script(&command, &format!("printf ran > '{}'\n", marker.display()));
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);
    let error = game_wrap::wrap(&fixture.ctx, &live, &[command.display().to_string()])
        .expect_err("a missing Proton prefix must stop the launch, not use the Linux home");
    match error {
        WrapError::Prefix(reason) => assert!(
            reason.contains("Proton prefix"),
            "the reason must name the prefix: {reason}"
        ),
        other => panic!("expected a prefix error, got {other:?}"),
    }
    assert!(!marker.exists(), "the command ran without its prefix");
}

#[test]
fn a_stop_signal_restores_the_files_before_the_wrapper_exits() {
    let _serial = serial();
    struct ClearEnv;
    impl Drop for ClearEnv {
        fn drop(&mut self) {
            std::env::remove_var(REFUSE_OVERLAY_ENV);
        }
    }
    std::env::set_var(REFUSE_OVERLAY_ENV, "1");
    let _clear = ClearEnv;

    let fixture = Fixture::new();
    fixture.pending();
    let out = fixture._tmp.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let started = out.join("started");
    let release = out.join("release");
    let command = fixture._tmp.path().join("fake-proton-stop.sh");
    script(
        &command,
        &format!(
            "set -e\nprintf 'game wrote' > '{config}'\nprintf started > '{started}'\nwhile [ ! -e '{release}' ]; do sleep 0.02; done\n",
            config = fixture.real_config.display(),
            started = started.display(),
            release = release.display(),
        ),
    );
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);

    // Steam's Stop: SIGTERM to the wrapper once the game is up.
    let wrapper = std::process::id() as i32;
    let wait_for = started.clone();
    let stopper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !wait_for.exists() {
            if std::time::Instant::now() > deadline {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        unsafe { raw_kill(wrapper, SIGTERM) };
    });
    let outcome = game_wrap::wrap(&fixture.ctx, &live, &[command.display().to_string()]).unwrap();
    stopper.join().unwrap();

    match outcome {
        WrapOutcome::Ran {
            exit_code,
            stepped_down: Some(reason),
            restore_error,
            ..
        } => {
            assert!(reason.contains(REFUSE_OVERLAY_ENV), "{reason}");
            assert_ne!(
                exit_code,
                Some(0),
                "a stopped wrapper must not report success"
            );
            assert_eq!(restore_error, None, "the restore failed: {restore_error:?}");
        }
        other => panic!("expected a step-down run: {other:?}"),
    }
    assert_eq!(
        std::fs::read(&fixture.real_config).unwrap(),
        b"player original",
        "the player's file was not put back after a stop"
    );
    assert_eq!(
        std::fs::read(&fixture.instance_config).unwrap(),
        b"game wrote"
    );
}

#[test]
fn a_restore_failure_after_a_step_down_is_reported() {
    let _serial = serial();
    struct ClearEnv;
    impl Drop for ClearEnv {
        fn drop(&mut self) {
            std::env::remove_var(REFUSE_OVERLAY_ENV);
        }
    }
    std::env::set_var(REFUSE_OVERLAY_ENV, "1");
    let _clear = ClearEnv;

    let fixture = Fixture::new();
    fixture.pending();
    let out = fixture._tmp.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let started = out.join("started");
    let release = out.join("release");
    let command = fixture._tmp.path().join("fake-proton-restore-fails.sh");
    script(
        &command,
        &format!(
            "set -e\nprintf 'game wrote' > '{config}'\nprintf started > '{started}'\nwhile [ ! -e '{release}' ]; do sleep 0.02; done\n",
            config = fixture.real_config.display(),
            started = started.display(),
            release = release.display(),
        ),
    );
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);

    // Corrupt the backup the restore trusts, so putting the player's file back fails.
    let backup = fixture
        .ctx
        .paths
        .user_files_backup_dir(game_id().as_str(), "steam")
        .join("0");
    let wait_for = started.clone();
    let tamper = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !wait_for.exists() {
            if std::time::Instant::now() > deadline {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::write(&backup, b"tampered").unwrap();
        std::fs::write(&release, b"").unwrap();
    });
    let outcome = game_wrap::wrap(&fixture.ctx, &live, &[command.display().to_string()]).unwrap();
    tamper.join().unwrap();

    match outcome {
        WrapOutcome::Ran { restore_error, .. } => {
            let error = restore_error.expect("a failed restore must be reported, not discarded");
            assert!(
                error.to_ascii_lowercase().contains("backup")
                    || error.to_ascii_lowercase().contains("match"),
                "the reported failure must name the problem: {error}"
            );
        }
        other => panic!("expected a step-down run: {other:?}"),
    }
    // Nothing was put back, so the player's file is still the game's write and the instance
    // keeps its own copy for the next restore.
    assert_eq!(std::fs::read(&fixture.real_config).unwrap(), b"game wrote");
    assert_eq!(
        std::fs::read(&fixture.instance_config).unwrap(),
        b"instance config"
    );
}

#[test]
fn a_relative_write_lands_in_the_view_not_the_real_game_folder() {
    let _serial = serial();
    let fixture = Fixture::new();
    fixture.pending();
    let command = fixture._tmp.path().join("fake-proton-relative.sh");
    script(
        &command,
        "set -e\nprintf 'relative write' > relative-from-view.txt\nexit 0\n",
    );
    std::env::set_var("SteamAppId", "4242");
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &[], &host);

    // Steam starts the command with the game folder as its working directory. The inherited
    // cwd stays on the folder underneath the mount unless the view re-enters it.
    let _restore = RestoreDirectory(std::env::current_dir().unwrap());
    std::env::set_current_dir(&fixture.install).unwrap();
    let outcome = game_wrap::wrap(&fixture.ctx, &live, &[command.display().to_string()]).unwrap();
    let Some(WrapOutcome::Ran { .. }) = ran_or_skip(outcome) else {
        return;
    };

    assert!(
        !fixture.install.join("relative-from-view.txt").exists(),
        "the relative write landed in the real game folder, not the view"
    );
    let writable = fixture
        .ctx
        .paths
        .instance_dir(&fixture.instance_id)
        .unwrap()
        .join("writable");
    assert_eq!(
        std::fs::read(writable.join("relative-from-view.txt")).unwrap(),
        b"relative write"
    );
}

#[test]
fn a_crash_log_written_in_the_prefix_gets_an_answer() {
    let _serial = serial();
    let fixture = Fixture::new();
    fixture.pending();
    let crash_log = fixture.crash_log();
    let command = fixture._tmp.path().join("fake-proton-crash.sh");
    script(
        &command,
        &format!(
            "printf 'an invented crash\\n' > '{}'\nexit 1\n",
            crash_log.display()
        ),
    );
    std::env::set_var("SteamAppId", "4242");
    let built_in = vec![crash_pack()];
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &built_in, &host);
    let outcome = game_wrap::wrap(&fixture.ctx, &live, &[command.display().to_string()]).unwrap();
    let Some(WrapOutcome::Ran { exit_code, .. }) = ran_or_skip(outcome) else {
        return;
    };
    assert_eq!(exit_code, Some(1));
    assert!(
        crash_log.is_file(),
        "the script wrote its log in the prefix"
    );

    let conn = agora_core::db::local_state_connection(&fixture.ctx.paths.local_state_db()).unwrap();
    let (session, _, _) = latest_session(&fixture.ctx, &fixture.instance_id);
    let answer = agora_core::crash_live::answer_for_session(&conn, &session)
        .unwrap()
        .expect("a crash inside the session must get an answer");
    let agora_core::crash_live::StoredAnswer::Analyzed { answer, files, .. } = answer.answer else {
        panic!("expected an analyzed answer, got {:?}", answer.answer);
    };
    assert!(
        answer.findings.iter().any(|finding| finding
            .headline
            .get("en")
            .is_some_and(|line| line.contains("invented crash log"))),
        "the invented rule must fire: findings {:?}, could_not_check {:?}, artifacts {:?}, files {:?}",
        answer.findings,
        answer.could_not_check,
        answer.artifacts,
        files
    );
}

#[test]
fn crash_investigate_search_finds_a_log_inside_the_proton_prefix() {
    let _serial = serial();
    let fixture = Fixture::new();
    let crash_log = fixture.crash_log();
    std::fs::create_dir_all(crash_log.parent().unwrap()).unwrap();
    std::fs::write(&crash_log, b"an invented crash\n").unwrap();

    let built_in = vec![crash_pack()];
    let host = QuickJsHost::new();
    let live = fixture.live(&[], &built_in, &host);
    let window = agora_core::crash_live::investigation_window(&fixture.ctx, &fixture.instance_id);
    let session = agora_core::crash_engine::evidence::CrashSession {
        session_id: format!("investigate-{}", fixture.instance_id),
        pid: None,
        working_dir: None,
        window,
    };
    let evidence = agora_core::crash_live::collect_instance_evidence(
        &fixture.ctx,
        &fixture.instance_id,
        &live,
        &session,
        &[],
    )
    .expect("the shared search must read the instance");
    assert_eq!(
        evidence.game_packs().count(),
        1,
        "the invented crash pack must apply to the instance"
    );

    let files = evidence.files();
    let found = files
        .iter()
        .find(|file| file.name == "crash.log")
        .unwrap_or_else(|| {
            panic!(
                "the shared search used by crash investigate must find the prefix's crash.log, \
                 found {:?}",
                files.iter().map(|file| &file.name).collect::<Vec<_>>()
            )
        });
    assert_eq!(found.bytes, b"an invented crash\n");
    assert!(
        evidence
            .collection
            .bound
            .iter()
            .any(|bound| bound.path == crash_log),
        "the evidence must be read from the Proton prefix, not from the Linux home folders"
    );
}

#[test]
fn the_untested_launcher_line_is_the_one_the_cli_prints() {
    // The Steam + Proton route no longer warns: the owner ran Skyrim with SKSE and plugin mods
    // through Steam + Proton on Ubuntu (2026-12-05). The other-launcher route has not been run,
    // so its line stays and the CLI prints this exact text.
    assert_eq!(
        LAUNCHER_UNTESTED,
        "Launching through an external Wine or Proton launcher on Linux has not been tested on real hardware yet."
    );
}
