//! Review batch 3 (G): the per-user files restore acts only on the session it checked, under the
//! lock it names, proves every backup first, and never removes what it cannot prove is its own.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agora_core::ctx::CoreContext;
use agora_core::game_registry::{GameRegistry, PackageSource};
use agora_core::game_user_files::{
    finish_starting, record_process, recover_finished_sessions, restore,
    restore_finished_for_instance, restore_forced, restore_locked, swap_in,
};
use agora_core::lock_manager::LockResource;
use agora_core::process_identity::{self, ProcessIdentity};
use agora_game_api::{
    DeploymentStrategy, GameDefinition, GameId, GamePackage, GamePath, PackageDefinition, RelPath,
    StoreId, StoreIdentifier, UserDataLocation, UserFileMapping, UserFileStrategy,
};
use tempfile::TempDir;

static TEST_LOCK: Mutex<()> = Mutex::new(());

struct TestHarness {
    _lock: std::sync::MutexGuard<'static, ()>,
    _data_dir: TempDir,
    user_data_dir: TempDir,
    ctx: CoreContext,
    running_from: PathBuf,
}

impl TestHarness {
    fn new() -> Self {
        let lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let data_dir = TempDir::new().unwrap();
        let user_data_dir = TempDir::new().unwrap();
        std::env::set_var("AGORA_TEST_USER_DATA_ROOT", user_data_dir.path());
        let ctx = CoreContext::for_testing(data_dir.path().join("app_data"));
        let _ = agora_core::db::init_local_state_db(&ctx.paths.local_state_db());
        let running_from = data_dir.path().join("running_from");
        std::fs::create_dir_all(&running_from).unwrap();
        Self {
            _lock: lock,
            _data_dir: data_dir,
            user_data_dir,
            ctx,
            running_from,
        }
    }

    fn plugins(&self) -> PathBuf {
        self.user_data_dir
            .path()
            .join("local")
            .join("Skyrim Special Edition")
            .join("Plugins.txt")
    }

    fn ini(&self) -> PathBuf {
        self.user_data_dir
            .path()
            .join("documents")
            .join("My Games")
            .join("Skyrim Special Edition")
            .join("Skyrim.ini")
    }

    fn instance_dir(&self, id: &str) -> PathBuf {
        let dir = self.ctx.paths.instances_root().join(id);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        std::env::remove_var("AGORA_TEST_USER_DATA_ROOT");
    }
}

fn mapping(
    location: UserDataLocation,
    source: &str,
    instance: &str,
    stores: Vec<StoreId>,
) -> UserFileMapping {
    UserFileMapping {
        source: GamePath::UserData {
            location,
            path: RelPath::new(source).unwrap(),
        },
        instance_path: RelPath::new(instance).unwrap(),
        strategy: UserFileStrategy::JournaledSwap,
        stores,
    }
}

fn test_skyrim_definition() -> GameDefinition {
    GameDefinition {
        long_path_aware: false,
        snapshot: None,
        mo2_game_name: None,
        import_ids: Default::default(),
        session: Default::default(),
        id: GameId::new("skyrim-se").unwrap(),
        extends: None,
        name: "The Elder Scrolls V: Skyrim Special Edition".to_string(),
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
        version_sources: vec![],
        deployment: DeploymentStrategy::VirtualFileSystem,
        content_rules: vec![],
        framework_ids: vec![],
        tool_ids: vec![],
        launch: None,
        user_files: vec![
            mapping(
                UserDataLocation::LocalAppData,
                "Skyrim Special Edition/Plugins.txt",
                "user/Plugins.txt",
                vec![StoreId::steam()],
            ),
            mapping(
                UserDataLocation::Documents,
                "My Games/Skyrim Special Edition/Skyrim.ini",
                "user/Skyrim.ini",
                vec![StoreId::steam()],
            ),
            mapping(
                UserDataLocation::LocalAppData,
                "Skyrim Special Edition GOG/Plugins.txt",
                "user/Plugins.txt",
                vec![StoreId::gog()],
            ),
        ],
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

/// One mapping that applies to every store, so a journal naming another store resolves to the
/// same real file.
fn all_stores_definition() -> GameDefinition {
    let mut def = test_skyrim_definition();
    def.user_files = vec![mapping(
        UserDataLocation::LocalAppData,
        "Skyrim Special Edition/Plugins.txt",
        "user/Plugins.txt",
        Vec::new(),
    )];
    def
}

struct TestPackage(PackageDefinition);

impl GamePackage for TestPackage {
    fn definition(&self) -> &PackageDefinition {
        &self.0
    }
}

fn skyrim_registry(def: &GameDefinition) -> Arc<GameRegistry> {
    let mut builder = GameRegistry::builder();
    let package = PackageDefinition {
        id: format!("test.{}", def.id),
        version: semver::Version::new(0, 1, 0),
        api_range: semver::VersionReq::parse(">=0.1, <0.2").unwrap(),
        parents: vec![],
        game_templates: std::collections::BTreeMap::new(),
        behaviours: None,
        games: vec![def.clone()],
        frameworks: vec![],
        tools: vec![],
    };
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "test".into(),
            },
            Arc::new(TestPackage(package)),
        )
        .unwrap();
    Arc::new(builder.build())
}

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn dead_process() -> ProcessIdentity {
    ProcessIdentity {
        pid: u32::MAX - 2,
        start_time: 5,
        expected_exe: None,
        job: None,
    }
}

/// Swap in Plugins.txt (player original, instance copy) and record a game that has since exited.
fn swap_one_file(h: &TestHarness, def: &GameDefinition, instance: &str, ctx: &CoreContext) {
    put(&h.plugins(), "Player original\n");
    put(
        &h.instance_dir(instance).join("user/Plugins.txt"),
        "Instance copy\n",
    );
    swap_in(ctx, instance, def, &StoreId::steam(), &h.running_from).unwrap();
    record_process(ctx, &def.id, &StoreId::steam(), dead_process()).unwrap();
}

#[test]
fn swap_backs_up_a_user_file_that_appears_after_the_absence_check() {
    let h = TestHarness::new();
    let def = all_stores_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    let store = StoreId::steam();
    let real = h.plugins();
    put(
        &h.instance_dir("instance-a").join("user/Plugins.txt"),
        "Instance copy\n",
    );
    let journal_path = journal_path(&ctx);
    let journal_writes = Arc::new(AtomicUsize::new(0));
    let arrivals = Arc::new(AtomicUsize::new(0));
    ctx.test_seams.set_write_fault_hook(Some(Arc::new({
        let real = real.clone();
        let arrivals = arrivals.clone();
        move |path| {
            // The second write records the absent-file intent, just before publish.
            if path == journal_path && journal_writes.fetch_add(1, Ordering::SeqCst) == 1 {
                assert!(!real.exists());
                put(&real, "Cloud copy\n");
                arrivals.fetch_add(1, Ordering::SeqCst);
            }
            false
        }
    })));
    swap_in(&ctx, "instance-a", &def, &store, &h.running_from).unwrap();
    ctx.test_seams.clear_write_fault_hook();
    assert_eq!(arrivals.load(Ordering::SeqCst), 1);
    assert_eq!(read(&real), "Instance copy\n");
    let journal = journal_value(&ctx);
    let file = &journal["files"][0];
    assert_eq!(file["existed"], true);
    assert_eq!(file["created"], false);
    assert_eq!(
        read(Path::new(file["backup_path"].as_str().unwrap())),
        "Cloud copy\n"
    );
    record_process(&ctx, &def.id, &store, dead_process()).unwrap();
    restore(&ctx, &def, &store).unwrap();
    assert_eq!(read(&real), "Cloud copy\n");
}

fn journal_path(ctx: &CoreContext) -> PathBuf {
    ctx.paths.user_files_journal_path("skyrim-se", "steam")
}

fn journal_value(ctx: &CoreContext) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(journal_path(ctx)).expect("the journal"))
        .expect("JSON")
}

fn write_journal_value(ctx: &CoreContext, value: &serde_json::Value) {
    std::fs::write(journal_path(ctx), serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// A process that stays alive for the test: a writer that is not this process.
struct Sleeper(std::process::Child);

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_sleeper() -> Sleeper {
    Sleeper(if cfg!(windows) {
        std::process::Command::new("cmd.exe")
            .args(["/c", "ping", "-n", "120", "127.0.0.1>nul"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("a sleeper process")
    } else {
        std::process::Command::new("sleep")
            .arg("120")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("a sleeper process")
    })
}

/// G1: the desktop that swapped the files in stays open for hours. A restore from another
/// process (here, this one) that dies after writing `restoring` must leave a record of itself,
/// not of the live desktop, so the next recovery proceeds instead of needing a hand.
#[test]
fn a_restore_that_dies_part_way_is_recovered_while_the_swapping_desktop_lives() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);
    let sleeper = spawn_sleeper();
    let desktop = process_identity::capture(sleeper.0.id()).expect("the sleeper's identity");
    let mut value = journal_value(&ctx);
    value["writer"] = serde_json::to_value(&desktop).unwrap();
    write_journal_value(&ctx, &value);

    // The restore writes `restoring`, puts the file back, and dies before recording that.
    let path = journal_path(&ctx);
    let writes = Arc::new(AtomicUsize::new(0));
    {
        let writes = writes.clone();
        let path = path.clone();
        ctx.test_seams
            .set_write_fault_hook(Some(Arc::new(move |p: &Path| {
                p == path && writes.fetch_add(1, Ordering::SeqCst) >= 1
            })));
    }
    let died = restore(&ctx, &def, &StoreId::steam());
    ctx.test_seams.clear_write_fault_hook();
    assert!(died.is_err(), "the restore stopped part-way: {died:?}");
    assert_eq!(journal_value(&ctx)["state"], "restoring");

    let (actions, warnings) = recover_finished_sessions(&ctx);
    drop(sleeper);

    assert!(
        actions
            .iter()
            .any(|a| a.contains("Put back the user files")),
        "the next recovery proceeds: {actions:?} {warnings:?}"
    );
    assert_eq!(read(&h.plugins()), "Player original\n");
    assert!(!path.exists());
}

/// G2: a journal whose payload names another store than the journal it is in is refused before
/// anything is touched: the store, backups and journal path come from the request, never the payload.
#[test]
fn a_journal_whose_payload_names_another_store_is_refused_and_nothing_is_touched() {
    let h = TestHarness::new();
    let def = all_stores_definition();
    // No Plugins.txt before the session: Agora creates it from the instance's copy.
    put(
        &h.instance_dir("instance-a").join("user/Plugins.txt"),
        "Instance copy\n",
    );
    swap_in(
        &h.ctx,
        "instance-a",
        &def,
        &StoreId::steam(),
        &h.running_from,
    )
    .unwrap();
    record_process(&h.ctx, &def.id, &StoreId::steam(), dead_process()).unwrap();
    let mut value = journal_value(&h.ctx);
    value["store"] = "gog".into();
    write_journal_value(&h.ctx, &value);
    let before = std::fs::read(journal_path(&h.ctx)).unwrap();

    let refused = restore(&h.ctx, &def, &StoreId::steam());

    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(read(&h.plugins()), "Instance copy\n", "the real file stays");
    assert_eq!(
        std::fs::read(journal_path(&h.ctx)).unwrap(),
        before,
        "the journal is untouched"
    );
    assert!(
        !h.ctx.paths.user_files_dir("skyrim-se", "gog").exists(),
        "nothing was written for the store the payload names"
    );
}

/// G2: the lock the caller holds must be the requested game and store's.
#[test]
fn a_restore_under_another_stores_lock_is_refused() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);
    let gog = ctx
        .lock_manager
        .acquire(
            LockResource::GameUserFiles(def.id.clone(), StoreId::gog()),
            "test",
        )
        .unwrap();

    let refused = restore_locked(&ctx, &gog, &def, &StoreId::steam());

    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(read(&h.plugins()), "Instance copy\n", "nothing restored");
    assert!(journal_path(&ctx).exists());
}

/// G3: the forced restore reads a journal from before the envelope only when it has no envelope
/// field at all; one that lost only `format` is not a legacy journal.
#[test]
fn a_forced_restore_refuses_a_journal_with_envelope_fields_but_no_format() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);
    let mut value = journal_value(&ctx);
    value.as_object_mut().unwrap().remove("format");
    write_journal_value(&ctx, &value);

    let refused = restore_forced(&ctx, &def, &StoreId::steam());

    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(read(&h.plugins()), "Instance copy\n", "nothing restored");
    assert!(journal_path(&ctx).exists(), "the journal is kept");
}

/// G4: the ordinary restore respects the spawning window startup and catch-up respect; the forced
/// restore stays the explicit override.
#[test]
fn an_ordinary_restore_refuses_a_session_in_its_spawning_window() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);
    // A tool run that died between its spawning mark and recording the tool.
    let mut value = journal_value(&ctx);
    value["processes"] = serde_json::json!([]);
    value["starting_launcher"] = serde_json::to_value(dead_process()).unwrap();
    value["spawning"] = true.into();
    write_journal_value(&ctx, &value);

    let refused = restore(&ctx, &def, &StoreId::steam()).expect_err("a tool may be running");

    assert!(refused.to_string().contains("--force"), "{refused}");
    assert_eq!(read(&h.plugins()), "Instance copy\n", "nothing restored");
    restore_forced(&ctx, &def, &StoreId::steam()).expect("the explicit override");
    assert_eq!(read(&h.plugins()), "Player original\n");
}

/// G4: catch-up checked one session before it took the lock; under the lock it restores only that
/// session, never whatever journal is there by then. The seam fires between the check and the
/// lock, where another restore finished that session and another instance's started.
#[test]
fn catch_up_restores_only_the_session_it_checked() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);
    let fired = Arc::new(AtomicUsize::new(0));
    {
        let ctx = ctx.clone();
        let fired = Arc::clone(&fired);
        h.ctx
            .test_seams
            .set_user_files_recovery_checked(Some(Arc::new(move || {
                fired.fetch_add(1, Ordering::SeqCst);
                let mut value = journal_value(&ctx);
                value["instance_id"] = "instance-b".into();
                value["operation_id"] = "another-operation".into();
                write_journal_value(&ctx, &value);
            })));
    }

    let found = restore_finished_for_instance(&ctx, "instance-a");

    assert_eq!(fired.load(Ordering::SeqCst), 1, "the seam fired: {found:?}");
    assert!(
        journal_path(&ctx).exists(),
        "instance-b's session is left: {found:?}"
    );
    assert_eq!(
        read(&h.plugins()),
        "Instance copy
",
        "nothing restored"
    );
}

/// R2: what a catch-up's restore kept aside rather than deleted reaches Crash Doctor's report.
#[test]
fn crash_catch_up_carries_what_the_restore_kept() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);
    let backups = ctx.paths.user_files_backup_dir("skyrim-se", "steam");
    std::fs::write(backups.join("player-notes.txt"), "mine").unwrap();

    let host = agora_plugin_host::QuickJsHost::new();
    let report = agora_core::crash_live::catch_up(
        &ctx,
        "instance-a",
        agora_core::crash_live::LivePacks {
            packs: &[],
            built_in: &[],
            host: &host,
            instances: None,
        },
    );

    let user = report.user_files.expect("the finished session is restored");
    assert!(user.error.is_none(), "{user:?}");
    assert!(
        user.kept
            .iter()
            .any(|line| line.contains(&backups.display().to_string())),
        "the kept folder is reported: {user:?}"
    );
    assert_eq!(read(&backups.join("player-notes.txt")), "mine");
}

/// G5: every backup the restore needs is proven before the first file is put back.
#[test]
fn a_bad_second_backup_stops_the_restore_before_the_first_file_is_put_back() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    put(&h.plugins(), "orig-plugins\n");
    put(&h.ini(), "orig-ini\n");
    let inst = h.instance_dir("instance-a");
    put(&inst.join("user/Plugins.txt"), "inst-plugins\n");
    put(&inst.join("user/Skyrim.ini"), "inst-ini\n");
    swap_in(
        &h.ctx,
        "instance-a",
        &def,
        &StoreId::steam(),
        &h.running_from,
    )
    .unwrap();
    std::fs::write(h.plugins(), "session-plugins\n").unwrap();
    std::fs::write(h.ini(), "session-ini\n").unwrap();
    finish_starting(&h.ctx, &def.id, &StoreId::steam()).unwrap();
    let backups = h.ctx.paths.user_files_backup_dir("skyrim-se", "steam");
    std::fs::write(backups.join("1"), "garbage").unwrap();

    let refused = restore(&h.ctx, &def, &StoreId::steam());

    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(
        read(&h.plugins()),
        "session-plugins\n",
        "the first file was not put back"
    );
    assert_eq!(read(&h.ini()), "session-ini\n");
    assert_eq!(read(&backups.join("0")), "orig-plugins\n");
    assert!(journal_path(&h.ctx).exists());
}

/// G6: a file the journal records as absent, at a stop before Agora's write was recorded, is not
/// proven Agora's even when its bytes are what Agora meant to write: the player or the game may
/// have made it. It is kept, and the restore says so.
#[test]
fn a_file_with_agoras_bytes_that_agora_never_recorded_writing_is_kept() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    put(
        &h.instance_dir("instance-a").join("user/Plugins.txt"),
        "Instance copy\n",
    );
    swap_in(
        &h.ctx,
        "instance-a",
        &def,
        &StoreId::steam(),
        &h.running_from,
    )
    .unwrap();
    record_process(&h.ctx, &def.id, &StoreId::steam(), dead_process()).unwrap();
    // The record a stop leaves after journaling the absent file and before Agora's write; the
    // player then made the same bytes there.
    let mut value = journal_value(&h.ctx);
    value["files"][0]["state"] = "backing_up".into();
    value["files"][0]["swapped"] = false.into();
    write_journal_value(&h.ctx, &value);

    let report = restore(&h.ctx, &def, &StoreId::steam()).expect("the restore finishes");

    assert_eq!(read(&h.plugins()), "Instance copy\n", "the file is kept");
    let report = serde_json::to_value(&report).unwrap();
    assert!(
        report["kept"]
            .as_array()
            .is_some_and(|kept| kept.iter().any(|line| line
                .as_str()
                .is_some_and(|line| line.contains("Plugins.txt")))),
        "the restore says it kept the file: {report:#}"
    );
}

/// G7: cleanup removes the backups the journal lists, nothing else in the folder.
#[test]
fn cleanup_keeps_a_file_in_the_backup_folder_the_journal_does_not_list() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);
    let backups = ctx.paths.user_files_backup_dir("skyrim-se", "steam");
    std::fs::write(backups.join("player-notes.txt"), "mine").unwrap();

    restore(&ctx, &def, &StoreId::steam()).unwrap();

    assert_eq!(read(&h.plugins()), "Player original\n");
    assert_eq!(read(&backups.join("player-notes.txt")), "mine");
    assert!(!backups.join("0").exists(), "the listed backup went");
    assert!(!journal_path(&ctx).exists());
}

/// Keep a file from being deleted while it stays readable: an open handle that does not share
/// delete (Windows), or a read-only folder (Unix). Dropping it gives it back.
struct Undeletable {
    #[cfg(windows)]
    _handle: std::fs::File,
    #[cfg(not(windows))]
    folder: PathBuf,
}

#[cfg(not(windows))]
impl Drop for Undeletable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.folder, std::fs::Permissions::from_mode(0o755));
    }
}

fn undeletable(path: &Path) -> Undeletable {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        Undeletable {
            _handle: std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(path)
                .unwrap(),
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let folder = path.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        Undeletable { folder }
    }
}

/// G7: a backup that cannot be removed keeps the journal, and the restore says so; the next
/// restore finishes the cleanup.
#[test]
fn a_backup_that_cannot_be_removed_keeps_the_journal() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);
    let backups = ctx.paths.user_files_backup_dir("skyrim-se", "steam");
    let held = undeletable(&backups.join("0"));

    let first = restore(&ctx, &def, &StoreId::steam());
    let journal_kept = journal_path(&ctx).exists();
    drop(held);

    assert_eq!(read(&h.plugins()), "Player original\n", "the file is back");
    assert!(
        journal_kept,
        "the journal is kept while a backup remains: {first:?}"
    );
    let said = match &first {
        Ok(report) => serde_json::to_value(report).unwrap()["kept"].to_string(),
        Err(error) => error.to_string(),
    };
    assert!(said.contains("journal"), "the restore says so: {said}");

    restore(&ctx, &def, &StoreId::steam()).expect("the next restore finishes the cleanup");
    assert!(!journal_path(&ctx).exists());
    assert!(!backups.join("0").exists());
}

/// G8: catch-up finds this instance's finished session whatever order the folders come in; a
/// journal it cannot read elsewhere is reported only when no match restores.
#[test]
fn catch_up_restores_this_instances_session_past_an_unreadable_one() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);
    for folder in ["aaa-game_steam", "zzz-game_steam"] {
        put(
            &ctx.paths
                .user_files_root()
                .join(folder)
                .join("journal.json"),
            "{ half a journal",
        );
    }

    let found =
        restore_finished_for_instance(&ctx, "instance-a").expect("the finished session is found");

    assert!(found.error.is_none(), "{found:?}");
    assert!(found.restored >= 1, "{found:?}");
    assert_eq!(read(&h.plugins()), "Player original\n");
}

/// G9: a session folder startup cannot examine is a warning, never "no sessions".
#[test]
fn startup_warns_about_a_session_folder_it_cannot_examine() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    let root = ctx.paths.user_files_root();
    std::fs::create_dir_all(&root).unwrap();
    let gone = h.user_data_dir.path().join("gone");
    std::fs::create_dir_all(&gone).unwrap();
    let folder = root.join("fallout4_steam");
    #[cfg(windows)]
    junction::create(&gone, &folder).expect("a junction (no administrator needed)");
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(&gone, &folder).expect("a symlink");
    std::fs::remove_dir_all(&gone).unwrap();
    assert!(
        std::fs::symlink_metadata(&folder).is_ok(),
        "the dangling link is there"
    );

    let (actions, warnings) = recover_finished_sessions(&ctx);

    assert!(actions.is_empty(), "{actions:?}");
    assert!(
        warnings.iter().any(|w| w.contains("fallout4_steam")),
        "the folder is named: {warnings:?}"
    );
}

/// S7: `--force` waives uncertainty (`spawning`), never positive evidence of a live process in
/// either the user-files journal or the sibling tool-swap journal of the same game and store.
#[test]
fn a_forced_restore_refuses_when_the_sibling_swap_journal_proves_a_live_tool() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);
    // Simulate record_process_locked failing on the user-files journal while spawning stays true.
    let mut value = journal_value(&ctx);
    value["processes"] = serde_json::json!([]);
    value["starting_launcher"] = serde_json::Value::Null;
    value["spawning"] = true.into();
    write_journal_value(&ctx, &value);

    // Spawn a process that blocks on stdin (no network needed) so it stays alive in any sandbox.
    let sleeper = Sleeper(if cfg!(windows) {
        std::process::Command::new("cmd.exe")
            .args(["/c", "more"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("a sleeper process")
    } else {
        std::process::Command::new("sleep")
            .arg("120")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("a sleeper process")
    });
    let tool_identity = process_identity::capture(sleeper.0.id()).expect("sleeper identity");
    assert_eq!(
        process_identity::check(&tool_identity),
        process_identity::ProcessCheck::Alive,
        "test setup: sleeper must be alive before calling restore_forced"
    );
    let install_dir = h._data_dir.path().join("install");
    std::fs::create_dir_all(install_dir.join("Data")).unwrap();
    let swap_dir = h._data_dir.path().join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    let swap_journal = agora_core::game_tool_swap::SwapJournal {
        envelope: agora_core::recovery::Envelope::new(
            &LockResource::GameUserFiles(def.id.clone(), StoreId::steam()),
            agora_core::game_tool_swap::SwapState::Running,
            Vec::new(),
        )
        .unwrap(),
        game: def.id.as_str().to_string(),
        store: "steam".to_string(),
        instance_id: "instance-a".to_string(),
        tool: "nemesis".to_string(),
        run: "run-1".to_string(),
        started_unix_ms: 0,
        install_dir: install_dir.clone(),
        real_data: install_dir.join("Data"),
        aside: install_dir.join("Data.agora-aside-run-1"),
        copy_kind: agora_core::game_tool_copy::CopyKind::Kept,
        copy_dir: swap_dir.join("Data"),
        swap_dir,
        processes: vec![tool_identity],
        process_groups: Vec::new(),
        real_identity: None,
        copy_identity: None,
    };
    let swap_path = agora_core::game_tool_swap::journal_path(&ctx, def.id.as_str(), "steam");
    std::fs::create_dir_all(swap_path.parent().unwrap()).unwrap();
    std::fs::write(
        &swap_path,
        serde_json::to_vec_pretty(&swap_journal).unwrap(),
    )
    .unwrap();

    let refused = restore_forced(&ctx, &def, &StoreId::steam());
    drop(sleeper);

    assert!(
        matches!(
            refused,
            Err(agora_core::game_user_files::UserFilesError::CannotRestoreRunning { .. })
        ),
        "forced restore must refuse when the sibling swap journal proves a live tool: {refused:?}"
    );
    assert_eq!(
        read(&h.plugins()),
        "Instance copy\n",
        "the swapped file stays"
    );
    assert!(journal_path(&ctx).exists(), "the user-files journal stays");
}

/// Fail-open catch-up scan: an unreadable user-files root or an unexaminable session entry must be
/// reported as an error rather than returning `None` ("nothing to do").
#[test]
fn catch_up_reports_an_unreadable_user_files_root_and_unreadable_entry() {
    let h = TestHarness::new();
    let root = h.ctx.paths.user_files_root();
    std::fs::create_dir_all(root.parent().unwrap()).unwrap();
    std::fs::write(&root, b"not a directory").unwrap();

    let found = restore_finished_for_instance(&h.ctx, "instance-a")
        .expect("an unreadable user-files root must not return None");
    assert!(
        found.error.is_some(),
        "an unreadable user-files root must report an error: {found:?}"
    );

    std::fs::remove_file(&root).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    // An unreadable journal.json inside a session folder (a directory where a file should be).
    let broken_session = root.join("fallout4_steam");
    std::fs::create_dir_all(broken_session.join("journal.json")).unwrap();

    let found_unreadable = restore_finished_for_instance(&h.ctx, "instance-a")
        .expect("an unreadable session journal must not return None");
    assert!(
        found_unreadable.error.is_some(),
        "an unreadable session journal must report an error: {found_unreadable:?}"
    );
    std::fs::remove_dir_all(&broken_session).unwrap();

    // Also test a dangling link at the session folder when link creation is permitted.
    let gone = h.user_data_dir.path().join("gone");
    std::fs::create_dir_all(&gone).unwrap();
    let folder = root.join("fallout4_steam");
    #[cfg(windows)]
    let linked = junction::create(&gone, &folder).is_ok();
    #[cfg(not(windows))]
    let linked = std::os::unix::fs::symlink(&gone, &folder).is_ok();
    std::fs::remove_dir_all(&gone).unwrap();
    if linked {
        let found_entry = restore_finished_for_instance(&h.ctx, "instance-a")
            .expect("a dangling session folder link must not return None");
        assert!(
            found_entry.error.is_some(),
            "a dangling session folder link must report an error: {found_entry:?}"
        );
    }
}

/// Follow-up 3: when `job_members` returns `Err` for a recorded process's job, ordinary
/// `restore` must treat it as uncertain ("may still be running") and refuse, while
/// `restore_forced` overrides that uncertainty because `Err` is not positive evidence.
#[test]
fn restore_refuses_when_job_members_fails_and_force_overrides_it() {
    struct UnreadableJobView;

    impl process_identity::ProcessView for UnreadableJobView {
        fn lookup(&self, _pid: u32) -> process_identity::Lookup {
            process_identity::Lookup::Absent
        }

        fn running_from(&self, _folder: &Path) -> agora_core::game_launch::RunningFrom {
            agora_core::game_launch::RunningFrom::default()
        }

        fn job_members(&self, _job: &str) -> Result<usize, String> {
            Err("the job object could not be opened".into())
        }
    }

    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);

    let mut value = journal_value(&ctx);
    value["processes"] = serde_json::json!([ProcessIdentity {
        pid: u32::MAX,
        start_time: 1,
        expected_exe: None,
        job: Some(r"Local\agora-session-unreadable".into()),
    }]);
    value["starting_launcher"] = serde_json::Value::Null;
    value["spawning"] = false.into();
    write_journal_value(&ctx, &value);

    ctx.test_seams
        .set_process_view(Some(Arc::new(UnreadableJobView)));

    let refused = restore(&ctx, &def, &StoreId::steam());
    assert!(
        matches!(
            refused,
            Err(agora_core::game_user_files::UserFilesError::CannotRestoreRunning { .. })
        ),
        "ordinary restore must refuse when job_members fails: {refused:?}"
    );
    assert!(
        ctx.test_seams.process_view_hits() >= 1,
        "ProcessView seam must have been consulted"
    );

    let restored = restore_forced(&ctx, &def, &StoreId::steam())
        .expect("forced restore must override an unreadable job query");
    assert_eq!(restored.files.len(), 1);
    assert_eq!(read(&h.plugins()), "Player original\n");
    ctx.test_seams.set_process_view(None);
}

/// S3a (no instance copy): an originally absent file with no instance copy is never marked
/// created/swapped, so a player-created file at that path is neither saved to the instance nor
/// deleted on restore.
#[test]
fn s3_absent_file_without_instance_copy_is_not_deleted_on_restore() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    assert!(!h.plugins().exists());

    swap_in(&ctx, "instance-a", &def, &StoreId::steam(), &h.running_from).unwrap();
    record_process(&ctx, &def.id, &StoreId::steam(), dead_process()).unwrap();

    // Player (or another program) creates Plugins.txt when Agora wrote nothing there.
    put(&h.plugins(), "Player created after swap\n");

    let report = restore(&ctx, &def, &StoreId::steam()).expect("restore completes");
    assert_eq!(
        read(&h.plugins()),
        "Player created after swap\n",
        "restore must not delete a file Agora never created"
    );
    assert!(
        !h.instance_dir("instance-a")
            .join("user/Plugins.txt")
            .exists(),
        "restore must not copy an uncreated player file into the instance"
    );
    let _ = report;
}

/// S3a rule 1 (ordinary restore, `created == true`): if the game saved atomically (temp file +
/// rename, or remove + write), changing the created file's identity and bytes, ordinary restore
/// still copies the new bytes back into the instance, removes the real file, and retires the journal.
#[test]
fn s3_ordinary_restore_saves_and_removes_atomically_replaced_created_file() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    let inst_plugins = h.instance_dir("instance-a").join("user/Plugins.txt");
    put(&inst_plugins, "Instance copy\n");

    swap_in(&ctx, "instance-a", &def, &StoreId::steam(), &h.running_from).unwrap();
    record_process(&ctx, &def.id, &StoreId::steam(), dead_process()).unwrap();

    // Game saves atomically by writing a temp file and renaming it over Plugins.txt, giving it
    // both new bytes and a new file identity.
    let temp = h.plugins().with_file_name("Plugins.tmp");
    put(&temp, "Game atomic save\n");
    std::fs::rename(&temp, h.plugins()).unwrap();

    restore(&ctx, &def, &StoreId::steam()).expect("ordinary restore completes");

    assert_eq!(
        read(&inst_plugins),
        "Game atomic save\n",
        "ordinary restore must save the game's atomic replacement back to the instance copy"
    );
    assert!(
        !h.plugins().exists(),
        "ordinary restore must remove the created real file after saving its bytes"
    );
    let journal_path = ctx.paths.user_files_journal_path(def.id.as_str(), "steam");
    assert!(
        !journal_path.exists(),
        "ordinary restore must retire the journal"
    );
}

/// S3a rule 2 (strict/startup restore, `created == true`): even when the bytes at the real path
/// equal what Agora wrote, if the file's identity no longer matches the file Agora created,
/// strict/startup restore refuses with "changed since the swap", keeping the journal and leaving
/// both the real file and the instance copy untouched.
#[test]
fn s3_strict_restore_refuses_created_file_with_same_bytes_but_new_identity() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    let inst_plugins = h.instance_dir("instance-a").join("user/Plugins.txt");
    put(&inst_plugins, "Instance copy\n");

    swap_in(&ctx, "instance-a", &def, &StoreId::steam(), &h.running_from).unwrap();
    record_process(&ctx, &def.id, &StoreId::steam(), dead_process()).unwrap();

    // Remove the file Agora created and create a distinct file (new identity) holding the exact
    // same bytes Agora wrote.
    std::fs::remove_file(h.plugins()).unwrap();
    let hold = h.plugins().with_file_name("hold-slot.txt");
    put(&hold, "hold-slot");
    let fresh = h.plugins().with_file_name("fresh.txt");
    put(&fresh, "Instance copy\n");
    std::fs::rename(&fresh, h.plugins()).unwrap();
    let _ = std::fs::remove_file(&hold);

    let err = agora_core::game_user_files::restore_for_recovery(&ctx, &def, &StoreId::steam())
        .expect_err("strict restore must refuse when created file identity changed")
        .to_string();

    assert!(
        err.contains("changed since the swap"),
        "expected needs-a-hand 'changed since the swap' refusal, got: {err}"
    );
    assert_eq!(read(&h.plugins()), "Instance copy\n");
    assert_eq!(read(&inst_plugins), "Instance copy\n");
    let journal_path = ctx.paths.user_files_journal_path(def.id.as_str(), "steam");
    assert!(
        journal_path.exists(),
        "strict refusal must keep the journal"
    );
}

/// S3b: cleanup removes only the backup files the journal records as created, never by index name
/// (including `<index>` when `!existed` and `<index>.tmp` left by someone else).
#[test]
fn s3_cleanup_removes_only_recorded_backups_never_by_index_name() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    put(&h.plugins(), "Player original\n");
    let inst_plugins = h.instance_dir("instance-a").join("user/Plugins.txt");
    put(&inst_plugins, "Instance plugins\n");
    let inst_ini = h.instance_dir("instance-a").join("user/Skyrim.ini");
    put(&inst_ini, "Instance ini\n");
    // Note: Skyrim.ini (index 1) does NOT exist originally, so no backup "1" is created.

    swap_in(&ctx, "instance-a", &def, &StoreId::steam(), &h.running_from).unwrap();
    record_process(&ctx, &def.id, &StoreId::steam(), dead_process()).unwrap();

    let backups = ctx.paths.user_files_backup_dir("skyrim-se", "steam");
    // Unrelated files matching index names that this journal never created as backups.
    put(&backups.join("0.tmp"), "player temp 0");
    put(&backups.join("1"), "player file 1");
    put(&backups.join("1.tmp"), "player temp 1");

    let report = restore(&ctx, &def, &StoreId::steam()).expect("restore completes");

    assert!(!backups.join("0").exists(), "the recorded backup 0 goes");
    assert_eq!(
        read(&backups.join("0.tmp")),
        "player temp 0",
        "unrecorded 0.tmp must not be removed by index name"
    );
    assert_eq!(
        read(&backups.join("1")),
        "player file 1",
        "unrecorded backup 1 must not be removed by index name"
    );
    assert_eq!(
        read(&backups.join("1.tmp")),
        "player temp 1",
        "unrecorded 1.tmp must not be removed by index name"
    );
    assert!(
        report
            .kept
            .iter()
            .any(|line| line.contains(&backups.display().to_string())),
        "unremoved files in backup dir must be reported: {:?}",
        report.kept
    );
    assert!(!journal_path(&ctx).exists());
}

/// S5: user-files recovery, `--force`, `clear-launch`, and `agora doctor` all share one run-check
/// verdict: a live Unix process group or live descendant of an exited leader refuses even `--force`
/// and reports `Busy`, while an unqueriable group or unreadable process table needs a hand (and
/// `--force` overrides that uncertainty).
#[test]
fn s5_user_files_recovery_and_doctor_agree_on_group_descendant_and_unreadable_table() {
    struct MockView {
        table: Result<Vec<process_identity::ProcessTableEntry>, String>,
        group_result: Result<bool, String>,
    }

    impl process_identity::ProcessView for MockView {
        fn lookup(&self, _pid: u32) -> process_identity::Lookup {
            process_identity::Lookup::Absent
        }
        fn job_members(&self, _job: &str) -> Result<usize, String> {
            Ok(0)
        }
        fn running_from(&self, _dir: &Path) -> agora_core::game_launch::RunningFrom {
            agora_core::game_launch::RunningFrom::default()
        }
        fn group_members(&self, _group: u32) -> Result<bool, String> {
            self.group_result.clone()
        }
        fn list_processes(&self) -> Result<Vec<process_identity::ProcessTableEntry>, String> {
            self.table.clone()
        }
    }

    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let ctx = h.ctx.clone().with_games(skyrim_registry(&def));
    swap_one_file(&h, &def, "instance-a", &ctx);

    let mut value = journal_value(&ctx);
    value["processes"] = serde_json::json!([ProcessIdentity {
        pid: 41000,
        start_time: 100,
        expected_exe: Some("tool.exe".into()),
        job: None,
    }]);
    value["process_groups"] = serde_json::json!([41000u32]);
    value["starting_launcher"] = serde_json::Value::Null;
    value["spawning"] = false.into();
    write_journal_value(&ctx, &value);

    // 1. Live member in recorded process group -> ordinary restore, --force, and doctor all see it live.
    let live_group = Arc::new(MockView {
        table: Ok(Vec::new()),
        group_result: Ok(true),
    });
    ctx.test_seams.set_process_view(Some(live_group.clone()));
    assert!(matches!(
        restore(&ctx, &def, &StoreId::steam()),
        Err(agora_core::game_user_files::UserFilesError::CannotRestoreRunning { .. })
    ));
    assert!(matches!(
        restore_forced(&ctx, &def, &StoreId::steam()),
        Err(agora_core::game_user_files::UserFilesError::CannotRestoreRunning { .. })
    ));
    let doctor = agora_core::recovery_report::report_with(&ctx.paths, &*live_group);
    let entry = doctor
        .entries
        .iter()
        .find(|e| e.kind == agora_core::recovery_report::JournalKind::UserFiles)
        .unwrap();
    assert_eq!(
        entry.outcome,
        agora_core::recovery_report::RecoveryOutcome::Busy
    );

    // 2. Group empty, but a descendant of exited pid 41000 is alive -> --force still refuses, doctor Busy.
    value["process_groups"] = serde_json::json!([]);
    write_journal_value(&ctx, &value);
    let live_descendant = Arc::new(MockView {
        table: Ok(vec![process_identity::ProcessTableEntry {
            pid: 41001,
            parent_pid: Some(41000),
            start_time: 105,
            exe: Some("/outside/helper".into()),
            exited: false,
        }]),
        group_result: Ok(false),
    });
    ctx.test_seams
        .set_process_view(Some(live_descendant.clone()));
    assert!(matches!(
        restore(&ctx, &def, &StoreId::steam()),
        Err(agora_core::game_user_files::UserFilesError::CannotRestoreRunning { .. })
    ));
    assert!(matches!(
        restore_forced(&ctx, &def, &StoreId::steam()),
        Err(agora_core::game_user_files::UserFilesError::CannotRestoreRunning { .. })
    ));
    let doctor = agora_core::recovery_report::report_with(&ctx.paths, &*live_descendant);
    let entry = doctor
        .entries
        .iter()
        .find(|e| e.kind == agora_core::recovery_report::JournalKind::UserFiles)
        .unwrap();
    assert_eq!(
        entry.outcome,
        agora_core::recovery_report::RecoveryOutcome::Busy
    );

    // 3. Process table unreadable -> doctor says NeedsHand, ordinary restore refuses, `--force` overrides.
    let unreadable_table = Arc::new(MockView {
        table: Err("process table denied".into()),
        group_result: Ok(false),
    });
    ctx.test_seams
        .set_process_view(Some(unreadable_table.clone()));
    let doctor = agora_core::recovery_report::report_with(&ctx.paths, &*unreadable_table);
    let entry = doctor
        .entries
        .iter()
        .find(|e| e.kind == agora_core::recovery_report::JournalKind::UserFiles)
        .unwrap();
    assert_eq!(
        entry.outcome,
        agora_core::recovery_report::RecoveryOutcome::NeedsHand
    );
    assert!(restore(&ctx, &def, &StoreId::steam()).is_err());
    let restored = restore_forced(&ctx, &def, &StoreId::steam())
        .expect("--force overrides an unreadable process table");
    assert_eq!(restored.files.len(), 1);
    assert_eq!(read(&h.plugins()), "Player original\n");
    ctx.test_seams.set_process_view(None);
}
