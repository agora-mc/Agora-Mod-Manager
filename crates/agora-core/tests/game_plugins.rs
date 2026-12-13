//! Plugin activation at deploy, the `plugins` listing and toggle, the Creation Engine load order
//! (sort, move, lock), framework loader launch alternatives, and refusal of rules that could not
//! work (MASTER_SPEC §26.3, §26.6).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agora_core::ctx::CoreContext;
use agora_core::game_base::BaseMode;
use agora_core::game_deploy::{
    add_content, deploy, remove_content, set_content_enabled, DeployMode, DeployOutcome,
};
use agora_core::game_discovery::{DiscoveredInstall, DiscoveryReport, InstallCapabilities};
use agora_core::game_instance::{
    create, prepare_launch_with, GameInstanceRecord, LaunchOptions, VfsFailure,
};
use agora_core::game_launch::LaunchError;
use agora_core::game_launch::SystemLauncher;
use agora_core::game_load_order::{self, LoadOrderError, MoveTarget, SortMode};
use agora_core::game_plugins::{list, set_active, set_locked, PluginListError};
use agora_core::game_registry::{
    GameRegistry, GameRegistryError, IdentifiedInstall, PackageSource, RuntimeResolution,
};
use agora_game_api::{
    Condition, DeploymentStrategy, GameContext, GameDefinition, GameError, GameFuture, GameId,
    GamePackage, GamePath, InstallId, InstallKind, LaunchAlternative, LaunchRecipe,
    LoadOrderDefinition, LoadOrderFormat, LoadOrderRule, LoadOrderRulesReply, OverlapKey,
    OverlapReply, OverlapsRule, PackageDefinition, RelPath, RuntimeIdentity, SorterNote,
    SorterReply, SorterRequest, SorterRule, StoreId, StoreIdentifier, UserDataLocation,
    UserFileMapping, UserFileStrategy,
};
use tempfile::TempDir;

static TEST_LOCK: Mutex<()> = Mutex::new(());

struct Harness {
    _lock: std::sync::MutexGuard<'static, ()>,
    tmp: TempDir,
    user_data: TempDir,
    ctx: CoreContext,
    def: GameDefinition,
    install_dir: PathBuf,
    install: IdentifiedInstall,
    facts: Facts,
    rules_fail: Arc<Mutex<Option<String>>>,
    sorter: SorterReplySlot,
    sorter_calls: Arc<AtomicUsize>,
    sort_request: Arc<Mutex<Option<SorterRequest>>>,
    overlaps: OverlapsReplySlot,
    overlaps_calls: Arc<AtomicUsize>,
    update_fail: Arc<Mutex<Option<String>>>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        std::env::remove_var("AGORA_TEST_USER_DATA_ROOT");
    }
}

#[derive(Clone)]
struct PluginFact {
    masters: Vec<String>,
    master: bool,
    light: bool,
}

type Facts = Arc<Mutex<HashMap<String, PluginFact>>>;

struct TestPackage {
    definition: PackageDefinition,
    facts: Facts,
    rules_fail: Arc<Mutex<Option<String>>>,
    sorter: SorterReplySlot,
    sorter_calls: Arc<AtomicUsize>,
    sort_request: Arc<Mutex<Option<SorterRequest>>>,
    overlaps: OverlapsReplySlot,
    overlaps_calls: Arc<AtomicUsize>,
    update_fail: Arc<Mutex<Option<String>>>,
}

type SorterReplySlot = Arc<Mutex<Option<SorterReply>>>;
type OverlapsReplySlot = Arc<Mutex<Option<Result<OverlapReply, String>>>>;

impl GamePackage for TestPackage {
    fn definition(&self) -> &PackageDefinition {
        &self.definition
    }

    /// The test double answers the script rule hook from the plugin bytes the harness added, the
    /// way the Creation Engine plugin's script does.
    fn load_order_rules<'a>(
        &'a self,
        context: GameContext,
        _list_id: &'a str,
    ) -> GameFuture<'a, Option<LoadOrderRulesReply>> {
        let facts = self.facts.clone();
        let failure = self.rules_fail.clone();
        Box::pin(async move {
            if let Some(message) = failure.lock().unwrap().clone() {
                return Err(GameError {
                    code: "ERR_TEST_RULES".into(),
                    message,
                });
            }
            let facts = facts.lock().unwrap();
            let mut rules = Vec::new();
            let mut badges = BTreeMap::new();
            for entry in context.load_order.entries {
                if !entry.present {
                    continue;
                }
                let Some(fact) = facts.get(&entry.id.to_lowercase()) else {
                    continue;
                };
                let mut marks = Vec::new();
                if fact.master {
                    marks.push("Master".to_string());
                }
                if fact.light {
                    marks.push("Light".to_string());
                }
                if !marks.is_empty() {
                    badges.insert(entry.id.clone(), marks);
                }
                if entry.enabled {
                    for master in &fact.masters {
                        rules.push(LoadOrderRule::Requires {
                            item: entry.id.clone(),
                            master: master.clone(),
                            optional: false,
                        });
                    }
                }
            }
            Ok(Some(LoadOrderRulesReply {
                rules,
                badges,
                findings: Vec::new(),
            }))
        })
    }

    /// The test double answers the sorter hook with whatever a test put in the slot.
    fn sort_load_order<'a>(
        &'a self,
        request: SorterRequest,
    ) -> GameFuture<'a, Option<SorterReply>> {
        self.sorter_calls.fetch_add(1, Ordering::SeqCst);
        *self.sort_request.lock().unwrap() = Some(request);
        let sorter = self.sorter.clone();
        Box::pin(async move { Ok(sorter.lock().unwrap().clone()) })
    }

    /// The test double's update hook fails with whatever a test put in the slot.
    fn update_sorter<'a>(
        &'a self,
        _request: SorterRequest,
        _update: bool,
    ) -> GameFuture<'a, Option<agora_game_api::SorterStatus>> {
        let failure = self.update_fail.lock().unwrap().clone();
        Box::pin(async move {
            match failure {
                Some(message) => Err(GameError {
                    code: "ERR_TEST_UPDATE".into(),
                    message,
                }),
                None => Ok(None),
            }
        })
    }

    /// The test double answers the overlaps hook with whatever a test put in the slot.
    fn find_overlaps<'a>(
        &'a self,
        _request: SorterRequest,
    ) -> GameFuture<'a, Option<OverlapReply>> {
        self.overlaps_calls.fetch_add(1, Ordering::SeqCst);
        let overlaps = self.overlaps.clone();
        Box::pin(async move {
            let answer = overlaps.lock().unwrap().clone();
            match answer {
                None => Ok(None),
                Some(Ok(reply)) => Ok(Some(reply)),
                Some(Err(message)) => Err(GameError {
                    code: "ERR_TEST_OVERLAPS".into(),
                    message,
                }),
            }
        })
    }
}

fn package_of(def: &GameDefinition) -> PackageDefinition {
    PackageDefinition {
        id: format!("test.{}", def.id),
        version: semver::Version::new(0, 1, 0),
        api_range: semver::VersionReq::parse(">=0.1, <0.2").unwrap(),
        parents: vec![],
        game_templates: std::collections::BTreeMap::new(),
        behaviours: None,
        games: vec![def.clone()],
        frameworks: vec![],
        tools: vec![],
    }
}

fn plugin_rule() -> LoadOrderDefinition {
    LoadOrderDefinition {
        id: "plugins".into(),
        name: "Plugins".into(),
        file: RelPath::new("user/Plugins.txt").unwrap(),
        destination: Default::default(),
        items: agora_game_api::LoadOrderItems {
            folder: RelPath::new("Data").unwrap(),
            patterns: vec!["*.esm".into(), "*.esl".into(), "*.esp".into()],
            folders: false,
        },
        format: LoadOrderFormat::Lines {
            active_prefix: "*".into(),
            header: vec![
                "# This file is used by Skyrim to keep track of your downloaded content.".into(),
                "# Please do not modify this file.".into(),
            ],
        },
        rules: agora_game_api::LoadOrderRules {
            kind: "none".into(),
            entry: None,
            implicit: Vec::new(),
            implicit_list_file: None,
            sorter: None,
            overlaps: None,
        },
        intro: None,
        item_heading: None,
    }
}

fn sorter_rule() -> SorterRule {
    SorterRule {
        hook: "sort".into(),
        update: None,
        update_label: None,
        options: serde_json::Value::Null,
    }
}

fn overlaps_rule() -> OverlapsRule {
    OverlapsRule {
        hook: "overlaps".into(),
        options: serde_json::Value::Null,
    }
}

fn overlap_key(key: &str, label: &str, items: &[(&str, &str)]) -> OverlapKey {
    OverlapKey {
        key: key.into(),
        label: label.into(),
        items: items
            .iter()
            .map(|(name, digest)| agora_game_api::OverlapItem {
                name: (*name).into(),
                digest: (*digest).into(),
            })
            .collect(),
    }
}

fn set_active_prefix(rule: &mut LoadOrderDefinition, prefix: String) {
    if let LoadOrderFormat::Lines { active_prefix, .. } = &mut rule.format {
        *active_prefix = prefix;
    }
}

fn definition() -> GameDefinition {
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
            store: StoreId::steam(),
            product: "12345".into(),
            install_markers: Vec::new(),
        }],
        version_sources: vec![],
        deployment: DeploymentStrategy::VirtualFileSystem,
        content_rules: vec![],
        content_layout: None,
        framework_ids: vec![],
        tool_ids: vec![],
        launch: Some(LaunchRecipe {
            executable: GamePath::Runtime {
                path: RelPath::new("Game.exe").unwrap(),
            },
            arguments: vec![],
            environment: Default::default(),
            working_directory: GamePath::Runtime {
                path: RelPath::default(),
            },
        }),
        user_files: vec![UserFileMapping::new(
            GamePath::UserData {
                location: UserDataLocation::LocalAppData,
                path: RelPath::new("Test Game/Plugins.txt").unwrap(),
            },
            RelPath::new("user/Plugins.txt").unwrap(),
            UserFileStrategy::JournaledSwap,
        )
        .with_stores(vec![StoreId::steam()])],
        save_paths: vec![],
        linked_archive_patterns: vec![],
        declared_writes: vec![],
        excluded_paths: vec![],
        load_orders: vec![plugin_rule()],
        runtime_files: Vec::new(),
        save_location: Vec::new(),
        ini_checks: Vec::new(),
        launch_alternatives: vec![LaunchAlternative {
            id: "loader".into(),
            when: Condition::Present(RelPath::new("loader.exe").unwrap()),
            executable: GamePath::Runtime {
                path: RelPath::new("loader.exe").unwrap(),
            },
            reason: "the loader is installed, so the game starts through it".into(),
        }],
        copy_patterns: Vec::new(),
    }
}

fn install_of(dir: &Path) -> IdentifiedInstall {
    let store_id = StoreId::steam();
    let runtime = RuntimeIdentity {
        game: GameId::new("test-game").unwrap(),
        store: store_id.clone(),
        version: "1.0.0".into(),
        build: None,
    };
    let volume = agora_core::game_discovery::volume::VolumeDetector::new().get_volume_info(dir);
    let discovered = DiscoveredInstall {
        store: store_id,
        product: "12345".into(),
        name: "Test Game".into(),
        kind: InstallKind::BaseGame,
        parent_product: None,
        location: dir.to_path_buf(),
        store_version: Some(runtime.version.clone()),
        store_build: None,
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

impl Harness {
    fn new() -> Self {
        Self::with_definition(definition())
    }

    fn with_definition(def: GameDefinition) -> Self {
        let lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let user_data = TempDir::new().unwrap();
        std::env::set_var("AGORA_TEST_USER_DATA_ROOT", user_data.path());

        let install_dir = tmp.path().join("install");
        std::fs::create_dir_all(install_dir.join("Data")).unwrap();
        std::fs::write(install_dir.join("Game.exe"), b"fake game binary").unwrap();
        std::fs::write(install_dir.join("Data").join("Skyrim.esm"), b"base master").unwrap();

        let ctx = CoreContext::for_testing(tmp.path().join("app_data"));
        agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        let facts: Facts = Arc::new(Mutex::new(HashMap::new()));
        let rules_fail: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let sorter: SorterReplySlot = Arc::new(Mutex::new(None));
        let sorter_calls: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        let sort_request: Arc<Mutex<Option<SorterRequest>>> = Arc::new(Mutex::new(None));
        let overlaps: OverlapsReplySlot = Arc::new(Mutex::new(None));
        let overlaps_calls: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        let update_fail: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let mut builder = GameRegistry::builder();
        builder
            .add(
                PackageSource::Compiled {
                    crate_name: "test".into(),
                },
                Arc::new(TestPackage {
                    definition: package_of(&def),
                    facts: facts.clone(),
                    rules_fail: rules_fail.clone(),
                    sorter: sorter.clone(),
                    sorter_calls: sorter_calls.clone(),
                    sort_request: sort_request.clone(),
                    overlaps: overlaps.clone(),
                    overlaps_calls: overlaps_calls.clone(),
                    update_fail: update_fail.clone(),
                }),
            )
            .expect("register test package");
        let ctx = ctx.with_games(Arc::new(builder.build()));
        let install = install_of(&install_dir);
        Self {
            _lock: lock,
            tmp,
            user_data,
            ctx,
            def,
            install_dir,
            install,
            facts,
            rules_fail,
            sorter,
            sorter_calls,
            sort_request,
            overlaps,
            overlaps_calls,
            update_fail,
        }
    }

    fn instance(&self, name: &str) -> GameInstanceRecord {
        create(
            &self.ctx,
            &self.install,
            &self.def,
            name,
            None,
            BaseMode::Linked,
            &|_| {},
        )
        .expect("create instance")
    }

    fn item(&self, name: &str, files: &[(&str, &[u8])]) -> String {
        let dir = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            let p = dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, content).unwrap();
            if let (Some(file), Some(fact)) = (
                p.file_name().and_then(|n| n.to_str()),
                plugin_facts(rel, content),
            ) {
                self.facts.lock().unwrap().insert(file.to_lowercase(), fact);
            }
        }
        agora_core::content_store::add_folder(&self.ctx, dir.path(), Some(name))
            .unwrap()
            .item()
            .item_id
            .clone()
    }

    fn add(&self, inst: &GameInstanceRecord, item: &str) {
        add_content(&self.ctx, &inst.instance_id, item, None, None).unwrap();
    }

    fn deploy(&self, inst: &GameInstanceRecord) -> DeployOutcome {
        deploy(&self.ctx, &inst.instance_id, &self.def, DeployMode::Links).expect("deploy")
    }

    /// What the test double's sorter answers on the next call.
    fn fail_rules(&self, reason: &str) {
        *self.rules_fail.lock().unwrap() = Some(reason.to_string());
    }

    fn answer_sorting(&self, reply: SorterReply) {
        *self.sorter.lock().unwrap() = Some(reply);
    }

    fn sorter_calls(&self) -> usize {
        self.sorter_calls.load(Ordering::SeqCst)
    }

    fn reset_sorter_calls(&self) {
        self.sorter_calls.store(0, Ordering::SeqCst);
    }

    /// What the test double's overlaps reader answers on the next call.
    fn fail_update(&self, message: &str) {
        *self.update_fail.lock().unwrap() = Some(message.to_string());
    }

    fn answer_overlaps(&self, reply: OverlapReply) {
        *self.overlaps.lock().unwrap() = Some(Ok(reply));
    }

    fn fail_overlaps(&self, reason: &str) {
        *self.overlaps.lock().unwrap() = Some(Err(reason.to_string()));
    }

    fn overlaps_calls(&self) -> usize {
        self.overlaps_calls.load(Ordering::SeqCst)
    }

    fn last_sort_request(&self) -> Option<SorterRequest> {
        self.sort_request.lock().unwrap().clone()
    }

    fn copy_path(&self, inst: &GameInstanceRecord) -> PathBuf {
        self.ctx
            .paths
            .instance_dir(&inst.instance_id)
            .unwrap()
            .join("user")
            .join("Plugins.txt")
    }

    fn copy_text(&self, inst: &GameInstanceRecord) -> String {
        std::fs::read_to_string(self.copy_path(inst)).expect("instance copy exists")
    }

    fn real_path(&self) -> PathBuf {
        self.user_data
            .path()
            .join("local")
            .join("Test Game")
            .join("Plugins.txt")
    }

    fn lines(&self, inst: &GameInstanceRecord) -> Vec<String> {
        self.copy_text(inst).lines().map(str::to_string).collect()
    }

    fn plugin_names(&self, inst: &GameInstanceRecord) -> Vec<(String, bool, bool)> {
        list(&self.ctx, &inst.instance_id, &self.def)
            .unwrap()
            .entries
            .into_iter()
            .map(|e| (e.name, e.active, e.managed))
            .collect()
    }

    fn prepare(
        &self,
        inst: &GameInstanceRecord,
        plain: bool,
    ) -> Result<agora_core::game_launch::PreparedLaunch, agora_core::game_instance::InstanceError>
    {
        let report = DiscoveryReport {
            installs: vec![self.install.discovered.clone()],
            warnings: vec![],
        };
        prepare_launch_with(
            &self.ctx,
            &inst.instance_id,
            &self.def,
            // The test machine has no agora_vfs.dll beside the test executable; these tests are
            // about the plugin list and the launch alternative, so let it step down to links.
            LaunchOptions {
                plain,
                on_vfs_failure: VfsFailure::FallBack,
                ..Default::default()
            },
            &|| report.clone(),
            &SystemLauncher,
        )
    }
}

const HEADER: [&str; 2] = [
    "# This file is used by Skyrim to keep track of your downloaded content.",
    "# Please do not modify this file.",
];

// ---------------------------------------------------------------------------
// Activation
// ---------------------------------------------------------------------------

#[test]
fn a_new_instance_gets_masters_before_plugins_after_the_header() {
    let h = Harness::new();
    let inst = h.instance("fresh");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esm", b"b")]);
    h.add(&inst, &item);

    let outcome = h.deploy(&inst);
    let report = outcome.plugins().expect("the game keeps a plugin list");
    assert_eq!(report.added, ["B.esm", "A.esp"]);
    assert!(report.removed.is_empty());

    assert_eq!(h.lines(&inst), [HEADER[0], HEADER[1], "*B.esm", "*A.esp"]);
    assert_eq!(
        h.plugin_names(&inst),
        [("B.esm".into(), true, true), ("A.esp".into(), true, true)]
    );
    // A new copy uses the platform's line ending for this file format.
    assert!(h.copy_text(&inst).contains("\r\n"));
}

#[test]
fn layers_append_in_layer_order_and_a_layer_sorts_masters_light_then_plain() {
    let h = Harness::new();
    let inst = h.instance("order");
    let first = h.item(
        "first",
        &[
            ("Data/Z.esp", b"z"),
            ("Data/Y.esl", b"y"),
            ("Data/X.esm", b"x"),
            ("Data/W.esp", b"w"),
        ],
    );
    let second = h.item("second", &[("Data/A.esp", b"a"), ("Data/B.esm", b"b")]);
    h.add(&inst, &first);
    h.add(&inst, &second);

    let outcome = h.deploy(&inst);
    assert_eq!(
        outcome.plugins().unwrap().added,
        ["X.esm", "Y.esl", "W.esp", "Z.esp", "B.esm", "A.esp"]
    );
}

#[test]
fn a_user_inactive_line_stays_inactive_and_in_place_after_a_redeploy() {
    let h = Harness::new();
    let inst = h.instance("inactive");
    let first = h.item("first", &[("Data/A.esp", b"a")]);
    h.add(&inst, &first);
    h.deploy(&inst);
    assert!(set_active(&h.ctx, &inst.instance_id, &h.def, "a.ESP", false).unwrap());
    assert_eq!(h.lines(&inst)[2], "A.esp");

    let second = h.item("second", &[("Data/B.esp", b"b")]);
    h.add(&inst, &second);
    let outcome = h.deploy(&inst);
    assert_eq!(outcome.plugins().unwrap().added, ["B.esp"]);
    assert_eq!(h.lines(&inst), [HEADER[0], HEADER[1], "A.esp", "*B.esp"]);

    // A redeploy with nothing to change leaves it as the user left it.
    let again = h.deploy(&inst);
    assert!(matches!(again, DeployOutcome::UpToDate { .. }));
    assert!(again.plugins().unwrap().is_empty());
    assert_eq!(h.lines(&inst)[2], "A.esp");

    // Turning it back on, and a second toggle that changes nothing.
    assert!(set_active(&h.ctx, &inst.instance_id, &h.def, "A.esp", true).unwrap());
    assert!(!set_active(&h.ctx, &inst.instance_id, &h.def, "A.esp", true).unwrap());
    assert_eq!(h.lines(&inst)[2], "*A.esp");
}

#[test]
fn disabling_a_layer_removes_its_lines_but_not_a_line_the_user_wrote() {
    let h = Harness::new();
    let inst = h.instance("disable");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/Keep.esp", b"k")]);
    let other = h.item("other", &[("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.add(&inst, &other);
    h.deploy(&inst);

    // The user's own line, written by hand after Agora's.
    let mut text = h.copy_text(&inst);
    text.push_str("*Mine.esp\r\n# my note\r\n");
    std::fs::write(h.copy_path(&inst), text).unwrap();

    set_content_enabled(&h.ctx, &inst.instance_id, &item, false).unwrap();
    let outcome = h.deploy(&inst);
    let report = outcome.plugins().unwrap();
    assert!(report.added.is_empty());
    assert_eq!(report.removed, ["A.esp", "Keep.esp"]);
    assert_eq!(
        h.lines(&inst),
        [HEADER[0], HEADER[1], "*B.esp", "*Mine.esp", "# my note"]
    );
    assert_eq!(
        h.plugin_names(&inst),
        [
            ("B.esp".into(), true, true),
            ("Mine.esp".into(), true, false)
        ]
    );
}

#[test]
fn removing_the_last_layer_still_removes_its_lines_at_launch() {
    let h = Harness::new();
    let inst = h.instance("last-layer");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    assert_eq!(h.lines(&inst).len(), 3);

    remove_content(&h.ctx, &inst.instance_id, &item).unwrap();
    // No content is left, so a launch does not deploy; the list must still lose the line.
    h.prepare(&inst, false).expect("vanilla launch");
    assert_eq!(h.lines(&inst), [HEADER[0], HEADER[1]]);
}

#[test]
fn base_plugins_are_never_added_even_when_a_layer_overrides_them() {
    let h = Harness::new();
    let inst = h.instance("base-plugin");
    let item = h.item(
        "mod",
        &[("Data/Skyrim.esm", b"patched master"), ("Data/A.esp", b"a")],
    );
    h.add(&inst, &item);
    let outcome = h.deploy(&inst);
    assert_eq!(outcome.plugins().unwrap().added, ["A.esp"]);
    assert!(!h.copy_text(&inst).contains("Skyrim.esm"));
}

/// The test game, with the plugins the game always loads named in its rule and in `Skyrim.ccc`.
fn implicit_definition() -> GameDefinition {
    let mut def = definition();
    let rule = def.load_orders.first_mut().unwrap();
    rule.rules.implicit = vec!["Skyrim.esm".into(), "Update.esm".into()];
    rule.rules.implicit_list_file = Some(RelPath::new("Skyrim.ccc").unwrap());
    def
}

#[test]
fn a_plugin_the_game_always_loads_is_never_activated_or_removed_by_sync() {
    let h = Harness::with_definition(implicit_definition());
    std::fs::write(h.install_dir.join("Skyrim.ccc"), "ccA.esm\r\nccB.esl\r\n").unwrap();
    let inst = h.instance("creation-club");
    let cc = h.item(
        "creation-club",
        &[
            ("Data/ccA.esm", b"a"),
            ("Data/Update.esm", b"u"),
            ("Data/Mine.esp", b"m"),
        ],
    );
    h.add(&inst, &cc);
    h.deploy(&inst);
    // The rule's Update.esm is never written into the list, and neither is a plugin Skyrim.ccc names
    // until the game itself writes it.
    assert_eq!(h.lines(&inst), [HEADER[0], HEADER[1], "*Mine.esp"]);

    // The game writes its own line for ccA.esm, inactive, as Skyrim does in Plugins.txt.
    append_line(&h, &inst, "ccA.esm");

    // A later deploy changes the layers, so sync runs: it leaves the game's line exactly as it is.
    let second = h.item("second", &[("Data/Second.esp", b"s")]);
    h.add(&inst, &second);
    let outcome = h.deploy(&inst);
    let report = outcome.plugins().unwrap();
    assert_eq!(report.added, ["Second.esp"]);
    assert!(report.removed.is_empty());
    assert_eq!(
        h.lines(&inst),
        [HEADER[0], HEADER[1], "*Mine.esp", "ccA.esm", "*Second.esp"]
    );
    assert_eq!(
        h.plugin_names(&inst),
        [
            ("Mine.esp".into(), true, true),
            ("ccA.esm".into(), false, false),
            ("Second.esp".into(), true, true),
        ]
    );
}

#[test]
fn an_instance_with_no_plugins_never_gets_a_list() {
    let h = Harness::new();
    let inst = h.instance("no-plugins");
    let item = h.item("textures", &[("Data/textures/a.dds", b"a")]);
    h.add(&inst, &item);
    let outcome = h.deploy(&inst);
    assert!(outcome.plugins().unwrap().is_empty());
    assert!(!h.copy_path(&inst).exists());
    let listed = list(&h.ctx, &inst.instance_id, &h.def).unwrap();
    assert!(!listed.exists && listed.entries.is_empty());
}

#[test]
fn plugins_outside_the_plugin_folder_itself_are_not_managed() {
    let h = Harness::new();
    let inst = h.instance("subfolder");
    let item = h.item(
        "mod",
        &[
            ("Data/sub/X.esp", b"x"),
            ("Data/Y.esp.bak", b"y"),
            ("Other/Z.esp", b"z"),
            ("W.esp", b"w"),
            ("Data/A.esp", b"a"),
        ],
    );
    h.add(&inst, &item);
    let outcome = h.deploy(&inst);
    assert_eq!(outcome.plugins().unwrap().added, ["A.esp"]);
}

#[test]
fn names_match_case_insensitively_and_the_existing_spelling_stays() {
    let h = Harness::new();
    let inst = h.instance("case");
    let copy = h.copy_path(&inst);
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, "*a.ESP\r\n").unwrap();
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    let outcome = h.deploy(&inst);
    assert!(outcome.plugins().unwrap().added.is_empty());
    assert_eq!(h.lines(&inst), ["*a.ESP"]);
    assert_eq!(h.plugin_names(&inst), [("a.ESP".into(), true, true)]);
}

#[test]
fn comments_blank_lines_and_other_encodings_survive_byte_for_byte() {
    let h = Harness::new();
    let inst = h.instance("bytes");
    let copy = h.copy_path(&inst);
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    let original: &[u8] = b"# keep me\r\n\r\n*Caf\xe9.esp\r\n   \r\n# end\r\n";
    std::fs::write(&copy, original).unwrap();
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    let written = std::fs::read(&copy).unwrap();
    assert!(written.starts_with(original));
    assert!(written.ends_with(b"*A.esp\r\n"));
}

#[test]
fn a_new_instance_starts_from_the_real_file_and_leaves_it_untouched() {
    let h = Harness::new();
    let real = h.real_path();
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    let original = "# mine\r\n*SkyUI_SE.esp\r\nOldMod.esp\r\n";
    std::fs::write(&real, original).unwrap();

    let inst = h.instance("from-real");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    assert_eq!(
        h.lines(&inst),
        ["# mine", "*SkyUI_SE.esp", "OldMod.esp", "*A.esp"]
    );
    assert_eq!(std::fs::read_to_string(&real).unwrap(), original);
    // The existing lines are the user's, not Agora's.
    assert_eq!(
        h.plugin_names(&inst),
        [
            ("SkyUI_SE.esp".into(), true, false),
            ("OldMod.esp".into(), false, false),
            ("A.esp".into(), true, true)
        ]
    );
}

#[test]
fn a_session_left_behind_is_recovered_before_the_real_file_is_read() {
    let h = Harness::new();
    let real = h.real_path();
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    let original = "*UserOnly.esp\r\n";
    std::fs::write(&real, original).unwrap();

    // Another instance swapped its own list in and then died without restoring.
    let other = h.instance("other");
    let other_copy = h.copy_path(&other);
    std::fs::create_dir_all(other_copy.parent().unwrap()).unwrap();
    std::fs::write(&other_copy, "*OtherInstance.esp\r\n").unwrap();
    let nowhere = h.tmp.path().join("no-such-running-from");
    agora_core::game_user_files::swap_in(
        &h.ctx,
        &other.instance_id,
        &h.def,
        &StoreId::steam(),
        &nowhere,
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&real).unwrap(),
        "*OtherInstance.esp\r\n"
    );
    // The process that swapped it in is gone too: the recorded starting identity is a dead
    // pid (a real crash leaves the dead identity recorded; a journal with no identity at all
    // has unknown liveness and is left for the explicit restore, not recovered automatically).
    let journal_path = h
        .ctx
        .paths
        .user_files_journal_path(h.def.id.as_str(), StoreId::steam().as_str());
    let mut journal: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&journal_path).unwrap()).unwrap();
    journal["starting_launcher"] = serde_json::json!({
        "pid": u32::MAX - 2,
        "start_time": 5,
        "expected_exe": null,
        "job": null
    });
    std::fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

    let inst = h.instance("recovering");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);

    assert_eq!(h.lines(&inst), ["*UserOnly.esp", "*A.esp"]);
    assert_eq!(std::fs::read_to_string(&real).unwrap(), original);
}

#[test]
fn a_plugin_edit_during_a_launch_start_does_not_restore_the_session() {
    let h = Harness::new();
    let real = h.real_path();
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, "*UserOnly.esp\r\n").unwrap();

    let inst = h.instance("starting");
    let copy = h.copy_path(&inst);
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, "*Instance.esp\r\n").unwrap();
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    let nowhere = h.tmp.path().join("no-such-running-from");
    agora_core::game_user_files::swap_in(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        &StoreId::steam(),
        &nowhere,
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "*Instance.esp\r\n");

    // The launch that swapped these in is this process and is still starting. A deploy must not
    // take it for a stale session and put the files back; the shared guard refuses the deploy.
    let error = deploy(&h.ctx, &inst.instance_id, &h.def, DeployMode::Links)
        .expect_err("a deploy must not run under a starting launch");
    assert!(error.to_string().contains("running"), "{error}");

    assert_eq!(
        std::fs::read_to_string(&real).unwrap(),
        "*Instance.esp\r\n",
        "a launch's own starting session was restored under it"
    );
}

#[test]
fn plugin_order_edit_checks_the_store_that_opened_the_session() {
    let mut h = Harness::with_definition(store_marker_definition());
    set_test_store(&mut h, StoreId::direct());
    let steam_marker = h.install_dir.join("steam_api64.dll");
    std::fs::write(&steam_marker, b"fixture").unwrap();
    let inst = h.instance("store-changed");
    let real = h.real_path();
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, "*UserOnly.esp\n").unwrap();
    let copy = h.copy_path(&inst);
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, "*Instance.esp\n").unwrap();
    let steam = StoreId::steam();
    agora_core::game_user_files::swap_in(&h.ctx, &inst.instance_id, &h.def, &steam, &h.install_dir)
        .unwrap();
    assert!(
        agora_core::game_user_files::status(&h.ctx, &h.def.id, &steam)
            .unwrap()
            .unwrap()
            .running
    );

    std::fs::remove_file(steam_marker).unwrap();
    std::fs::write(h.install_dir.join("Galaxy64.dll"), b"fixture").unwrap();
    assert_eq!(
        agora_core::game_plugins::instance_store(&h.ctx, &inst.instance_id).unwrap(),
        Some(StoreId::gog())
    );
    let _lock = h
        .ctx
        .lock_manager
        .acquire(
            agora_core::lock_manager::LockResource::Instance(inst.instance_id.clone()),
            "test plugin order edit",
        )
        .unwrap();
    let result = agora_core::game_plugins::write_order_locked(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        &[("Instance.esp".into(), false)],
    );
    assert!(
        matches!(result, Err(PluginListError::InstanceRunning(_))),
        "{result:?}"
    );
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "*Instance.esp\n");
}

#[test]
fn an_unreadable_instance_copy_fails_the_deploy_instead_of_reading_as_empty() {
    let h = Harness::new();
    let inst = h.instance("unreadable");
    let copy = h.copy_path(&inst);
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    // A folder where the file belongs cannot be read as a list. It is made
    // after the add so the automatic recovery point is not what refuses: the
    // deploy's list read is under test.
    std::fs::create_dir_all(&copy).unwrap();
    let err = deploy(&h.ctx, &inst.instance_id, &h.def, DeployMode::Links).unwrap_err();
    assert!(
        err.to_string().contains("cannot be read"),
        "unexpected error: {err}"
    );
    assert!(copy.is_dir(), "nothing was replaced");
}

#[test]
fn an_unreadable_state_file_fails_closed() {
    let h = Harness::new();
    let inst = h.instance("corrupt-state");
    let dir = h.ctx.paths.instance_dir(&inst.instance_id).unwrap();
    std::fs::write(dir.join("plugin_list_state.json"), b"{ not json").unwrap();
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    let err = deploy(&h.ctx, &inst.instance_id, &h.def, DeployMode::Links).unwrap_err();
    assert!(err.to_string().contains("plugin_list_state.json"), "{err}");
    assert!(!h.copy_path(&inst).exists());
}

#[test]
fn a_game_without_a_plugin_list_deploys_as_before() {
    let mut def = definition();
    def.load_orders.clear();
    let h = Harness::with_definition(def);
    let inst = h.instance("plain-game");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    let outcome = h.deploy(&inst);
    assert!(outcome.plugins().is_none());
    assert!(!h.copy_path(&inst).exists());
    assert!(matches!(
        list(&h.ctx, &inst.instance_id, &h.def),
        Err(PluginListError::NoRule(_))
    ));
}

#[test]
fn a_store_the_mapping_does_not_cover_is_told_so_not_silently_skipped() {
    let mut def = definition();
    def.user_files[0].stores = vec![StoreId::gog()];
    // The registry only requires some journaled mapping for the file.
    let h = Harness::with_definition(def);
    let inst = h.instance("wrong-store");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    let outcome = h.deploy(&inst);
    let report = outcome.plugins().unwrap();
    assert!(report.added.is_empty());
    assert_eq!(report.warnings.len(), 1);
    assert!(!h.copy_path(&inst).exists());
    let prepared = h.prepare(&inst, false).unwrap();
    assert!(prepared
        .diagnostics
        .iter()
        .any(|finding| finding.message == report.warnings[0]));
}

fn set_test_store(h: &mut Harness, store: StoreId) {
    h.install.discovered.store = store.clone();
    h.install.install_id = InstallId::new(format!("{store}:12345")).unwrap();
    if let RuntimeResolution::Identified { runtime, .. } = &mut h.install.runtime {
        runtime.store = store;
    }
}

#[test]
fn direct_plugin_store_uses_the_steam_library_for_deploy_and_swap() {
    let mut h = Harness::with_definition(store_marker_definition());
    let root = h.tmp.path().join("Steam");
    let install = root.join("steamapps/common/Fixture");
    std::fs::create_dir_all(install.join("Data")).unwrap();
    std::fs::copy(h.install_dir.join("Game.exe"), install.join("Game.exe")).unwrap();
    std::fs::create_dir_all(root.join("config")).unwrap();
    std::fs::write(
        root.join("steamapps/libraryfolders.vdf"),
        r#""libraryfolders" {}"#,
    )
    .unwrap();
    std::fs::write(root.join("steamapps/appmanifest_12345.acf"), r#""AppState" { "appid" "12345" "name" "Test Game" "StateFlags" "4" "installdir" "Fixture" }"#).unwrap();
    h.install = install_of(&install);
    set_test_store(&mut h, StoreId::direct());
    let inst = h.instance("direct-steam");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    let original = h.deploy(&inst);
    assert!(original.plugins().unwrap().added.is_empty());
    let copy = h.copy_path(&inst);
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(copy, "# my list\n").unwrap();

    std::fs::write(install.join("Galaxy64.dll"), b"fixture").unwrap();
    assert_eq!(
        agora_core::game_plugins::instance_store(&h.ctx, &inst.instance_id).unwrap(),
        Some(StoreId::gog())
    );
    agora_core::game_discovery::steam::roots::connect(&h.ctx.paths, &root).unwrap();
    let redeployed = h.deploy(&inst);
    assert!(matches!(redeployed, DeployOutcome::UpToDate { .. }));
    assert_eq!(redeployed.plugins().unwrap().added, ["A.esp"]);
    let text = h.copy_text(&inst);
    assert!(text.contains("# my list") && text.contains("*A.esp"));

    let store = agora_core::game_plugins::instance_store(&h.ctx, &inst.instance_id)
        .unwrap()
        .unwrap();
    assert_eq!(store, StoreId::steam());
    let real = h.real_path();
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, "# original\n").unwrap();
    agora_core::game_user_files::swap_in(&h.ctx, &inst.instance_id, &h.def, &store, &install)
        .unwrap();
    assert!(std::fs::read_to_string(real).unwrap().contains("*A.esp"));
    let manifest = agora_core::game_instance::get_manifest(&h.ctx, &inst.instance_id).unwrap();
    assert_eq!(
        agora_core::game_instance::session_store(&h.ctx, &manifest).unwrap(),
        Some(StoreId::steam())
    );
}

#[test]
fn direct_plugin_store_without_a_library_warns_at_launch_and_check() {
    let mut h = Harness::new();
    // A package with no markers still makes no guess, even if a familiar DLL is present.
    std::fs::write(h.install_dir.join("steam_api64.dll"), b"fixture").unwrap();
    set_test_store(&mut h, StoreId::direct());
    let inst = h.instance("direct-copy");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    let message = "Agora can't tell where this copy of Test Game keeps its plugin list, so your plugins won't be switched on.";
    let checks = agora_core::game_instance::launch_checks(&h.ctx, &inst, &h.def).unwrap();
    let launch = h.prepare(&inst, false).unwrap();
    assert_eq!(
        agora_core::game_wrap::launch_plugin_warning(&h.ctx, &inst.instance_id)
            .unwrap()
            .as_deref(),
        Some(message)
    );
    assert!(checks
        .diagnostics
        .iter()
        .any(|finding| finding.message == message));
    assert!(launch
        .diagnostics
        .iter()
        .any(|finding| finding.message == message));
}

fn store_marker_definition() -> GameDefinition {
    let mut def = definition();
    def.stores = serde_json::from_value(serde_json::json!([
        { "store": "steam", "product": "12345", "install_markers": ["steam_api64.dll"] },
        { "store": "gog", "product": "54321", "install_markers": ["Galaxy64.dll"] }
    ]))
    .unwrap();
    let mut gog = def.user_files[0].clone();
    gog.stores = vec![StoreId::gog()];
    gog.source = GamePath::UserData {
        location: UserDataLocation::LocalAppData,
        path: RelPath::new("Test Game GOG/Plugins.txt").unwrap(),
    };
    def.user_files.push(gog);
    def
}

#[test]
fn direct_plugin_store_uses_unique_install_markers_and_their_mapping() {
    for (marker, store, subdir) in [
        ("steam_api64.dll", StoreId::steam(), "Test Game"),
        ("Galaxy64.dll", StoreId::gog(), "Test Game GOG"),
    ] {
        let mut h = Harness::with_definition(store_marker_definition());
        set_test_store(&mut h, StoreId::direct());
        std::fs::write(h.install_dir.join(marker), b"fixture").unwrap();
        let inst = h.instance("direct-with-marker");
        let item = h.item("mod", &[("Data/A.esp", b"a")]);
        h.add(&inst, &item);
        let list = h
            .user_data
            .path()
            .join("local")
            .join(subdir)
            .join("Plugins.txt");
        std::fs::create_dir_all(list.parent().unwrap()).unwrap();
        std::fs::write(list, format!("# {subdir}\n")).unwrap();

        assert_eq!(
            agora_core::game_plugins::instance_store(&h.ctx, &inst.instance_id).unwrap(),
            Some(store)
        );
        assert_eq!(h.deploy(&inst).plugins().unwrap().added, ["A.esp"]);
        assert_eq!(
            h.lines(&inst),
            [format!("# {subdir}"), "*A.esp".to_string()]
        );
    }
}

#[test]
fn direct_plugin_store_needs_every_marker_in_the_store_entry() {
    let mut def = store_marker_definition();
    def.stores[0]
        .install_markers
        .push(agora_game_api::path::StrictRelPath::new("support/steam.txt").unwrap());
    let mut h = Harness::with_definition(def);
    set_test_store(&mut h, StoreId::direct());
    std::fs::write(h.install_dir.join("steam_api64.dll"), b"fixture").unwrap();
    let inst = h.instance("direct-all-markers");
    let store = || agora_core::game_plugins::instance_store(&h.ctx, &inst.instance_id).unwrap();
    assert_eq!(store(), Some(StoreId::direct()));
    std::fs::create_dir(h.install_dir.join("support")).unwrap();
    std::fs::write(h.install_dir.join("support/steam.txt"), b"fixture").unwrap();
    assert_eq!(store(), Some(StoreId::steam()));
}

#[test]
fn direct_plugin_store_warns_when_install_markers_do_not_choose_a_store() {
    for markers in [&[][..], &["steam_api64.dll", "Galaxy64.dll"][..]] {
        let mut h = Harness::with_definition(store_marker_definition());
        set_test_store(&mut h, StoreId::direct());
        for marker in markers {
            std::fs::write(h.install_dir.join(marker), b"fixture").unwrap();
        }
        let inst = h.instance("direct-uncertain");
        assert_eq!(
            agora_core::game_plugins::instance_store(&h.ctx, &inst.instance_id).unwrap(),
            Some(StoreId::direct())
        );
        let checks = agora_core::game_instance::launch_checks(&h.ctx, &inst, &h.def).unwrap();
        assert!(checks.diagnostics.iter().any(|finding| finding
            .message
            .contains("your plugins won't be switched on")));
    }
}

#[cfg(debug_assertions)]
#[test]
fn direct_plugin_store_warns_when_another_marker_cannot_be_read() {
    let mut h = Harness::with_definition(store_marker_definition());
    set_test_store(&mut h, StoreId::direct());
    std::fs::write(h.install_dir.join("steam_api64.dll"), b"fixture").unwrap();
    let inst = h.instance("direct-unreadable-marker");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);

    let hits = h
        .ctx
        .test_seams
        .deny_path_probe(h.install_dir.join("Galaxy64.dll"));
    let store = agora_core::game_plugins::instance_store(&h.ctx, &inst.instance_id).unwrap();
    assert!(
        hits.load(Ordering::Relaxed) > 0,
        "probe must see the unreadable marker"
    );
    assert_eq!(store, Some(StoreId::direct()));
    let prepared = h.prepare(&inst, false).unwrap();
    assert!(prepared.diagnostics.iter().any(|finding| finding
        .message
        .contains("your plugins won't be switched on")));
    assert!(!h.copy_path(&inst).exists());
}

#[test]
fn declared_plugin_stores_still_activate_plugins() {
    let mut def = definition();
    def.user_files[0].stores.push(StoreId::gog());
    let mut h = Harness::with_definition(def);
    for store in [StoreId::steam(), StoreId::gog()] {
        set_test_store(&mut h, store.clone());
        let inst = h.instance(store.as_str());
        let item = h.item(store.as_str(), &[("Data/A.esp", b"a")]);
        h.add(&inst, &item);
        assert_eq!(h.deploy(&inst).plugins().unwrap().added, ["A.esp"]);
        assert!(h.copy_text(&inst).contains("*A.esp"));
    }
}

#[test]
fn toggling_an_unknown_plugin_or_a_missing_list_is_an_error() {
    let h = Harness::new();
    let inst = h.instance("toggle-errors");
    assert!(matches!(
        set_active(&h.ctx, &inst.instance_id, &h.def, "A.esp", false),
        Err(PluginListError::NotInList(_))
    ));
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    assert!(matches!(
        set_active(&h.ctx, &inst.instance_id, &h.def, "Nope.esp", false),
        Err(PluginListError::NotInList(_))
    ));
    assert!(matches!(
        set_active(&h.ctx, &inst.instance_id, &h.def, "", true),
        Err(PluginListError::NotInList(_))
    ));
    assert!(matches!(
        set_active(&h.ctx, "no-such-instance", &h.def, "A.esp", true),
        Err(PluginListError::InstanceNotFound(_))
    ));
}

#[test]
fn a_list_with_no_inactive_state_cannot_disable_a_plugin() {
    let mut def = definition();
    set_active_prefix(def.load_orders.first_mut().unwrap(), String::new());
    let h = Harness::with_definition(def);
    let inst = h.instance("always-active");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    assert_eq!(h.lines(&inst).last().unwrap(), "A.esp");
    assert!(matches!(
        set_active(&h.ctx, &inst.instance_id, &h.def, "A.esp", false),
        Err(PluginListError::NoInactiveState(_))
    ));
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

fn register(def: &GameDefinition) -> Result<(), GameRegistryError> {
    let mut builder = GameRegistry::builder();
    builder.add(
        PackageSource::Compiled {
            crate_name: "test".into(),
        },
        Arc::new(TestPackage {
            definition: package_of(def),
            facts: Arc::new(Mutex::new(HashMap::new())),
            rules_fail: Arc::new(Mutex::new(None)),
            sorter: Arc::new(Mutex::new(None)),
            sorter_calls: Arc::new(AtomicUsize::new(0)),
            sort_request: Arc::new(Mutex::new(None)),
            overlaps: Arc::new(Mutex::new(None)),
            overlaps_calls: Arc::new(AtomicUsize::new(0)),
            update_fail: Arc::new(Mutex::new(None)),
        }),
    )
}

#[test]
fn a_plugin_list_naming_no_user_file_mapping_is_refused_at_registration() {
    assert!(register(&definition()).is_ok());

    let mut def = definition();
    def.load_orders.first_mut().unwrap().file = RelPath::new("user/Other.txt").unwrap();
    assert!(matches!(
        register(&def),
        Err(GameRegistryError::PluginListUserFileNotFound { .. })
    ));

    // A mapping that is not swapped in would silently do nothing too.
    let mut def = definition();
    def.user_files[0].strategy = UserFileStrategy::Redirect;
    assert!(matches!(
        register(&def),
        Err(GameRegistryError::PluginListUserFileNotFound { .. })
    ));

    let mut def = definition();
    def.user_files.clear();
    assert!(matches!(
        register(&def),
        Err(GameRegistryError::PluginListUserFileNotFound { .. })
    ));
}

#[test]
fn a_plugin_list_that_could_match_nothing_is_refused() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().items.patterns = vec![];
    assert!(matches!(
        register(&def),
        Err(GameRegistryError::InvalidPluginList { .. })
    ));
    let mut def = definition();
    def.load_orders.first_mut().unwrap().items.patterns = vec!["  ".into()];
    assert!(matches!(
        register(&def),
        Err(GameRegistryError::InvalidPluginList { .. })
    ));
    let mut def = definition();
    set_active_prefix(def.load_orders.first_mut().unwrap(), "* ".into());
    assert!(matches!(
        register(&def),
        Err(GameRegistryError::InvalidPluginList { .. })
    ));
}

#[test]
fn malformed_launch_alternatives_are_refused_at_registration() {
    let mut def = definition();
    def.launch_alternatives[0].executable = GamePath::UserData {
        location: UserDataLocation::Documents,
        path: RelPath::new("evil.exe").unwrap(),
    };
    assert!(matches!(
        register(&def),
        Err(GameRegistryError::InvalidLaunchAlternative { .. })
    ));

    let mut def = definition();
    let dup = def.launch_alternatives[0].clone();
    def.launch_alternatives.push(dup);
    assert!(matches!(
        register(&def),
        Err(GameRegistryError::InvalidLaunchAlternative { .. })
    ));

    let mut def = definition();
    def.launch_alternatives[0].id = " ".into();
    assert!(matches!(
        register(&def),
        Err(GameRegistryError::InvalidLaunchAlternative { .. })
    ));

    let mut def = definition();
    def.launch_alternatives[0].when = Condition::Present(RelPath::default());
    assert!(matches!(
        register(&def),
        Err(GameRegistryError::InvalidLaunchAlternative { .. })
    ));
}

// ---------------------------------------------------------------------------
// Launch alternatives
// ---------------------------------------------------------------------------

#[test]
fn a_deployed_loader_replaces_the_executable_and_plain_opts_out() {
    let h = Harness::new();
    let inst = h.instance("loader");
    let item = h.item(
        "framework",
        &[("loader.exe", b"loader"), ("Data/A.esp", b"a")],
    );
    h.add(&inst, &item);

    let prepared = h.prepare(&inst, false).unwrap();
    assert_eq!(prepared.resolved.program.file_name().unwrap(), "loader.exe");
    let alt = prepared.alternative.as_ref().expect("alternative reported");
    assert_eq!(alt.id, "loader");
    assert!(alt.reason.contains("loader is installed"));
    // The working directory is still the recipe's: the deployed runtime folder.
    assert_eq!(
        prepared.resolved.cwd,
        prepared.resolved.program.parent().unwrap()
    );

    let plain = h.prepare(&inst, true).unwrap();
    assert_eq!(plain.resolved.program.file_name().unwrap(), "Game.exe");
    assert!(plain.alternative.is_none());
    assert_eq!(plain.resolved.cwd, prepared.resolved.cwd);
}

#[test]
fn without_the_loader_the_recipe_runs() {
    let h = Harness::new();
    let inst = h.instance("no-loader");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    let prepared = h.prepare(&inst, false).unwrap();
    assert_eq!(prepared.resolved.program.file_name().unwrap(), "Game.exe");
    assert!(prepared.alternative.is_none());
}

#[test]
fn a_loader_in_the_base_is_used_by_an_instance_without_content() {
    let h = Harness::new();
    std::fs::write(h.install_dir.join("loader.exe"), b"loader").unwrap();
    // The base is built after the loader was installed.
    let inst = h.instance("base-loader");
    let prepared = h.prepare(&inst, false).unwrap();
    // A game that needs the virtual file system runs from a farm of its base even with no
    // content on top, and the loader is found in that farm.
    assert!(prepared.deploy_outcome.is_some());
    assert_eq!(prepared.resolved.program.file_name().unwrap(), "loader.exe");
    assert_eq!(prepared.alternative.as_ref().unwrap().id, "loader");
    let plain = h.prepare(&inst, true).unwrap();
    assert_eq!(plain.resolved.program.file_name().unwrap(), "Game.exe");
}

#[test]
fn an_alternative_that_matches_but_cannot_start_fails_instead_of_falling_back() {
    let mut def = definition();
    def.launch_alternatives[0].executable = GamePath::Runtime {
        path: RelPath::new("missing-loader.exe").unwrap(),
    };
    let h = Harness::with_definition(def);
    let inst = h.instance("broken-loader");
    let item = h.item("framework", &[("loader.exe", b"loader")]);
    h.add(&inst, &item);
    let err = h.prepare(&inst, false).unwrap_err();
    assert!(matches!(
        err,
        agora_core::game_instance::InstanceError::LaunchError(LaunchError::ProgramMissing { .. })
    ));
    // The user can still start the game itself.
    assert!(h.prepare(&inst, true).is_ok());
}

#[test]
fn the_first_matching_alternative_wins() {
    let mut def = definition();
    def.launch_alternatives.insert(
        0,
        LaunchAlternative {
            id: "other".into(),
            when: Condition::Present(RelPath::new("other.exe").unwrap()),
            executable: GamePath::Runtime {
                path: RelPath::new("other.exe").unwrap(),
            },
            reason: "other".into(),
        },
    );
    let h = Harness::with_definition(def);
    let inst = h.instance("two-loaders");
    let item = h.item("both", &[("loader.exe", b"l"), ("other.exe", b"o")]);
    h.add(&inst, &item);
    let prepared = h.prepare(&inst, false).unwrap();
    assert_eq!(prepared.alternative.unwrap().id, "other");
}

// ---------------------------------------------------------------------------
// Creation Engine load order (MASTER_SPEC §26.6)
// ---------------------------------------------------------------------------

/// Plugin bytes: a TES4 record with flags and the given masters (see `game_load_order`'s tests).
fn plugin_file(flags: u32, masters: &[&str]) -> Vec<u8> {
    fn subrecord(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(kind);
        out.extend_from_slice(&u16::try_from(data.len()).unwrap().to_le_bytes());
        out.extend_from_slice(data);
    }
    let mut body = Vec::new();
    subrecord(&mut body, b"HEDR", &[0u8; 12]);
    for master in masters {
        let mut name = master.as_bytes().to_vec();
        name.push(0);
        subrecord(&mut body, b"MAST", &name);
        subrecord(&mut body, b"DATA", &[0u8; 8]);
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"TES4");
    out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&[0u8; 12]);
    out.extend_from_slice(&body);
    out
}

/// The facts the script rule hook would read from a plugin's TES4 header, for the test double.
fn plugin_facts(path: &str, bytes: &[u8]) -> Option<PluginFact> {
    if bytes.len() < 24 || &bytes[..4] != b"TES4" {
        return None;
    }
    let data_size = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let flags = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    let end = 24usize.checked_add(data_size)?;
    if bytes.len() < end {
        return None;
    }
    let mut masters = Vec::new();
    let mut at = 24;
    while at + 6 <= end {
        let kind = &bytes[at..at + 4];
        let size = u16::from_le_bytes(bytes[at + 4..at + 6].try_into().ok()?) as usize;
        let start = at + 6;
        if start + size > end {
            return None;
        }
        if kind == b"MAST" {
            let name = &bytes[start..start + size];
            let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
            masters.push(String::from_utf8_lossy(name).into_owned());
        }
        at = start + size;
    }
    let extension = path.rsplit_once('.').map(|(_, ext)| ext.to_lowercase());
    let extension = extension.as_deref();
    Some(PluginFact {
        masters,
        master: flags & 0x1 != 0 || matches!(extension, Some("esm") | Some("esl")),
        light: flags & 0x200 != 0 || extension == Some("esl"),
    })
}

fn engine_definition(implicit: &[&str]) -> GameDefinition {
    let mut def = definition();
    let rule = def.load_orders.first_mut().unwrap();
    rule.rules.kind = "script".into();
    rule.rules.implicit = implicit.iter().map(|s| s.to_string()).collect();
    def
}

/// The plugin lines of the instance's copy, without the two header lines.
fn body(h: &Harness, inst: &GameInstanceRecord) -> Vec<String> {
    h.lines(inst).into_iter().skip(2).collect()
}

/// A late master: the patch needs the base, and the base's layer loads after the patch's.
fn late_master_harness(name: &str) -> (Harness, GameInstanceRecord) {
    let h = Harness::with_definition(engine_definition(&[]));
    let inst = h.instance(name);
    let patch = h.item(
        "patch",
        &[("Data/Patch.esp", &plugin_file(0, &["Base.esm"])[..])],
    );
    let base = h.item("base", &[("Data/Base.esm", &plugin_file(1, &[])[..])]);
    h.add(&inst, &patch);
    h.add(&inst, &base);
    h.deploy(&inst);
    (h, inst)
}

#[test]
fn sort_moves_a_late_master_up_once_and_a_second_sort_does_nothing() {
    let (h, inst) = late_master_harness("sorted");
    assert_eq!(body(&h, &inst), ["*Patch.esp", "*Base.esm"]);

    let dry = game_load_order::sort(&h.ctx, &inst.instance_id, &h.def, true).unwrap();
    assert_eq!(dry.moves.len(), 1);
    assert!(!dry.written);
    assert_eq!(
        body(&h, &inst),
        ["*Patch.esp", "*Base.esm"],
        "a dry run writes nothing"
    );

    let sorted = game_load_order::sort(&h.ctx, &inst.instance_id, &h.def, false).unwrap();
    assert!(sorted.written);
    assert_eq!(body(&h, &inst), ["*Base.esm", "*Patch.esp"]);
    assert_eq!(h.lines(&inst)[0], HEADER[0]);

    let again = game_load_order::sort(&h.ctx, &inst.instance_id, &h.def, false).unwrap();
    assert!(again.moves.is_empty() && !again.written);
    assert!(game_load_order::check(&h.ctx, &inst.instance_id, &h.def)
        .unwrap()
        .is_empty());
}

#[test]
fn a_locked_master_stays_put_and_its_lock_survives_a_redeploy() {
    let (h, inst) = late_master_harness("locked");
    assert!(set_locked(&h.ctx, &inst.instance_id, &h.def, "Base.esm", true).unwrap());
    assert!(!set_locked(&h.ctx, &inst.instance_id, &h.def, "Base.esm", true).unwrap());
    let listed = list(&h.ctx, &inst.instance_id, &h.def).unwrap();
    assert!(listed
        .entries
        .iter()
        .any(|e| e.name == "Base.esm" && e.locked));

    // The patch loads above its locked master, and nothing may move the master.
    let report = game_load_order::sort(&h.ctx, &inst.instance_id, &h.def, false).unwrap();
    assert!(report.moves.is_empty());
    assert_eq!(report.blocked.len(), 1);
    assert_eq!(report.blocked[0].master, "Base.esm");
    assert_eq!(body(&h, &inst), ["*Patch.esp", "*Base.esm"]);

    // A new layer changes the deployed list, which rewrites the state file: the lock stays.
    let extra = h.item("extra", &[("Data/Extra.esp", &plugin_file(0, &[])[..])]);
    h.add(&inst, &extra);
    h.deploy(&inst);
    let listed = list(&h.ctx, &inst.instance_id, &h.def).unwrap();
    assert!(listed
        .entries
        .iter()
        .any(|e| e.name == "Base.esm" && e.locked));

    assert!(set_locked(&h.ctx, &inst.instance_id, &h.def, "Base.esm", false).unwrap());
    let listed = list(&h.ctx, &inst.instance_id, &h.def).unwrap();
    assert!(!listed.entries.iter().any(|e| e.locked));
}

#[test]
fn a_state_file_from_before_locks_still_loads() {
    let h = Harness::with_definition(engine_definition(&[]));
    let inst = h.instance("old-state");
    let item = h.item("mod", &[("Data/A.esp", &plugin_file(0, &[])[..])]);
    h.add(&inst, &item);
    h.deploy(&inst);
    let state_dir = h
        .copy_path(&inst)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    std::fs::write(
        state_dir.join("plugin_list_state.json"),
        br#"{"managed": ["A.esp"]}"#,
    )
    .unwrap();
    let listed = list(&h.ctx, &inst.instance_id, &h.def).unwrap();
    let a = listed.entries.iter().find(|e| e.name == "A.esp").unwrap();
    assert!(a.managed);
    assert!(!a.locked);
}

#[test]
fn move_places_a_plugin_and_refuses_to_move_a_locked_one() {
    let (h, inst) = late_master_harness("moved");
    let extra = h.item("extra", &[("Data/Extra.esp", &plugin_file(0, &[])[..])]);
    h.add(&inst, &extra);
    h.deploy(&inst);
    assert_eq!(body(&h, &inst), ["*Patch.esp", "*Base.esm", "*Extra.esp"]);

    let moved = game_load_order::move_plugin(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        "Extra.esp",
        &MoveTarget::Before("Patch.esp".into()),
    )
    .unwrap();
    assert!(moved.written);
    assert_eq!(body(&h, &inst), ["*Extra.esp", "*Patch.esp", "*Base.esm"]);

    set_locked(&h.ctx, &inst.instance_id, &h.def, "Extra.esp", true).unwrap();
    let err = game_load_order::move_plugin(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        "Extra.esp",
        &MoveTarget::Position(3),
    )
    .unwrap_err();
    assert!(matches!(err, LoadOrderError::Locked(_)), "{err}");
    assert_eq!(body(&h, &inst), ["*Extra.esp", "*Patch.esp", "*Base.esm"]);
}

#[test]
fn a_plugin_the_game_always_loads_is_shown_once_and_is_not_moved() {
    let h = Harness::with_definition(engine_definition(&["Base.esm"]));
    let inst = h.instance("implicit");
    let item = h.item(
        "base",
        &[
            ("Data/Base.esm", &plugin_file(1, &[])[..]),
            ("Data/Patch.esp", &plugin_file(0, &["Base.esm"])[..]),
        ],
    );
    h.add(&inst, &item);
    h.deploy(&inst);
    // The game loads Base.esm itself, so the deployed copy never names it (game_load_order docs).
    assert_eq!(body(&h, &inst), ["*Patch.esp"]);

    let order = game_load_order::order(&h.ctx, &inst.instance_id, &h.def).unwrap();
    let names: Vec<&str> = order.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["Base.esm", "Patch.esp"]);
    assert!(order.entries[0].implicit && order.entries[0].badges.iter().any(|b| b == "Master"));
    assert!(order.findings.is_empty(), "{:?}", order.findings);

    let report = game_load_order::sort(&h.ctx, &inst.instance_id, &h.def, false).unwrap();
    assert!(report.moves.is_empty() && !report.written);
    assert_eq!(body(&h, &inst), ["*Patch.esp"]);
    let moved = game_load_order::move_plugin(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        "Base.esm",
        &MoveTarget::Position(2),
    )
    .unwrap_err();
    assert!(matches!(moved, LoadOrderError::AlwaysLoaded(_)), "{moved}");
}

// ---- Review probes (Phase 4 slice 1) ----

#[test]
fn probe_empty_names_never_select_a_plugin() {
    let (h, inst) = late_master_harness("probe-empty");
    assert!(set_locked(&h.ctx, &inst.instance_id, &h.def, "", true).is_err());
    assert!(set_locked(&h.ctx, &inst.instance_id, &h.def, "   ", true).is_err());
    let to_front = game_load_order::MoveTarget::Position(1);
    assert!(
        game_load_order::move_plugin(&h.ctx, &inst.instance_id, &h.def, "", &to_front).is_err()
    );
    let before_nothing = game_load_order::MoveTarget::Before(String::new());
    assert!(game_load_order::move_plugin(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        "Patch.esp",
        &before_nothing
    )
    .is_err());
    assert_eq!(
        body(&h, &inst),
        ["*Patch.esp", "*Base.esm"],
        "nothing changed"
    );
}

#[test]
fn probe_sort_keeps_inactive_and_hand_written_lines() {
    let (h, inst) = late_master_harness("probe-keep");
    let path = list(&h.ctx, &inst.instance_id, &h.def).unwrap().path;
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("UserInactive.esp\n*UserActive.esp\n");
    std::fs::write(&path, text).unwrap();
    let before: std::collections::BTreeSet<String> = body(&h, &inst).into_iter().collect();
    game_load_order::sort(&h.ctx, &inst.instance_id, &h.def, false).unwrap();
    let after: std::collections::BTreeSet<String> = body(&h, &inst).into_iter().collect();
    assert_eq!(before, after, "sort only reorders lines");
    let lines = body(&h, &inst);
    let pos = |n: &str| {
        lines
            .iter()
            .position(|l| l.trim_start_matches('*') == n)
            .unwrap()
    };
    assert!(pos("Base.esm") < pos("Patch.esp"));
}

// ---------------------------------------------------------------------------
// The load order at launch (MASTER_SPEC §26.6)
// ---------------------------------------------------------------------------

/// Prepare a launch with `launch_anyway` as given, on the harness's machine.
fn prepare_with(
    h: &Harness,
    inst: &GameInstanceRecord,
    launch_anyway: bool,
) -> Result<agora_core::game_launch::PreparedLaunch, agora_core::game_instance::InstanceError> {
    let report = DiscoveryReport {
        installs: vec![h.install.discovered.clone()],
        warnings: vec![],
    };
    prepare_launch_with(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        LaunchOptions {
            launch_anyway,
            on_vfs_failure: VfsFailure::FallBack,
            ..Default::default()
        },
        &|| report.clone(),
        &SystemLauncher,
    )
}

/// Add a line to the instance's plugin list by hand, the way a user's own line gets there.
fn append_line(h: &Harness, inst: &GameInstanceRecord, line: &str) {
    let path = h.copy_path(inst);
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str(line);
    text.push_str("\r\n");
    std::fs::write(&path, text).unwrap();
}

#[test]
fn a_plugin_whose_master_is_missing_refuses_the_launch_until_launch_anyway() {
    let h = Harness::with_definition(engine_definition(&[]));
    let inst = h.instance("missing-master");
    let patch = h.item(
        "patch",
        &[("Data/Patch.esp", &plugin_file(0, &["Base.esm"])[..])],
    );
    h.add(&inst, &patch);

    let err = prepare_with(&h, &inst, false).unwrap_err();
    let agora_core::game_instance::InstanceError::LaunchError(LaunchError::LoadOrderProblems {
        findings,
    }) = &err
    else {
        panic!("expected a load order refusal, got {err:?}");
    };
    assert!(findings.iter().any(|f| matches!(
        f,
        agora_core::game_load_order::Finding::MasterNotEarlier {
            master,
            problem: agora_core::game_load_order::MasterProblem::Missing,
            ..
        } if master == "Base.esm"
    )));
    let message = err.to_string();
    assert!(
        message.contains("Base.esm") || message.contains("master"),
        "{message}"
    );
    assert!(
        message.contains("agora games instance plugins check <instance>"),
        "{message}"
    );

    let forced = prepare_with(&h, &inst, true).expect("launch_anyway starts the game");
    assert!(forced
        .load_order_findings
        .iter()
        .any(agora_core::game_load_order::Finding::refuses_launch));
}

#[test]
fn a_late_master_launches_with_a_warning_and_a_sort_would_fix_it() {
    let (h, inst) = late_master_harness("late-launch");

    // The game starts with a plugin before its master (the Phase 3 run of p3-modded did), so the
    // launch goes ahead and the warning says so.
    let prepared = prepare_with(&h, &inst, false).expect("a late master never refuses");
    assert!(prepared.load_order_findings.iter().any(|f| matches!(
        f,
        agora_core::game_load_order::Finding::MasterNotEarlier {
            problem: agora_core::game_load_order::MasterProblem::Later,
            ..
        }
    )));
    assert!(!prepared
        .load_order_findings
        .iter()
        .any(agora_core::game_load_order::Finding::refuses_launch));

    game_load_order::sort(&h.ctx, &inst.instance_id, &h.def, false).unwrap();
    let after = prepare_with(&h, &inst, false).expect("sorted, the launch is clean");
    assert!(after.load_order_findings.is_empty());
}

#[test]
fn a_missing_master_still_refuses_the_launch() {
    let h = Harness::with_definition(engine_definition(&[]));
    let inst = h.instance("missing-still");
    let patch = h.item(
        "patch",
        &[("Data/Patch.esp", &plugin_file(0, &["Gone.esm"])[..])],
    );
    h.add(&inst, &patch);

    let err = prepare_with(&h, &inst, false).unwrap_err();
    assert!(
        matches!(
            err,
            agora_core::game_instance::InstanceError::LaunchError(
                LaunchError::LoadOrderProblems { .. }
            )
        ),
        "{err:?}"
    );
}

#[test]
fn a_duplicate_line_only_warns_and_the_launch_goes_ahead() {
    let h = Harness::with_definition(engine_definition(&[]));
    let inst = h.instance("duplicate");
    let base = h.item("base", &[("Data/Base.esm", &plugin_file(1, &[])[..])]);
    let patch = h.item(
        "patch",
        &[("Data/Patch.esp", &plugin_file(0, &["Base.esm"])[..])],
    );
    h.add(&inst, &base);
    h.add(&inst, &patch);
    h.deploy(&inst);
    append_line(&h, &inst, "*Base.esm");

    let prepared = prepare_with(&h, &inst, false).expect("a duplicate line never refuses");
    assert!(prepared.load_order_findings.iter().any(|f| matches!(
        f,
        agora_core::game_load_order::Finding::DuplicateListing { plugin } if plugin == "Base.esm"
    )));
    assert!(!prepared
        .load_order_findings
        .iter()
        .any(agora_core::game_load_order::Finding::refuses_launch));
}

#[test]
fn the_check_lists_every_finding_and_only_the_missing_master_refuses() {
    let h = Harness::with_definition(engine_definition(&[]));
    let inst = h.instance("both-kinds");
    let base = h.item("base", &[("Data/Base.esm", &plugin_file(1, &[])[..])]);
    let patch = h.item(
        "patch",
        &[("Data/Patch.esp", &plugin_file(0, &["Base.esm"])[..])],
    );
    let orphan = h.item(
        "orphan",
        &[("Data/Orphan.esp", &plugin_file(0, &["Missing.esm"])[..])],
    );
    h.add(&inst, &base);
    h.add(&inst, &patch);
    h.add(&inst, &orphan);
    h.deploy(&inst);
    append_line(&h, &inst, "*Base.esm");

    let findings = game_load_order::check(&h.ctx, &inst.instance_id, &h.def).unwrap();
    let refusing: Vec<_> = findings.iter().filter(|f| f.refuses_launch()).collect();
    let warning: Vec<_> = findings.iter().filter(|f| !f.refuses_launch()).collect();
    assert_eq!(refusing.len(), 1, "{findings:?}");
    assert_eq!(warning.len(), 1, "{findings:?}");
    assert!(matches!(
        refusing[0],
        agora_core::game_load_order::Finding::MasterNotEarlier { .. }
    ));
    assert!(matches!(
        warning[0],
        agora_core::game_load_order::Finding::DuplicateListing { .. }
    ));

    // The launch refuses for the one that refuses, and names the other as well.
    let err = prepare_with(&h, &inst, false).unwrap_err();
    let agora_core::game_instance::InstanceError::LaunchError(LaunchError::LoadOrderProblems {
        findings: named,
    }) = err
    else {
        panic!("expected a load order refusal");
    };
    assert_eq!(named.len(), 2, "{named:?}");
    assert!(agora_core::game_load_order::describe_findings(&named).contains("more than once"));
}

#[test]
fn refuse_load_order_refuses_only_the_refusing_kinds() {
    use agora_core::game_launch::refuse_load_order;
    use agora_core::game_load_order::{Finding, MasterProblem};

    let warnings = vec![
        Finding::DuplicateListing {
            plugin: "A.esp".into(),
        },
        Finding::ListLevel {
            message: "'B.esp' has a header that cannot be read: bad".into(),
            items: vec!["B.esp".into()],
            refuses: false,
            fix: None,
        },
    ];
    assert_eq!(
        refuse_load_order(warnings.clone(), false).unwrap(),
        warnings
    );

    let cycle = vec![Finding::MasterCycle {
        plugins: vec!["A.esp".into(), "B.esp".into()],
    }];
    assert!(refuse_load_order(cycle.clone(), false).is_err());
    assert_eq!(refuse_load_order(cycle.clone(), true).unwrap(), cycle);

    // A late master only warns: the game starts with the plugin before its master.
    let late = vec![Finding::MasterNotEarlier {
        plugin: "A.esp".into(),
        master: "B.esm".into(),
        problem: MasterProblem::Later,
        movable: true,
    }];
    assert_eq!(refuse_load_order(late.clone(), false).unwrap(), late);
    let missing = vec![Finding::MasterNotEarlier {
        plugin: "A.esp".into(),
        master: "B.esm".into(),
        problem: MasterProblem::Missing,
        movable: false,
    }];
    assert!(refuse_load_order(missing, false).is_err());
    let full = vec![Finding::ListLevel {
        message: "255 full plugins are active; the game loads at most 254".into(),
        items: Vec::new(),
        refuses: true,
        fix: None,
    }];
    assert!(refuse_load_order(full, false).is_err());
}

#[test]
fn a_sorter_that_drops_an_item_is_refused() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    def.load_orders.first_mut().unwrap().rules.sorter = Some(sorter_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("sorter-drops");
    let item = h.item(
        "mod",
        &[
            ("Data/A.esp", b"a"),
            ("Data/B.esp", b"b"),
            ("Data/C.esp", b"c"),
        ],
    );
    h.add(&inst, &item);
    h.deploy(&inst);

    let before = h.plugin_names(&inst);
    let mut order: Vec<String> = before.iter().map(|(name, ..)| name.clone()).collect();
    order.pop();
    h.answer_sorting(SorterReply {
        order,
        ..Default::default()
    });

    let error =
        game_load_order::sort_and_order(&h.ctx, &inst.instance_id, &h.def, false).unwrap_err();
    assert!(
        matches!(error, LoadOrderError::SorterOrder { .. }),
        "{error}"
    );
    assert_eq!(h.plugin_names(&inst), before, "nothing was written");
}

#[test]
fn a_sorter_that_adds_an_item_is_refused() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    def.load_orders.first_mut().unwrap().rules.sorter = Some(sorter_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("sorter-adds");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);

    let before = h.plugin_names(&inst);
    let mut order: Vec<String> = before.iter().map(|(name, ..)| name.clone()).collect();
    order.push("NotInstalled.esp".into());
    h.answer_sorting(SorterReply {
        order,
        ..Default::default()
    });

    let error =
        game_load_order::sort_and_order(&h.ctx, &inst.instance_id, &h.def, false).unwrap_err();
    assert!(
        matches!(error, LoadOrderError::SorterOrder { .. }),
        "{error}"
    );
    assert_eq!(h.plugin_names(&inst), before, "nothing was written");
}

#[test]
fn a_sorter_cannot_move_a_locked_item() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    def.load_orders.first_mut().unwrap().rules.sorter = Some(sorter_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("sorter-locked");
    let item = h.item(
        "mod",
        &[
            ("Data/A.esp", b"a"),
            ("Data/B.esp", b"b"),
            ("Data/C.esp", b"c"),
        ],
    );
    h.add(&inst, &item);
    h.deploy(&inst);
    set_locked(&h.ctx, &inst.instance_id, &h.def, "B.esp", true).unwrap();

    let before = h.plugin_names(&inst);
    let order = vec![
        "A.esp".to_string(),
        "C.esp".to_string(),
        "B.esp".to_string(),
    ];
    h.answer_sorting(SorterReply {
        order,
        ..Default::default()
    });

    let (report, _order) =
        game_load_order::sort_and_order(&h.ctx, &inst.instance_id, &h.def, false).unwrap();
    assert_eq!(report.mode, SortMode::Sorter);
    assert!(report.moves.is_empty(), "{:?}", report.moves);
    assert_eq!(
        h.plugin_names(&inst),
        before,
        "the locked item kept its place"
    );
}

#[test]
fn a_sorter_order_is_applied_and_written() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    def.load_orders.first_mut().unwrap().rules.sorter = Some(sorter_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("sorter-applies");
    let item = h.item(
        "mod",
        &[
            ("Data/A.esp", b"a"),
            ("Data/B.esp", b"b"),
            ("Data/C.esp", b"c"),
        ],
    );
    h.add(&inst, &item);
    h.deploy(&inst);

    h.answer_sorting(SorterReply {
        order: vec![
            "C.esp".to_string(),
            "B.esp".to_string(),
            "A.esp".to_string(),
        ],
        notes: vec![SorterNote {
            item: "C.esp".into(),
            level: "warn".into(),
            text: "this plugin is dirty".into(),
        }],
        general: vec![SorterNote {
            item: String::new(),
            level: "info".into(),
            text: "the list is up to date".into(),
        }],
        checks: Vec::new(),
    });

    let (report, order) =
        game_load_order::sort_and_order(&h.ctx, &inst.instance_id, &h.def, false).unwrap();
    assert_eq!(report.mode, SortMode::Sorter);
    assert!(report.written);
    assert_eq!(
        h.plugin_names(&inst)
            .into_iter()
            .map(|(name, ..)| name)
            .collect::<Vec<_>>(),
        ["C.esp", "B.esp", "A.esp"]
    );
    assert!(order
        .notes
        .iter()
        .any(|note| note.plugin == "C.esp" && note.message == "this plugin is dirty"));
    assert!(order
        .notes
        .iter()
        .any(|note| note.plugin.is_empty() && note.message == "the list is up to date"));
}

#[test]
fn reading_a_list_does_not_call_the_sorter_when_notes_are_cached() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    def.load_orders.first_mut().unwrap().rules.sorter = Some(sorter_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("notes-cached");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    let note = SorterNote {
        item: "A.esp".into(),
        level: "warn".into(),
        text: "a saved note".into(),
    };
    h.answer_sorting(SorterReply {
        order: vec!["A.esp".into()],
        notes: vec![note.clone()],
        general: Vec::new(),
        checks: Vec::new(),
    });
    game_load_order::refresh_sorter_notes(&h.ctx, &inst.instance_id, &h.def, None).unwrap();
    h.reset_sorter_calls();

    let order = game_load_order::order(&h.ctx, &inst.instance_id, &h.def).unwrap();
    assert_eq!(h.sorter_calls(), 0, "a plain read asked the sorter");
    assert!(!order.notes_out_of_date);
    assert_eq!(order.notes.len(), 1);
    assert_eq!(order.notes[0].message, "a saved note");
}

#[test]
fn changing_an_item_makes_cached_notes_stale() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    def.load_orders.first_mut().unwrap().rules.sorter = Some(sorter_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("notes-stale");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    h.answer_sorting(SorterReply {
        order: vec!["A.esp".into()],
        notes: vec![SorterNote {
            item: "A.esp".into(),
            level: "warn".into(),
            text: "a saved note".into(),
        }],
        general: Vec::new(),
        checks: Vec::new(),
    });
    game_load_order::refresh_sorter_notes(&h.ctx, &inst.instance_id, &h.def, None).unwrap();

    set_active(&h.ctx, &inst.instance_id, &h.def, "A.esp", false).unwrap();
    h.reset_sorter_calls();
    let order = game_load_order::order(&h.ctx, &inst.instance_id, &h.def).unwrap();
    assert!(
        order.notes_out_of_date,
        "the changed item left the notes looking current"
    );
    assert!(order.notes.is_empty());
    assert_eq!(h.sorter_calls(), 0, "a stale read ran the sorter");
}

#[test]
fn a_plain_list_read_marks_uncached_notes_out_of_date() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    def.load_orders.first_mut().unwrap().rules.sorter = Some(sorter_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("sorter-notes");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    h.answer_sorting(SorterReply {
        order: vec!["A.esp".to_string()],
        notes: vec![SorterNote {
            item: "A.esp".into(),
            level: "error".into(),
            text: "needs a patch".into(),
        }],
        ..Default::default()
    });

    let order = game_load_order::order(&h.ctx, &inst.instance_id, &h.def).unwrap();
    assert!(order.notes.is_empty());
    assert!(order.notes_out_of_date);
    assert_eq!(h.sorter_calls(), 0, "a plain read ran the sorter");
}

#[test]
fn the_check_reports_loot_moves_and_checks_but_not_its_say_messages() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    def.load_orders.first_mut().unwrap().rules.sorter = Some(sorter_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("loot-check");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    h.answer_sorting(SorterReply {
        order: vec!["B.esp".into(), "A.esp".into()],
        notes: vec![
            SorterNote {
                item: "A.esp".into(),
                level: "warn".into(),
                text: "a warning from LOOT".into(),
            },
            SorterNote {
                item: String::new(),
                level: "info".into(),
                text: "a say message for the plugin view".into(),
            },
        ],
        general: vec![SorterNote {
            item: String::new(),
            level: "error".into(),
            text: "an error from LOOT".into(),
        }],
        checks: vec![
            SorterNote {
                item: "A.esp".into(),
                level: "info".into(),
                text: "LOOT records 2 identical-to-master records in 'A.esp'.".into(),
            },
            SorterNote {
                item: "A.esp".into(),
                level: "warn".into(),
                text: "LOOT marks 'A.esp' as incompatible with 'B.esp', which is active too."
                    .into(),
            },
        ],
    });

    let findings = game_load_order::check_in(&h.ctx, &inst.instance_id, &h.def, None).unwrap();
    let messages: Vec<String> = findings.iter().map(|f| f.message()).collect();
    assert!(
        messages
            .iter()
            .any(|m| m == "Warning: LOOT would move 2 plugins."),
        "the finding says what would happen, and leaves the command to the CLI: {messages:?}"
    );
    assert!(
        messages.contains(&"Warning: a warning from LOOT".to_string()),
        "{messages:?}"
    );
    assert!(
        messages.contains(&"Error: an error from LOOT".to_string()),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("Info: LOOT records 2 identical-to-master records")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.starts_with("Warning: LOOT marks 'A.esp' as incompatible")),
        "{messages:?}"
    );
    assert!(
        !messages.iter().any(|m| m.contains("a say message")),
        "an info message must stay in the plugin view: {messages:?}"
    );
    let moves = findings.iter().find_map(|f| match f {
        game_load_order::Finding::SorterMoves { moves, .. } => Some(moves),
        _ => None,
    });
    assert_eq!(moves.map(Vec::len), Some(2), "{findings:?}");
    assert_eq!(h.sorter_calls(), 1);

    // The same order asks for the same check from the cache, not the sorter again.
    let again = game_load_order::check_in(&h.ctx, &inst.instance_id, &h.def, None).unwrap();
    assert_eq!(again.len(), findings.len());
    assert_eq!(h.sorter_calls(), 1, "the cached check ran the sorter again");
}

#[test]
fn a_sorter_with_no_masterlist_says_how_to_get_one_and_names_the_setting() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    let mut rule = sorter_rule();
    rule.update = Some("update".into());
    def.load_orders.first_mut().unwrap().rules.sorter = Some(rule);
    let h = Harness::with_definition(def);
    let inst = h.instance("loot-no-masterlist");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    {
        let conn = agora_core::db::local_state_connection(&h.ctx.paths.local_state_db()).unwrap();
        agora_core::db::set_setting(&conn, "network_plugins_enabled", &serde_json::json!(false))
            .unwrap();
    }

    let findings = game_load_order::check_in(&h.ctx, &inst.instance_id, &h.def, None).unwrap();
    let info = findings
        .iter()
        .map(|f| f.message())
        .find(|m| m.starts_with("Info: No LOOT masterlist is saved yet"))
        .expect("the missing masterlist is reported");
    assert!(
        info.contains("Let plugins reach the network in Settings"),
        "the setting is named the way Settings labels it: {info}"
    );
    assert!(
        !info.contains("network_plugins_enabled") && !info.contains("agora "),
        "no internal key and no command reach the desktop: {info}"
    );
    assert_eq!(
        h.sorter_calls(),
        0,
        "a missing masterlist must not run the sorter"
    );
}

#[test]
fn a_failed_sorter_is_reported_as_could_not_check() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    def.load_orders.first_mut().unwrap().rules.sorter = Some(sorter_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("loot-failure");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    // The fake sorter has no reply, which the package reports as "no answer", never "clean".
    let findings = game_load_order::check_in(&h.ctx, &inst.instance_id, &h.def, None).unwrap();
    let message = findings
        .iter()
        .map(|f| f.message())
        .find(|m| m.contains("could not be checked"))
        .expect("a failed sorter is reported");
    assert!(message.starts_with("Warning:"), "{message}");
}

#[test]
fn a_masterlist_update_error_names_the_setting_that_turned_it_off() {
    let mut def = definition();
    let mut rule = sorter_rule();
    rule.update = Some("update".into());
    def.load_orders.first_mut().unwrap().rules.sorter = Some(rule);
    let h = Harness::with_definition(def);
    let inst = h.instance("update-fail");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    h.fail_update("This kind of request is turned off in Settings (attempted: Plugin).");

    let error = game_load_order::update_sorter(&h.ctx, &inst.instance_id, &h.def, None)
        .expect_err("the update fails");
    let message = error.to_string();
    assert!(message.contains("turned off in Settings"), "{message}");
    assert!(
        message.contains("Let plugins reach the network in Settings"),
        "the setting is named the way Settings labels it: {message}"
    );
}

#[test]
fn a_launch_says_when_overlaps_could_not_be_checked() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.overlaps = Some(overlaps_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("launch-overlaps-fail");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    h.fail_overlaps("the reader timed out");

    let prepared = h.prepare(&inst, false).expect("the launch prepares");
    let line = prepared
        .load_order_findings
        .iter()
        .map(agora_core::game_load_order::Finding::message)
        .find(|line| line.contains("overlaps could not be checked"))
        .expect("a launch says the overlaps could not be checked");
    assert!(line.contains("timed out"), "{line}");
}

#[test]
fn a_launch_reports_the_overlaps_line_the_check_reports() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.overlaps = Some(overlaps_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("launch-overlaps");
    let item = h.item(
        "mod",
        &[
            ("Data/A.esp", b"a"),
            ("Data/B.esp", b"b"),
            ("Data/C.esp", b"c"),
        ],
    );
    h.add(&inst, &item);
    h.deploy(&inst);
    h.answer_overlaps(OverlapReply {
        keys: vec![overlap_key(
            "Game:000001",
            "GMST fJumpHeightMin",
            &[("A.esp", "original"), ("B.esp", "old"), ("C.esp", "new")],
        )],
        notes: Vec::new(),
    });

    let checks =
        agora_core::game_instance::launch_checks(&h.ctx, &inst, &h.def).expect("the check runs");
    let check_line = checks
        .load_order
        .iter()
        .map(agora_core::game_load_order::Finding::message)
        .find(|line| line.starts_with("Info: 1 conflict between 1 pair"))
        .expect("the check prints the overlaps line");

    let prepared = h.prepare(&inst, false).expect("the launch prepares");
    assert!(
        prepared
            .load_order_findings
            .iter()
            .map(agora_core::game_load_order::Finding::message)
            .any(|line| line == check_line),
        "the launch did not print the check's overlaps line: {:?}",
        prepared.load_order_findings
    );
}

#[test]
fn overlaps_are_cached_and_a_plain_read_does_not_run_the_reader() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.overlaps = Some(overlaps_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("overlaps-cache");
    let item = h.item(
        "mod",
        &[
            ("Data/A.esp", b"a"),
            ("Data/B.esp", b"b"),
            ("Data/C.esp", b"c"),
        ],
    );
    h.add(&inst, &item);
    h.deploy(&inst);
    h.answer_overlaps(OverlapReply {
        keys: vec![overlap_key(
            "Game:000001",
            "GMST fJumpHeightMin",
            &[("A.esp", "original"), ("B.esp", "old"), ("C.esp", "new")],
        )],
        notes: Vec::new(),
    });

    let report = game_load_order::refresh_overlaps(&h.ctx, &inst.instance_id, &h.def, None)
        .expect("overlaps were checked");
    assert_eq!(report.pairs.len(), 1);
    assert_eq!(report.pairs[0].winner, "C.esp");
    assert_eq!(report.pairs[0].loser, "B.esp");
    assert_eq!(h.overlaps_calls(), 1);

    let order = game_load_order::order_in(&h.ctx, &inst.instance_id, &h.def, None).unwrap();
    assert_eq!(order.overlaps.as_ref().map(|r| r.pairs.len()), Some(1));
    assert!(!order.overlaps_out_of_date);
    assert_eq!(h.overlaps_calls(), 1, "a plain read ran the reader");
}

#[test]
fn an_overlaps_reader_failure_says_could_not_check_not_no_conflicts() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.overlaps = Some(overlaps_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("overlaps-failure");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    h.fail_overlaps("the reader could not open a plugin file");

    let error =
        game_load_order::refresh_overlaps(&h.ctx, &inst.instance_id, &h.def, None).unwrap_err();
    assert!(matches!(error, LoadOrderError::Overlaps { .. }), "{error}");
    assert!(error.to_string().contains("could not open"));

    let order = game_load_order::order_in(&h.ctx, &inst.instance_id, &h.def, None).unwrap();
    assert!(order.overlaps.is_none());
    assert!(order.overlaps_out_of_date);
}

#[test]
fn an_overlaps_reply_naming_an_unknown_plugin_is_refused() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.overlaps = Some(overlaps_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("overlaps-malformed");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    h.answer_overlaps(OverlapReply {
        keys: vec![overlap_key(
            "Game:000001",
            "GMST fJumpHeightMin",
            &[("A.esp", "old"), ("NotLoaded.esp", "new")],
        )],
        notes: Vec::new(),
    });

    let error =
        game_load_order::refresh_overlaps(&h.ctx, &inst.instance_id, &h.def, None).unwrap_err();
    assert!(
        matches!(error, LoadOrderError::OverlapsReply { .. }),
        "{error}"
    );
    assert!(error.to_string().contains("does not load"));
}

#[test]
fn a_load_after_rule_is_stored_and_shown_with_its_items() {
    let h = Harness::new();
    let inst = h.instance("rule-store");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);

    let list = h.def.load_orders.first().unwrap().id.clone();
    assert!(game_load_order::add_load_after_rule(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        None,
        "A.esp",
        "B.esp"
    )
    .unwrap());
    assert!(!game_load_order::add_load_after_rule(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        None,
        "a.ESP",
        "b.esp"
    )
    .unwrap());
    assert_eq!(
        game_load_order::load_after_rules(&h.ctx, &inst.instance_id, &list).unwrap(),
        [game_load_order::LoadAfterRule {
            item: "A.esp".into(),
            after: "B.esp".into(),
        }]
    );
    assert_eq!(
        game_load_order::load_after_rule_views(&h.ctx, &inst.instance_id, &h.def, None).unwrap(),
        [game_load_order::LoadAfterRuleView {
            item: "A.esp".into(),
            after: "B.esp".into(),
            unused: None,
        }]
    );
}

#[test]
fn a_rule_whose_item_left_the_list_is_kept_and_shown_unused() {
    let h = Harness::new();
    let inst = h.instance("rule-unused");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);

    game_load_order::add_load_after_rule(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        None,
        "Gone.esp",
        "A.esp",
    )
    .unwrap();
    let views =
        game_load_order::load_after_rule_views(&h.ctx, &inst.instance_id, &h.def, None).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].unused, Some("Gone.esp".to_string()));
    assert_eq!(
        game_load_order::load_after_rules(&h.ctx, &inst.instance_id, "plugins")
            .unwrap()
            .len(),
        1,
        "an unused rule is kept"
    );
}

#[test]
fn a_rule_against_itself_is_refused() {
    let h = Harness::new();
    let inst = h.instance("rule-self");
    let item = h.item("mod", &[("Data/A.esp", b"a")]);
    h.add(&inst, &item);
    h.deploy(&inst);

    let error = game_load_order::add_load_after_rule(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        None,
        "A.esp",
        "a.ESP",
    )
    .unwrap_err();
    assert!(matches!(error, LoadOrderError::RuleSelf(_)), "{error}");
}

#[test]
fn a_rule_that_contradicts_a_master_is_refused() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    let h = Harness::with_definition(def);
    let inst = h.instance("rule-master");
    let a = plugin_file(0, &["B.esm"]);
    let b = plugin_file(1, &[]);
    let item = h.item(
        "mod",
        &[("Data/A.esp", a.as_slice()), ("Data/B.esm", b.as_slice())],
    );
    h.add(&inst, &item);
    h.deploy(&inst);

    let error = game_load_order::add_load_after_rule(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        None,
        "B.esm",
        "A.esp",
    )
    .unwrap_err();
    assert!(
        matches!(error, LoadOrderError::RuleContradictsMaster { .. }),
        "{error}"
    );
}

#[test]
fn a_rule_that_would_make_a_loop_is_refused() {
    let h = Harness::new();
    let inst = h.instance("rule-loop");
    let item = h.item(
        "mod",
        &[
            ("Data/A.esp", b"a"),
            ("Data/B.esp", b"b"),
            ("Data/C.esp", b"c"),
        ],
    );
    h.add(&inst, &item);
    h.deploy(&inst);

    for (item, after) in [("A.esp", "B.esp"), ("B.esp", "C.esp")] {
        game_load_order::add_load_after_rule(&h.ctx, &inst.instance_id, &h.def, None, item, after)
            .unwrap();
    }
    let error = game_load_order::add_load_after_rule(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        None,
        "C.esp",
        "A.esp",
    )
    .unwrap_err();
    assert!(matches!(error, LoadOrderError::RuleCycle { .. }), "{error}");
}

#[test]
fn the_masters_only_sort_honours_a_load_after_rule() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    let h = Harness::with_definition(def);
    let inst = h.instance("rule-sort");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    game_load_order::add_load_after_rule(&h.ctx, &inst.instance_id, &h.def, None, "A.esp", "B.esp")
        .unwrap();

    let (report, order) =
        game_load_order::sort_and_order(&h.ctx, &inst.instance_id, &h.def, false).unwrap();
    assert_eq!(report.mode, SortMode::Masters);
    let names: Vec<&str> = order.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["B.esp", "A.esp"]);
}

#[test]
fn a_sorter_request_carries_the_users_load_after_rules() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    def.load_orders.first_mut().unwrap().rules.sorter = Some(sorter_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("rule-sorter");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    game_load_order::add_load_after_rule(&h.ctx, &inst.instance_id, &h.def, None, "A.esp", "B.esp")
        .unwrap();
    let current: Vec<String> = h
        .plugin_names(&inst)
        .into_iter()
        .map(|(name, ..)| name)
        .collect();
    h.answer_sorting(SorterReply {
        order: current,
        ..Default::default()
    });

    game_load_order::sort_and_order(&h.ctx, &inst.instance_id, &h.def, false).unwrap();
    let request = h.last_sort_request().expect("the sorter was asked");
    assert_eq!(
        request.rules,
        [agora_game_api::UserLoadOrderRule {
            item: "A.esp".into(),
            after: "B.esp".into(),
        }]
    );
}

#[test]
fn a_move_that_breaks_a_rule_is_refused_unless_it_may_remove_it() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    let h = Harness::with_definition(def);
    let inst = h.instance("rule-move");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    game_load_order::add_load_after_rule(&h.ctx, &inst.instance_id, &h.def, None, "A.esp", "B.esp")
        .unwrap();
    game_load_order::sort_and_order(&h.ctx, &inst.instance_id, &h.def, false).unwrap();

    let target = MoveTarget::Before("B.esp".to_string());
    let error =
        game_load_order::move_plugin_in(&h.ctx, &inst.instance_id, &h.def, None, "A.esp", &target)
            .unwrap_err();
    assert!(
        matches!(error, LoadOrderError::BreaksRule { .. }),
        "{error}"
    );
    assert_eq!(
        game_load_order::load_after_rules(&h.ctx, &inst.instance_id, "plugins")
            .unwrap()
            .len(),
        1,
        "a refused move removes nothing"
    );

    let report = game_load_order::move_plugin_in_breaking_rules(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        None,
        "A.esp",
        &target,
    )
    .expect("the move may remove the rule");
    assert_eq!(
        report.removed_rules,
        [game_load_order::LoadAfterRule {
            item: "A.esp".into(),
            after: "B.esp".into(),
        }]
    );
    assert!(
        game_load_order::load_after_rules(&h.ctx, &inst.instance_id, "plugins")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn the_check_reports_conflicts_and_warns_only_about_a_pair_new_since_the_last_launch() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.overlaps = Some(overlaps_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("overlaps-check");
    let item = h.item(
        "mod",
        &[
            ("Data/A.esp", b"a"),
            ("Data/B.esp", b"b"),
            ("Data/C.esp", b"c"),
        ],
    );
    h.add(&inst, &item);
    h.deploy(&inst);
    h.answer_overlaps(OverlapReply {
        keys: vec![overlap_key(
            "Game:000001",
            "GMST fJumpHeightMin",
            &[("A.esp", "original"), ("B.esp", "old"), ("C.esp", "new")],
        )],
        notes: Vec::new(),
    });
    let order = game_load_order::order_in(&h.ctx, &inst.instance_id, &h.def, None).unwrap();

    // No recorded session yet: the count is known, but nothing can be "new since" it.
    let findings = game_load_order::overlap_findings(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        std::slice::from_ref(&order),
    );
    assert!(findings
        .iter()
        .all(|f| !f.message().contains("now replaces")));
    assert!(
        findings
            .iter()
            .any(|f| f.message().starts_with("Info: 1 conflict between 1 pair")),
        "{findings:?}"
    );

    // A recorded session without C makes the pair new, because C was added.
    let conn = agora_core::db::local_state_connection(&h.ctx.paths.local_state_db()).unwrap();
    let manifest = agora_core::session_ledger::LaunchManifest {
        load_order: vec![
            agora_core::session_ledger::LoadOrderEntry {
                list: "plugins".into(),
                name: "A.esp".into(),
                active: true,
            },
            agora_core::session_ledger::LoadOrderEntry {
                list: "plugins".into(),
                name: "B.esp".into(),
                active: true,
            },
        ],
        owner_layers: Vec::new(),
        ..Default::default()
    };
    agora_core::session_ledger::begin(
        &conn,
        &inst.instance_id,
        "2026-01-01T00:00:00Z",
        &manifest,
        agora_core::session_ledger::Owner { pid: 1, started: 0 },
    )
    .unwrap();
    drop(conn);

    let findings = game_load_order::overlap_findings(&h.ctx, &inst.instance_id, &h.def, &[order]);
    let warning = findings
        .iter()
        .find(|f| f.message().contains("now replaces"))
        .expect("a new pair is warned about");
    assert_eq!(
        warning,
        &game_load_order::Finding::ListLevel {
            message: "Warning: 'C.esp' now replaces 1 change made by 'B.esp' (e.g. GMST \
                      fJumpHeightMin). Keep this order, or let 'B.esp' win."
                .to_string(),
            items: vec!["C.esp".into(), "B.esp".into()],
            refuses: false,
            fix: None,
        }
    );
}

#[test]
fn a_failed_overlaps_reader_is_reported_as_could_not_check() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.overlaps = Some(overlaps_rule());
    let h = Harness::with_definition(def);
    let inst = h.instance("overlaps-check-failure");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    h.fail_overlaps("the reader timed out");
    let order = game_load_order::order_in(&h.ctx, &inst.instance_id, &h.def, None).unwrap();

    let findings = game_load_order::overlap_findings(&h.ctx, &inst.instance_id, &h.def, &[order]);
    let message = findings
        .iter()
        .map(game_load_order::Finding::message)
        .find(|message| message.contains("overlaps could not be checked"))
        .expect("a failed reader is reported, not a clean list");
    assert!(message.contains("could not be checked"), "{message}");
    assert!(message.contains("timed out"), "{message}");
}

#[test]
fn a_rule_is_not_added_when_the_lists_rules_cannot_be_read() {
    let mut def = definition();
    def.load_orders.first_mut().unwrap().rules.kind = "script".into();
    let h = Harness::with_definition(def);
    let inst = h.instance("rule-rules-fail");
    let item = h.item("mod", &[("Data/A.esp", b"a"), ("Data/B.esp", b"b")]);
    h.add(&inst, &item);
    h.deploy(&inst);
    h.fail_rules("the game's rule reader timed out");

    let error = game_load_order::add_load_after_rule(
        &h.ctx,
        &inst.instance_id,
        &h.def,
        None,
        "A.esp",
        "B.esp",
    )
    .unwrap_err();
    assert!(matches!(error, LoadOrderError::RulesStore(_)), "{error}");
    assert!(error.to_string().contains("cannot be checked"), "{error}");
    assert!(
        game_load_order::load_after_rules(&h.ctx, &inst.instance_id, "plugins")
            .unwrap()
            .is_empty()
    );
}
