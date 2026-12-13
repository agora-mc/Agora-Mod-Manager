//! Speed benchmark for deploying and launching a large instance (MASTER_SPEC §26.5).
//!
//! Run with `cargo test -p agora-core --test game_deploy_speed_bench -- --ignored --nocapture`.
//!
//! It builds a synthetic instance under a temp data root (`AGORA_BENCH_ROOT`, default
//! `D:\Agora-bench\perfdeploy-data`, which must be on the same volume as the install so links work),
//! then times: the planner; the first link deploy; an up-to-date deploy; and the launch preparation
//! up to the point where a game would start, both on a fresh instance (builds the links) and on a
//! deployed one (up to date). It counts the plans each step makes. Nothing here starts a game.
//!
//! Sizes: `AGORA_BENCH_ITEMS` content items (default 300), `AGORA_BENCH_FILES` small files per item
//! (default 400), `AGORA_BENCH_BASE_FILES` base files (default 3000).

// This bench uses only the data root of the shared fixtures.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agora_core::ctx::CoreContext;
use agora_core::game_base::BaseMode;
use agora_core::game_deploy::{add_content, deploy, plan, undeploy, DeployMode, DeployOutcome};
use agora_core::game_discovery::{DiscoveredInstall, DiscoveryReport, InstallCapabilities};
use agora_core::game_instance::{create, prepare_launch_with, GameInstanceRecord, LaunchOptions};
use agora_core::game_launch::{LaunchError, LaunchedGame, Launcher, PreparedLaunch};
use agora_core::game_registry::{
    GameRegistry, IdentifiedInstall, PackageSource, RuntimeResolution,
};
use agora_game_api::{
    DeploymentStrategy, GameDefinition, GameId, GamePackage, GamePath, InstallId, InstallKind,
    LaunchRecipe, LaunchValue, PackageDefinition, RelPath, RuntimeIdentity, StoreId,
    StoreIdentifier,
};

use crate::common::data_root::DataRoot;

struct BenchPackage(PackageDefinition);

impl GamePackage for BenchPackage {
    fn definition(&self) -> &PackageDefinition {
        &self.0
    }
    fn load_order_rules<'a>(
        &'a self,
        _context: agora_game_api::GameContext,
        _list_id: &'a str,
    ) -> agora_game_api::GameFuture<'a, Option<agora_game_api::LoadOrderRulesReply>> {
        Box::pin(async { Ok(Some(agora_game_api::LoadOrderRulesReply::default())) })
    }
}

/// A launcher that must never be asked to start a game: the benchmark stops after preparation.
struct NoStart;

impl Launcher for NoStart {
    fn locate_vfs_dll(&self) -> Result<PathBuf, String> {
        Err("the benchmark runs on links, not the virtual file system".into())
    }

    fn launch(&self, _prepared: &PreparedLaunch) -> Result<LaunchedGame, LaunchError> {
        panic!("the benchmark must not start a game");
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn bench_definition() -> GameDefinition {
    GameDefinition {
        long_path_aware: false,
        snapshot: None,
        mo2_game_name: None,
        import_ids: Default::default(),
        session: Default::default(),
        id: GameId::new("bench-game").unwrap(),
        extends: None,
        name: "Bench Game".into(),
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
                value: "-bench".into(),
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

fn register(def: GameDefinition) -> Arc<GameRegistry> {
    let mut builder = GameRegistry::builder();
    let pkg_def = PackageDefinition {
        id: format!("bench.{}", def.id),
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
                crate_name: "bench".into(),
            },
            Arc::new(BenchPackage(pkg_def)),
        )
        .expect("register bench package");
    Arc::new(builder.build())
}

fn make_install(install_dir: &Path, def: &GameDefinition) -> IdentifiedInstall {
    let store_id = StoreId::new("steam").unwrap();
    let runtime = RuntimeIdentity {
        game: def.id.clone(),
        store: store_id.clone(),
        version: "1.0.0".into(),
        build: None,
    };
    let detector = agora_core::game_discovery::volume::VolumeDetector::new();
    let volume = detector.get_volume_info(install_dir);
    let discovered = DiscoveredInstall {
        store: store_id,
        product: "12345".into(),
        name: "Bench Game".into(),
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
        volume,
    };
    IdentifiedInstall {
        game: runtime.game.clone(),
        install_id: InstallId::new("steam:12345").unwrap(),
        discovered,
        add_ons: vec![],
        runtime: RuntimeResolution::Identified {
            runtime,
            source: "executable".into(),
        },
    }
}

/// A game install with `base_files` small files under `Data/base`.
fn write_install(install_dir: &Path, base_files: usize) {
    std::fs::write(install_dir.join("Game.exe"), b"fake game binary").unwrap();
    std::fs::write(install_dir.join("writeable_base.txt"), b"writable").unwrap();
    let base_dir = install_dir.join("Data").join("base");
    std::fs::create_dir_all(&base_dir).unwrap();
    std::fs::write(install_dir.join("Data").join("Bench.bsa"), b"BSA DATA").unwrap();
    for k in 0..base_files {
        std::fs::write(base_dir.join(format!("b{k:05}.bin")), vec![b'b'; 200]).unwrap();
    }
}

/// One content item: `files` small unique files under `Data/mod<n>`, and one config file (a copy).
fn write_mod(dir: &Path, n: usize, files: usize) {
    let mod_dir = dir.join("Data").join(format!("mod{n:03}"));
    std::fs::create_dir_all(&mod_dir).unwrap();
    for k in 0..files {
        let text = format!("item {n} file {k} ");
        let mut body = text.into_bytes();
        body.resize(256, b'.');
        std::fs::write(mod_dir.join(format!("f{k:03}.dat")), body).unwrap();
    }
    std::fs::write(mod_dir.join("config.ini"), format!("[mod{n}]\nvalue=1\n")).unwrap();
}

fn add_item(ctx: &CoreContext, n: usize, files: usize) -> String {
    let dir = tempfile::tempdir().unwrap();
    write_mod(dir.path(), n, files);
    let outcome =
        agora_core::content_store::add_folder(ctx, dir.path(), Some(&format!("Mod{n:03}")))
            .unwrap();
    outcome.item().item_id.clone()
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let out = f();
    (out, start.elapsed())
}

fn plans_during<T>(ctx: &CoreContext, f: impl FnOnce() -> T) -> (T, usize) {
    let before = ctx.test_seams.plan_calls();
    let out = f();
    (out, ctx.test_seams.plan_calls() - before)
}

fn secs(d: Duration) -> String {
    format!("{:.3} s", d.as_secs_f64())
}

fn no_discovery() -> DiscoveryReport {
    DiscoveryReport {
        installs: vec![],
        warnings: vec![],
    }
}

#[test]
#[ignore = "benchmark: run with --ignored --nocapture"]
fn deploy_and_launch_timings() {
    let items = env_usize("AGORA_BENCH_ITEMS", 300);
    let files = env_usize("AGORA_BENCH_FILES", 400);
    let base_files = env_usize("AGORA_BENCH_BASE_FILES", 3000);

    let root = std::env::var_os("AGORA_BENCH_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"D:\Agora-bench\perfdeploy-data"));
    std::fs::create_dir_all(&root).unwrap();
    // AGORA_BENCH_KEEP=1 keeps the synthetic data between runs, in a folder named for its sizes. A
    // run that finds the folder's marker reuses the imported content (the slow part) instead of
    // importing it again. Delete the folder when done.
    let keep = env_usize("AGORA_BENCH_KEEP", 0) == 1;
    // A plain run's data root is removed when the run ends, protected objects included.
    let _scratch = (!keep).then(|| DataRoot::in_dir(&root, "bench-"));
    let dir: PathBuf = match &_scratch {
        Some(scratch) => scratch.path().to_path_buf(),
        None => root.join(format!("keep-{items}x{files}-{base_files}")),
    };
    std::fs::create_dir_all(&dir).unwrap();
    let reuse = keep && dir.join("ready").exists();
    let tmp_path = dir.clone();

    let mut def = bench_definition();
    if env_usize("AGORA_BENCH_PLUGINS", 0) == 1 {
        // A game with a plugin list under the Creation Engine rules, as Skyrim has: the launch checks the
        // load order, and that check reads the installed plugins from a plan.
        def.load_orders = vec![agora_game_api::LoadOrderDefinition {
            id: "plugins".into(),
            name: "Plugins".into(),
            file: RelPath::new("user/Plugins.txt").unwrap(),
            destination: Default::default(),
            items: agora_game_api::LoadOrderItems {
                folder: RelPath::new("Data").unwrap(),
                patterns: vec!["*.esp".into(), "*.esm".into()],
                folders: false,
            },
            format: agora_game_api::LoadOrderFormat::Lines {
                active_prefix: String::new(),
                header: vec![],
            },
            rules: agora_game_api::LoadOrderRules {
                kind: "script".into(),
                entry: None,
                implicit: vec![],
                implicit_list_file: None,
                sorter: None,
                overlaps: None,
            },

            intro: None,
            item_heading: None,
        }];
        def.user_files = vec![agora_game_api::UserFileMapping::new(
            GamePath::UserData {
                location: agora_game_api::UserDataLocation::LocalAppData,
                path: RelPath::new("Bench Game/Plugins.txt").unwrap(),
            },
            RelPath::new("user/Plugins.txt").unwrap(),
            agora_game_api::UserFileStrategy::JournaledSwap,
        )
        .with_stores(vec![StoreId::steam()])];
    }
    let ctx = CoreContext::for_testing(tmp_path.join("app_data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let ctx = ctx.with_games(register(def.clone()));

    let install_dir = tmp_path.join("install");
    if !reuse {
        std::fs::create_dir_all(&install_dir).unwrap();
        write_install(&install_dir, base_files);
    }
    let install = make_install(&install_dir, &def);

    let (inst_a, t_base): (GameInstanceRecord, Duration) = timed(|| {
        create(
            &ctx,
            &install,
            &def,
            "BenchA",
            None,
            BaseMode::Linked,
            &|_| {},
        )
        .expect("create instance A")
    });

    let (item_ids, t_content) = timed(|| {
        if reuse {
            std::fs::read_to_string(dir.join("items.txt"))
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>()
        } else {
            (0..items)
                .map(|n| add_item(&ctx, n, files))
                .collect::<Vec<_>>()
        }
    });
    if keep && !reuse {
        std::fs::write(
            dir.join("items.txt"),
            item_ids.join(
                "
",
            ),
        )
        .unwrap();
        std::fs::write(dir.join("ready"), "ready").unwrap();
    }
    let (_, t_layers) = timed(|| {
        for id in &item_ids {
            add_content(&ctx, &inst_a.instance_id, id, None, None).unwrap();
        }
    });

    let id_a = inst_a.instance_id.clone();
    let ((planned, t_plan), plans_plan) = plans_during(&ctx, || {
        timed(|| plan(&ctx, &id_a, &def, DeployMode::Links).unwrap())
    });
    // A step that was meant to plan and did not would print a fast time and count zero plans; the
    // table would read as a measurement of nothing.
    assert!(plans_plan > 0, "the plan step ran no planner");
    let planned_files = planned.files.len();

    // First link deploy: builds the farm.
    let (outcome_build, t_build) = timed(|| deploy(&ctx, &id_a, &def, DeployMode::Links).unwrap());
    assert!(matches!(outcome_build, DeployOutcome::Built { .. }));

    // Up-to-date deploy: the check that decides nothing needs building.
    let (outcome_same, t_same) = timed(|| deploy(&ctx, &id_a, &def, DeployMode::Links).unwrap());
    assert!(matches!(outcome_same, DeployOutcome::UpToDate { .. }));

    let options = LaunchOptions {
        deployment: Some(DeployMode::Links),
        ..Default::default()
    };
    let launcher = NoStart;

    // Launch preparation on the up-to-date deployment (the common case).
    let (prep_same, plans_same) = plans_during(&ctx, || {
        timed(|| {
            prepare_launch_with(&ctx, &id_a, &def, options.clone(), &no_discovery, &launcher)
                .expect("prepare launch on the deployed instance")
        })
    });
    let (_prepared_same, t_prep_same) = prep_same;

    // Launch preparation on a fresh instance: builds the farm, the first launch.
    let inst_b = create(
        &ctx,
        &install,
        &def,
        "BenchB",
        None,
        BaseMode::Linked,
        &|_| {},
    )
    .expect("create instance B");
    for id in &item_ids {
        add_content(&ctx, &inst_b.instance_id, id, None, None).unwrap();
    }
    let (prep_first, plans_first) = plans_during(&ctx, || {
        timed(|| {
            prepare_launch_with(
                &ctx,
                &inst_b.instance_id,
                &def,
                options.clone(),
                &no_discovery,
                &launcher,
            )
            .expect("first launch preparation")
        })
    });
    let (_prepared_first, t_prep_first) = prep_first;

    // A plan change on the deployed instance A: ~150 files arrive in one new layer. The deploy
    // updates the farm in place; the full rebuild of the same plan is an undeploy (harvest and
    // delete) and a deploy (build), which is what every plan change cost before.
    let extra_files = env_usize("AGORA_BENCH_CHANGE_FILES", 150);
    let extra_id = add_item(&ctx, items, extra_files);
    add_content(&ctx, &id_a, &extra_id, None, None).unwrap();
    let ((outcome_inc, t_inc), plans_inc) = plans_during(&ctx, || {
        timed(|| deploy(&ctx, &id_a, &def, DeployMode::Links).unwrap())
    });
    assert!(
        matches!(outcome_inc, DeployOutcome::Built { .. }),
        "{outcome_inc:?}"
    );
    assert!(
        plans_inc > 0,
        "the in-place update step ran no planner; the row would measure nothing"
    );
    let (_, t_undeploy) = timed(|| undeploy(&ctx, &id_a).unwrap());
    let (outcome_full, t_full) = timed(|| deploy(&ctx, &id_a, &def, DeployMode::Links).unwrap());
    assert!(
        matches!(outcome_full, DeployOutcome::Built { kept: 0, .. }),
        "{outcome_full:?}"
    );
    let (inc_placed, inc_kept, inc_removed) = match &outcome_inc {
        DeployOutcome::Built {
            linked,
            copied,
            kept,
            removed,
            ..
        } => (linked + copied, *kept, *removed),
        DeployOutcome::UpToDate { .. } => (0, 0, 0),
    };

    let (linked, copied) = match outcome_build {
        DeployOutcome::Built { linked, copied, .. } => (linked, copied),
        DeployOutcome::UpToDate { .. } => (0, 0),
    };

    println!();
    println!(
        "== bench: {items} items x {files} files, {base_files} base files, plugin list: {}; {planned_files} planned files ({linked} linked, {copied} copied)",
        !def.load_orders.is_empty()
    );
    println!(
        "setup (not timed in the table): base {}, content import {}, add to instance {}",
        secs(t_base),
        secs(t_content),
        secs(t_layers)
    );
    println!("{:<34} {:>12} {:>8}", "step", "time", "plans");
    println!("{:<34} {:>12} {:>8}", "plan", secs(t_plan), plans_plan);
    println!(
        "{:<34} {:>12} {:>8}",
        "first link deploy (builds)",
        secs(t_build),
        "-"
    );
    println!(
        "{:<34} {:>12} {:>8}",
        "up-to-date deploy",
        secs(t_same),
        "-"
    );
    println!(
        "{:<34} {:>12} {:>8}",
        "launch prep, up to date",
        secs(t_prep_same),
        plans_same
    );
    println!(
        "{:<34} {:>12} {:>8}",
        "launch prep, first (builds)",
        secs(t_prep_first),
        plans_first
    );
    println!();
    println!(
        "== plan change: {extra_files} files added to a deployed instance of {planned_files} planned files"
    );
    println!("   in place: {inc_placed} placed, {inc_kept} kept, {inc_removed} removed");
    println!("{:<34} {:>12} {:>8}", "step", "time", "plans");
    println!(
        "{:<34} {:>12} {:>8}",
        "deploy, in place",
        secs(t_inc),
        plans_inc
    );
    println!(
        "{:<34} {:>12} {:>8}",
        "full rebuild: undeploy (harvest)",
        secs(t_undeploy),
        "-"
    );
    println!(
        "{:<34} {:>12} {:>8}",
        "full rebuild: deploy (build)",
        secs(t_full),
        "-"
    );
    println!(
        "{:<34} {:>12} {:>8}",
        "full rebuild, both",
        secs(t_undeploy + t_full),
        "-"
    );
    println!();
}

/// What opening an instance's Tools tab costs on a large instance (MASTER_SPEC §26.9): the two
/// list commands the tab sends at once, `games_tools_list` (the tools with their detection and
/// output state) and `games_user_tools_list` (the player's own tools, with whether each is there).
///
/// Run with `cargo test -p agora-core --test game_deploy_speed_bench tools_tab -- --ignored
/// --nocapture`. Sizes: `AGORA_BENCH_ITEMS` (default 370) items of `AGORA_BENCH_FILES` (default
/// 100) files.
#[test]
#[ignore = "benchmark: run with --ignored --nocapture"]
fn tools_tab_timings() {
    use agora_core::game_tools;
    use agora_core::game_user_tools::{self, NewUserTool};
    use agora_game_api::{ToolDefinition, ToolId, ToolOutput};

    let items = env_usize("AGORA_BENCH_ITEMS", 370);
    let files = env_usize("AGORA_BENCH_FILES", 100);
    let root = std::env::var_os("AGORA_BENCH_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"D:\Agora-bench\perfdeploy-data"));
    std::fs::create_dir_all(&root).unwrap();
    let scratch = DataRoot::in_dir(&root, "tools-bench-");
    let dir = scratch.path().to_path_buf();

    let mut def = bench_definition();
    def.load_orders = vec![agora_game_api::LoadOrderDefinition {
        id: "plugins".into(),
        name: "Plugins".into(),
        file: RelPath::new("user/Plugins.txt").unwrap(),
        destination: Default::default(),
        items: agora_game_api::LoadOrderItems {
            folder: RelPath::new("Data").unwrap(),
            patterns: vec!["*.esp".into(), "*.esm".into()],
            folders: false,
        },
        format: agora_game_api::LoadOrderFormat::Lines {
            active_prefix: String::new(),
            header: vec![],
        },
        rules: agora_game_api::LoadOrderRules {
            kind: "script".into(),
            entry: None,
            implicit: vec![],
            implicit_list_file: None,
            sorter: None,
            overlaps: None,
        },

        intro: None,
        item_heading: None,
    }];
    def.user_files = vec![agora_game_api::UserFileMapping::new(
        GamePath::UserData {
            location: agora_game_api::UserDataLocation::LocalAppData,
            path: RelPath::new("Bench Game/Plugins.txt").unwrap(),
        },
        RelPath::new("user/Plugins.txt").unwrap(),
        agora_game_api::UserFileStrategy::JournaledSwap,
    )
    .with_stores(vec![StoreId::steam()])];
    let tool = |id: &str, exe: &str| ToolDefinition {
        id: ToolId::new(id).unwrap(),
        game: def.id.clone(),
        name: id.to_string(),
        launch: LaunchRecipe {
            executable: GamePath::Runtime {
                path: RelPath::new(exe).unwrap(),
            },
            arguments: vec![],
            environment: Default::default(),
            working_directory: GamePath::Runtime {
                path: RelPath::default(),
            },
        },
        output: ToolOutput::GeneratedLayer,
        output_arg: None,
        linux_build: None,
        relevant_settings: vec![],
        after_tools: vec![],
        conflicts_with: vec![],
        uses_install_path: false,
        scales_with_screen: true,
        output_patterns: vec![],
        required_outputs: vec![],
        failure_markers: vec![],
        required_magic: vec![],
        run_only: false,
        executable_names: vec![],
        inputs: Vec::new(),
        scope: Default::default(),
        input_files: Vec::new(),
        before_launch: None,
    };
    let tools: Vec<ToolDefinition> = (0..9)
        .map(|n| tool(&format!("tool{n}"), &format!("Data/tool{n}/Tool{n}.exe")))
        .collect();
    def.tool_ids = tools.iter().map(|t| t.id.clone()).collect();
    let mut builder = GameRegistry::builder();
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "bench".into(),
            },
            Arc::new(BenchPackage(PackageDefinition {
                id: "bench.tools".into(),
                version: semver::Version::new(0, 1, 0),
                api_range: semver::VersionReq::parse(">=0.1, <0.2").unwrap(),
                parents: vec![],
                game_templates: std::collections::BTreeMap::new(),
                behaviours: None,
                games: vec![def.clone()],
                frameworks: vec![],
                tools,
            })),
        )
        .unwrap();
    let ctx = CoreContext::for_testing(dir.join("app_data"));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    let ctx = ctx.with_games(Arc::new(builder.build()));

    let install_dir = dir.join("install");
    std::fs::create_dir_all(&install_dir).unwrap();
    write_install(&install_dir, 3000);
    let install = make_install(&install_dir, &def);
    let inst = create(
        &ctx,
        &install,
        &def,
        "Tools",
        None,
        BaseMode::Linked,
        &|_| {},
    )
    .unwrap();
    let id = inst.instance_id.clone();

    let (_, t_content) = timed(|| {
        for n in 0..items {
            let item = add_item(&ctx, n, files);
            add_content(&ctx, &id, &item, None, None).unwrap();
        }
    });
    // Two of the known tools are installed by mods, and the player has two tools of their own.
    for (n, exe) in [
        (0usize, "Data/tool0/Tool0.exe"),
        (1, "Data/deep/tool1/TOOL1.EXE"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(exe);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"MZ").unwrap();
        let item =
            agora_core::content_store::add_folder(&ctx, tmp.path(), Some(&format!("Tool mod {n}")))
                .unwrap()
                .item()
                .item_id
                .clone();
        add_content(&ctx, &id, &item, None, None).unwrap();
    }
    let helper = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(helper.path().join("Data/helpers")).unwrap();
    std::fs::write(helper.path().join("Data/helpers/Helper.exe"), b"MZ").unwrap();
    let item = agora_core::content_store::add_folder(&ctx, helper.path(), Some("Helpers"))
        .unwrap()
        .item()
        .item_id
        .clone();
    add_content(&ctx, &id, &item, None, None).unwrap();
    game_user_tools::add(
        &ctx,
        &id,
        NewUserTool {
            name: "Helper".into(),
            exe: "Data/helpers/Helper.exe".into(),
            args: vec![],
            output_is_mod: false,
            output_folder: None,
            keeps_output: false,
        },
    )
    .unwrap();

    let mut lists = Vec::new();
    let mut users = Vec::new();
    let mut both = Vec::new();
    let mut scans = Vec::new();
    for _ in 0..5 {
        let (candidates, t) = timed(|| game_user_tools::find_candidates(&ctx, &id, &def).unwrap());
        assert_eq!(candidates.len(), 3);
        scans.push(t);
        let ((states, _), t) = timed(|| game_tools::list_and_findings(&ctx, &id, &def).unwrap());
        assert_eq!(states.iter().filter(|s| s.is_present()).count(), 2);
        lists.push(t);
        let (own, t) = timed(|| game_user_tools::list_with_presence(&ctx, &id, &def).unwrap());
        assert_eq!(own.len(), 1);
        users.push(t);
        let (_, t) = timed(|| {
            std::thread::scope(|scope| {
                let a = scope.spawn(|| game_tools::list_and_findings(&ctx, &id, &def).unwrap());
                let b =
                    scope.spawn(|| game_user_tools::list_with_presence(&ctx, &id, &def).unwrap());
                (a.join().unwrap(), b.join().unwrap())
            })
        });
        both.push(t);
    }
    let best = |v: &[Duration]| v.iter().min().copied().unwrap();
    let planned = plan(&ctx, &id, &def, DeployMode::Links)
        .unwrap()
        .files
        .len();
    println!("tools tab bench: {items} items x {files} files, {planned} planned files (content import {})", secs(t_content));
    println!(
        "  games_user_tools_find best {} (runs: {:?})",
        secs(best(&scans)),
        scans
    );
    println!(
        "  games_tools_list      best {} (runs: {:?})",
        secs(best(&lists)),
        lists
    );
    println!(
        "  games_user_tools_list best {} (runs: {:?})",
        secs(best(&users)),
        users
    );
    println!(
        "  both at once (the tab) best {} (runs: {:?})",
        secs(best(&both)),
        both
    );
}
