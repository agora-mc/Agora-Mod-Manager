//! One answer to "is this instance's game running", shared by save restore, loadout apply,
//! redeploy and a second view/wrap. A Linux view session and a game with no journaled files leave
//! only a session-ledger row; an unreadable store is "could not tell", never "not running".

use std::sync::{Arc, Mutex, MutexGuard};

use agora_core::ctx::CoreContext;
use agora_core::game_instance::{GameInstanceManifest, SavesChoice};
use agora_core::game_registry::{GameRegistry, PackageSource};
use agora_core::loadout::game::{self, GameLoadout, GameLoadoutIni};
use agora_core::save_backup;
use agora_core::session_ledger::{self, LaunchManifest, Owner};
use agora_game_api::{
    BaseReference, GameDefinition, GameId, GamePackage, GamePath, InstallId, PackageDefinition,
    RuntimeIdentity, StoreId,
};
use tempfile::TempDir;

mod common;

use common::skyrim_definition as skyrim;

static TEST_LOCK: Mutex<()> = Mutex::new(());

struct Harness {
    _lock: MutexGuard<'static, ()>,
    _data: TempDir,
    user: TempDir,
    ctx: CoreContext,
}

impl Harness {
    fn new() -> Self {
        let lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let data = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        std::env::set_var("AGORA_TEST_USER_DATA_ROOT", user.path());
        let ctx =
            CoreContext::for_testing(data.path().join("app_data")).with_games(registry(&skyrim()));
        agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        Self {
            _lock: lock,
            _data: data,
            user,
            ctx,
        }
    }

    fn make_instance(&self, id: &str) {
        self.make_instance_of_game(id, &GameId::new("skyrim-se").unwrap());
    }

    /// One instance, of a named game: another game's saves live in their own folder, so a test can
    /// tell "same game" from "same folder".
    fn make_instance_of_game(&self, id: &str, game: &GameId) {
        let dir = self.ctx.paths.instance_dir(id).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        // The product this game is sold under, so the install id names a real store entry.
        let product = self
            .ctx
            .games
            .game(game)
            .and_then(|definition| definition.stores.first())
            .map(|store| store.product.clone())
            .unwrap_or_else(|| "489830".into());
        let runtime = RuntimeIdentity {
            game: game.clone(),
            store: StoreId::steam(),
            version: "1.6.1170.0".into(),
            build: None,
        };
        let mut manifest = GameInstanceManifest::new(
            game.clone(),
            id,
            id,
            Some(runtime),
            BaseReference::Unpinned {
                install: InstallId::new(format!("steam:{product}")).unwrap(),
                reason: "test".into(),
            },
        );
        manifest.saves = SavesChoice::Shared;
        let base_json = serde_json::to_string(&manifest.base).unwrap();
        std::fs::write(
            dir.join("instance_manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let conn =
            agora_core::db::local_state_connection(&self.ctx.paths.local_state_db()).unwrap();
        conn.execute(
            "INSERT INTO instances (instance_id, game, name, created_at, last_launched_at)
             VALUES (?1, ?2, ?3, datetime('now'), NULL)",
            rusqlite::params![id, game.as_str(), id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO game_instance_bases (instance_id, base_json) VALUES (?1, ?2)",
            rusqlite::params![id, base_json],
        )
        .unwrap();
    }

    fn shared_saves(&self) -> std::path::PathBuf {
        self.user
            .path()
            .join("documents")
            .join("My Games")
            .join("Skyrim Special Edition")
            .join("Saves")
    }

    /// Give the instance its own save folder, as `games instance saves` would.
    fn set_saves_choice(&self, id: &str, choice: SavesChoice) {
        let path = self
            .ctx
            .paths
            .instance_dir(id)
            .unwrap()
            .join("instance_manifest.json");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut manifest: GameInstanceManifest = serde_json::from_str(&text).unwrap();
        manifest.saves = choice;
        std::fs::write(&path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
    }

    /// Open a session the way a Linux view does: only the ledger row, no user-files journal. The
    /// owner is this live process, so the session has not ended.
    fn open_view_session(&self, instance_id: &str) {
        let conn =
            agora_core::db::local_state_connection(&self.ctx.paths.local_state_db()).unwrap();
        session_ledger::begin(
            &conn,
            instance_id,
            "2026-01-01T00:00:00Z",
            &LaunchManifest::default(),
            Owner::current(),
        )
        .unwrap();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        std::env::remove_var("AGORA_TEST_USER_DATA_ROOT");
    }
}

struct TestPackage(PackageDefinition);

impl GamePackage for TestPackage {
    fn definition(&self) -> &PackageDefinition {
        &self.0
    }
}

fn registry(def: &GameDefinition) -> Arc<GameRegistry> {
    registry_of(&[def.clone(), other_game()])
}

/// A second game, with its own save folder, so "a live session of another game" is a real case.
fn other_game() -> GameDefinition {
    let mut def = skyrim();
    def.id = GameId::new("other-game").unwrap();
    def.name = "Another Game".into();
    def.stores = vec![agora_game_api::StoreIdentifier {
        store: StoreId::steam(),
        product: "999111".into(),
        install_markers: Vec::new(),
    }];
    for rule in &mut def.save_location {
        rule.shared_dir = GamePath::UserData {
            location: agora_game_api::UserDataLocation::Documents,
            path: agora_game_api::RelPath::new("My Games/Another Game/Saves").unwrap(),
        };
        rule.relative_to = GamePath::UserData {
            location: agora_game_api::UserDataLocation::Documents,
            path: agora_game_api::RelPath::new("My Games/Another Game").unwrap(),
        };
    }
    def
}

fn registry_of(defs: &[GameDefinition]) -> Arc<GameRegistry> {
    let mut builder = GameRegistry::builder();
    for def in defs {
        let package = PackageDefinition {
            id: format!("test.{}", def.id),
            version: semver::Version::new(0, 1, 0),
            api_range: semver::VersionReq::parse(">=0.1, <0.2").unwrap(),
            parents: vec![],
            game_templates: Default::default(),
            behaviours: None,
            games: vec![def.clone()],
            frameworks: vec![],
            tools: vec![],
        };
        builder
            .add(
                PackageSource::Compiled {
                    crate_name: format!("test.{}", def.id),
                },
                Arc::new(TestPackage(package)),
            )
            .unwrap();
    }
    Arc::new(builder.build())
}

fn put(path: &std::path::Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// A loadout apply used to read only the user-files journal, so a session with no journaled files
/// (every game that declares none) looked idle and the apply rewrote the instance under a live
/// game. The ledger's open session with a live owner is that launch's record.
#[test]
fn a_loadout_apply_is_refused_by_an_open_session_with_no_journaled_files() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("live");
    put(
        &h.ctx
            .paths
            .instance_dir("live")
            .unwrap()
            .join("user/Skyrim.ini"),
        b"[General]\nValue=1\n",
    );
    let state = GameLoadout {
        inis: vec![GameLoadoutIni {
            file: "user/Skyrim.ini".into(),
            contents: Some(b"[General]\nValue=2\n".to_vec()),
        }],
        ..GameLoadout::default()
    };
    game::save_game_profile(&h.ctx, "live", "base", state).unwrap();
    h.open_view_session("live");

    let error = game::apply_game_profile_with_undo(&h.ctx, "live", &def, "base", false)
        .expect_err("an open session must refuse the apply");
    assert!(
        error.to_string().contains("running"),
        "the refusal says the game is running: {error}"
    );
}

/// A second `games wrap` for the same instance used to delete the live view's `view-work` and
/// rewrite the overlay's lower layer under its mount. The wrapper has not opened its own session
/// yet, so the first session's live owner is what refuses it.
#[test]
fn a_second_view_is_refused_by_the_first_ones_open_session() {
    let h = Harness::new();
    h.make_instance("live");
    h.open_view_session("live");
    agora_core::game_wrap::write_pending(
        &h.ctx,
        &agora_core::game_wrap::PendingLaunch {
            route: agora_core::game_wrap::PendingRoute::Steam,
            instance_id: "live".to_string(),
            game: "skyrim-se".to_string(),
            created_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64,
            plain: false,
            without_mods: false,
            alongside: false,
            skip_redirected: false,
        },
    )
    .unwrap();

    let host = agora_plugin_host::QuickJsHost::new();
    let packs: &[agora_core::crash_packs::LoadedCrashPack] = &[];
    let built_in: &[agora_game_api::crash::BuiltInPack] = &[];
    let live = agora_core::crash_live::LivePacks {
        packs,
        built_in,
        host: &host,
        instances: None,
    };
    let command = vec!["agora-no-such-program".to_string()];

    let error = agora_core::game_wrap::wrap(&h.ctx, &live, &command)
        .expect_err("a second view of a live instance must refuse");
    assert!(
        error.to_string().contains("running"),
        "the refusal says the game is running: {error}"
    );
}

#[test]
fn save_review_restore_refuses_another_live_instance_using_shared_saves() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("restoring");
    h.make_instance("playing");
    let save = h.shared_saves().join("Run.ess");
    put(&save, b"backed up");
    let backup = save_backup::backup(&h.ctx, "restoring", &def).unwrap();
    put(&save, b"current");
    h.open_view_session("playing");

    let error = save_backup::restore(&h.ctx, "restoring", &def, &backup.id).unwrap_err();
    assert!(error.to_string().contains("playing"), "{error}");
    assert_eq!(std::fs::read(save).unwrap(), b"current");
}

/// The protection is about one physical folder, and only one game's instances share it: another
/// game's live session is no reason to refuse.
#[test]
fn save_review_restore_ignores_a_live_session_of_another_game() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("restoring");
    h.make_instance_of_game("elsewhere", &GameId::new("other-game").unwrap());
    let save = h.shared_saves().join("Run.ess");
    put(&save, b"backed up");
    let backup = save_backup::backup(&h.ctx, "restoring", &def).unwrap();
    put(&save, b"current");
    h.open_view_session("elsewhere");

    let restored = save_backup::restore(&h.ctx, "restoring", &def, &backup.id)
        .expect("another game's session does not use this game's save folder");
    assert_eq!(restored.restored, 1);
    assert_eq!(std::fs::read(save).unwrap(), b"backed up");
}

/// ... and a session of another game whose folder cannot even be read is still not this game's
/// business: only one game's instances share one physical save folder.
#[test]
fn save_review_restore_ignores_an_unreadable_session_of_another_game() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("restoring");
    h.make_instance_of_game("elsewhere", &GameId::new("other-game").unwrap());
    let save = h.shared_saves().join("Run.ess");
    put(&save, b"backed up");
    let backup = save_backup::backup(&h.ctx, "restoring", &def).unwrap();
    put(&save, b"current");
    h.open_view_session("elsewhere");
    std::fs::remove_file(
        h.ctx
            .paths
            .instance_dir("elsewhere")
            .unwrap()
            .join("instance_manifest.json"),
    )
    .unwrap();

    let restored = save_backup::restore(&h.ctx, "restoring", &def, &backup.id)
        .expect("another game's unreadable folder cannot be this game's save folder");
    assert_eq!(restored.restored, 1);
    assert_eq!(std::fs::read(save).unwrap(), b"backed up");
}

/// Only the folder matters: a live session that saves somewhere else does not hold this folder.
#[test]
fn save_review_restore_is_allowed_when_the_live_session_saves_elsewhere() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("restoring");
    h.make_instance("playing");
    h.set_saves_choice("playing", SavesChoice::Own);
    let save = h.shared_saves().join("Run.ess");
    put(&save, b"backed up");
    let backup = save_backup::backup(&h.ctx, "restoring", &def).unwrap();
    put(&save, b"current");
    h.open_view_session("playing");

    let restored = save_backup::restore(&h.ctx, "restoring", &def, &backup.id)
        .expect("a session saving into its own folder does not hold the shared one");
    assert_eq!(restored.restored, 1);
    assert_eq!(std::fs::read(save).unwrap(), b"backed up");
}

/// A live session whose save folder cannot be resolved may be using this one: refuse, name it, and
/// say it could not tell.
#[test]
fn save_review_restore_refuses_when_the_live_sessions_folder_cannot_be_resolved() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("restoring");
    h.make_instance("playing");
    let save = h.shared_saves().join("Run.ess");
    put(&save, b"backed up");
    let backup = save_backup::backup(&h.ctx, "restoring", &def).unwrap();
    put(&save, b"current");
    h.open_view_session("playing");
    std::fs::remove_file(
        h.ctx
            .paths
            .instance_dir("playing")
            .unwrap()
            .join("instance_manifest.json"),
    )
    .unwrap();

    let error = save_backup::restore(&h.ctx, "restoring", &def, &backup.id).unwrap_err();
    assert!(error.to_string().contains("could not tell"), "{error}");
    assert!(error.to_string().contains("playing"), "{error}");
    assert_eq!(std::fs::read(save).unwrap(), b"current");
}

/// The protection has the override every other activity refusal has: the user can say yes.
#[test]
fn save_review_restore_while_another_instance_runs_is_allowed_when_the_user_says_so() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("restoring");
    h.make_instance("playing");
    let save = h.shared_saves().join("Run.ess");
    put(&save, b"backed up");
    let backup = save_backup::backup(&h.ctx, "restoring", &def).unwrap();
    put(&save, b"current");
    h.open_view_session("playing");

    let restored = save_backup::restore_while_running(&h.ctx, "restoring", &def, &backup.id, true)
        .expect("the user's explicit answer allows the restore");
    assert_eq!(restored.restored, 1);
    assert_eq!(std::fs::read(save).unwrap(), b"backed up");
}

#[test]
fn save_review_backup_refuses_another_live_instance_using_shared_saves() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("backing-up");
    h.make_instance("playing");
    let save = h.shared_saves().join("Run.ess");
    put(&save, b"shared save");
    h.open_view_session("playing");

    let error = save_backup::backup(&h.ctx, "backing-up", &def).unwrap_err();
    assert!(
        matches!(error, save_backup::SaveBackupError::SaveFolderInUse { .. }),
        "expected SaveFolderInUse, got {error:?}"
    );
    assert!(error.to_string().contains("playing"), "{error}");
    assert!(save_backup::list(&h.ctx, "backing-up").unwrap().is_empty());
}

#[test]
fn save_review_backup_while_another_instance_runs_is_allowed_when_the_user_says_so() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("backing-up");
    h.make_instance("playing");
    let save = h.shared_saves().join("Run.ess");
    put(&save, b"shared save");
    h.open_view_session("playing");

    let backup = save_backup::backup_while_running(&h.ctx, "backing-up", &def, true)
        .expect("the user's explicit answer allows the backup");
    assert_eq!(backup.file_count, 1);
}

/// A journal that cannot be read is not "no session". A save restore must refuse and say it could
/// not tell, leaving the current save in place.
#[test]
fn a_save_restore_refuses_when_the_session_store_cannot_be_read() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("live");
    put(
        &h.shared_saves().join("Run.ess"),
        b"the save at backup time",
    );
    let backup = save_backup::backup(&h.ctx, "live", &def).unwrap();
    put(
        &h.shared_saves().join("Run.ess"),
        b"the save the game holds",
    );

    let journal = h.ctx.paths.user_files_journal_path("skyrim-se", "steam");
    put(&journal, b"{ this is not a journal");

    let error = save_backup::restore(&h.ctx, "live", &def, &backup.id)
        .expect_err("an unreadable store must refuse the restore");
    assert!(
        error.to_string().contains("could not tell"),
        "the refusal says it could not tell: {error}"
    );
    assert_eq!(
        std::fs::read(h.shared_saves().join("Run.ess")).unwrap(),
        b"the save the game holds"
    );
}

/// A `SavesChoice` is not needed for the activity answer; the instance's own record and manifest
/// name the game and store. This pins the one core entry point the four callers share, including
/// the step from a launch that is only recorded as starting to one whose process is verified.
#[test]
fn the_activity_answer_is_idle_then_starting_then_running() {
    use agora_core::instance_runtime::{
        game_activity, publish_running, publish_starting, GameActivity,
    };

    let h = Harness::new();
    h.make_instance("demo");

    assert_eq!(game_activity(&h.ctx, "demo"), GameActivity::Idle);

    let generation = publish_starting(&h.ctx.paths, "demo").unwrap();
    assert_eq!(
        game_activity(&h.ctx, "demo"),
        GameActivity::Starting,
        "an unverified launch is not a game the player can close"
    );

    let identity = agora_core::process_identity::capture(std::process::id()).unwrap();
    publish_running(&h.ctx.paths, "demo", &generation, identity).unwrap();
    assert_eq!(game_activity(&h.ctx, "demo"), GameActivity::Running);
}

/// A journal the process cannot examine is not an absent journal: `exists()` is also false for an
/// access denial, and reading that as "no session" lets a mutation proceed under a live game.
#[cfg(unix)]
#[test]
fn an_unreadable_user_files_journal_is_could_not_tell_not_idle() {
    use std::os::unix::fs::PermissionsExt;

    let h = Harness::new();
    h.make_instance("live");
    let journal = h.ctx.paths.user_files_journal_path("skyrim-se", "steam");
    put(&journal, b"{\"instance_id\":\"live\"}");
    let folder = journal.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();

    let answer = agora_core::instance_runtime::game_activity(&h.ctx, "live");
    // Ask while the folder is still 0o000: after the restore every account can read it, so a late
    // check would always look readable and the test would skip instead of asserting anything.
    let unreadable = std::fs::read_dir(&folder).is_err();
    // Restore before asserting, so a failure does not leave an unremovable folder behind.
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    if !unreadable {
        println!(
            "skipping the unreadable-journal test: this account can read a 0o000 folder (root)"
        );
        return;
    }
    assert!(
        matches!(
            answer,
            agora_core::instance_runtime::GameActivity::CouldNotTell(_)
        ),
        "an unreadable journal must be can't-tell, not idle: {answer:?}"
    );
}

/// A journal replaced by a broken link is present and unreadable, not absent. Windows needs the
/// symlink privilege to make one, so the test says it skipped rather than passing silently.
#[test]
fn a_journal_replaced_by_a_broken_link_is_could_not_tell_not_idle() {
    let h = Harness::new();
    h.make_instance("live");
    let journal = h.ctx.paths.user_files_journal_path("skyrim-se", "steam");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    if let Err(error) = make_symlink(&h.user.path().join("nothing-is-here"), &journal) {
        println!(
            "skipping the broken-link journal test: this account cannot create links ({error})"
        );
        return;
    }

    let answer = agora_core::instance_runtime::game_activity(&h.ctx, "live");
    assert!(
        matches!(
            answer,
            agora_core::instance_runtime::GameActivity::CouldNotTell(_)
        ),
        "a broken link at the journal is can't-tell, not idle: {answer:?}"
    );
}

fn make_symlink(target: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link)
    }
}

/// Editing an INI under a live game is exactly what the one guard is for: the game rewrites the
/// file when it saves. `--while-running` is the explicit override.
#[test]
fn an_ini_edit_is_refused_by_a_live_session_unless_overridden() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("live");
    put(
        &h.ctx
            .paths
            .instance_dir("live")
            .unwrap()
            .join("user/Skyrim.ini"),
        b"[General]\nValue=1\n",
    );
    h.open_view_session("live");

    let refused = agora_core::game_ini::set_value_while_running(
        &h.ctx,
        "live",
        &def,
        "user/Skyrim.ini",
        "General",
        "Value",
        "2",
        false,
    )
    .expect_err("a live session must refuse the edit");
    assert!(refused.to_string().contains("running"), "{refused}");

    agora_core::game_ini::set_value_while_running(
        &h.ctx,
        "live",
        &def,
        "user/Skyrim.ini",
        "General",
        "Value",
        "2",
        true,
    )
    .expect("the override must allow the edit");
}

/// Reordering the plugin list under a live game is refused, and allowed only with the override.
#[test]
fn a_plugin_list_edit_is_refused_by_a_live_session_unless_overridden() {
    use agora_game_api::{
        LoadOrderDefinition, LoadOrderFormat, LoadOrderItems, LoadOrderRules, RelPath,
    };

    let h = Harness::new();
    let mut def = skyrim();
    def.load_orders = vec![LoadOrderDefinition {
        id: "plugins".into(),
        name: "Plugins".into(),
        file: RelPath::new("user/Plugins.txt").unwrap(),
        destination: Default::default(),
        items: LoadOrderItems {
            folder: RelPath::new("Data").unwrap(),
            patterns: vec!["*.esp".into()],
            folders: false,
        },
        format: LoadOrderFormat::Lines {
            active_prefix: "*".into(),
            header: vec![],
        },
        rules: LoadOrderRules {
            kind: "none".into(),
            entry: None,
            implicit: Vec::new(),
            implicit_list_file: None,
            sorter: None,
            overlaps: None,
        },
        intro: None,
        item_heading: None,
    }];
    h.make_instance("live");
    h.open_view_session("live");
    let lines = [("A.esp".to_string(), true), ("B.esp".to_string(), true)];

    let refused = agora_core::game_plugins::import_list_in_while_running(
        &h.ctx,
        "live",
        &def,
        None,
        &lines,
        &[],
        &[],
        false,
    )
    .expect_err("a live session must refuse the reorder");
    assert!(refused.to_string().contains("running"), "{refused}");

    agora_core::game_plugins::import_list_in_while_running(
        &h.ctx,
        "live",
        &def,
        None,
        &lines,
        &[],
        &[],
        true,
    )
    .expect("the override must allow the reorder");
}

/// Undeploying under a live game is refused, and allowed only with the override. An unpinned
/// instance has nothing to undeploy, so the override reaches that answer instead of the guard.
#[test]
fn an_undeploy_is_refused_by_a_live_session_unless_overridden() {
    let h = Harness::new();
    h.make_instance("live");
    h.open_view_session("live");

    let refused = agora_core::game_deploy::undeploy_while_running(
        &h.ctx,
        "live",
        false,
        agora_core::game_deploy::RedirectedFolders::Refuse,
    )
    .expect_err("a live session must refuse the undeploy");
    assert!(refused.to_string().contains("running"), "{refused}");

    agora_core::game_deploy::undeploy_while_running(
        &h.ctx,
        "live",
        true,
        agora_core::game_deploy::RedirectedFolders::Refuse,
    )
    .expect("the override must get past the guard");
}

/// A caller that already holds the instance guard (the launch path) uses the `*_locked` form,
/// which must neither refuse nor re-take the non-re-entrant instance lock.
#[test]
fn the_launch_locked_path_does_not_retake_the_instance_lock() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("live");

    let guard = agora_core::instance_runtime::InstanceGuard::for_mutation(&h.ctx, "live", "launch")
        .unwrap();
    agora_core::game_plugins::sync_without_content_locked(&h.ctx, &guard, &def, &StoreId::steam())
        .unwrap();
    agora_core::game_deploy::set_deployment_locked(&h.ctx, &guard, None).unwrap();
}

/// Switching the folder a running game saves into is what the guard is for. The choice is
/// refused under a live session and allowed only with the explicit override.
#[test]
fn a_save_choice_is_refused_by_a_live_session_unless_overridden() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("live");
    h.open_view_session("live");

    let refused = agora_core::game_saves::set_choice_while_running(
        &h.ctx,
        "live",
        &def,
        SavesChoice::Own,
        false,
    )
    .expect_err("a live session must refuse the save choice");
    assert!(refused.to_string().contains("running"), "{refused}");

    agora_core::game_saves::set_choice_while_running(&h.ctx, "live", &def, SavesChoice::Own, true)
        .expect("the override must allow the save choice");
}

/// S6: an unverified spawn (`spawning: true`, no `starting_launcher`, no recorded process) must
/// read as `Starting` in `game_activity` and refuse mutation, never `Idle`.
#[test]
fn a_spawning_user_files_session_is_starting_not_idle() {
    use agora_core::instance_runtime::{game_activity, may_mutate, GameActivity, MayMutate};

    let h = Harness::new();
    h.make_instance("demo");
    let journal = h.ctx.paths.user_files_journal_path("skyrim-se", "steam");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let mut record = agora_core::game_user_files::with_new_envelope(
        serde_json::json!({
            "game": "skyrim-se",
            "store": "steam",
            "instance_id": "demo",
            "created_at": "2026-01-01T00:00:00Z",
            "running_from": h.ctx.paths.instance_dir("demo").unwrap().join("no-such-folder"),
            "processes": [],
            "spawning": true,
            "files": [],
        }),
        &GameId::new("skyrim-se").unwrap(),
        &StoreId::steam(),
        agora_core::game_user_files::SessionState::Swapped,
    )
    .unwrap();
    record["writer"] = serde_json::json!({
        "pid": u32::MAX - 2,
        "start_time": 1,
        "expected_exe": null,
        "job": null
    });
    std::fs::write(&journal, serde_json::to_vec(&record).unwrap()).unwrap();

    assert_eq!(
        game_activity(&h.ctx, "demo"),
        GameActivity::Starting,
        "a spawning session must not read as Idle"
    );
    match may_mutate(&h.ctx, "demo", "test") {
        MayMutate::CantTell { .. } => {}
        other => panic!("expected CantTell for a spawning session, got {other:?}"),
    }
}

/// One live copy of a game at a time: instances of one game share its save folder and its per-user
/// files, so a second launch is refused and names the copy already running.
struct RefusesToStart;

impl agora_core::game_launch::Launcher for RefusesToStart {
    fn locate_vfs_dll(&self) -> Result<std::path::PathBuf, String> {
        Err("this test never starts a game".into())
    }
    fn launch(
        &self,
        _prepared: &agora_core::game_launch::PreparedLaunch,
    ) -> Result<agora_core::game_launch::LaunchedGame, agora_core::game_launch::LaunchError> {
        Err(agora_core::game_launch::LaunchError::ProcessCapture(
            "the launch reached the spawn step".into(),
        ))
    }
}

fn launch_answering(
    h: &Harness,
    def: &GameDefinition,
    instance_id: &str,
    alongside: bool,
) -> Result<(), agora_core::game_instance::InstanceError> {
    agora_core::game_instance::launch_with_answer(
        &h.ctx,
        instance_id,
        def,
        agora_core::game_instance::LaunchOptions {
            launch_anyway: true,
            plain: true,
            deployment: None,
            on_vfs_failure: agora_core::game_instance::VfsFailure::FallBack,
            before_launch: agora_core::game_instance::BeforeLaunchChoice::Skip,
            redirects: Default::default(),
        },
        alongside,
        &|| agora_core::game_discovery::discover_with_folders(&h.ctx.paths),
        &RefusesToStart,
    )
    .map(|_| ())
}

#[test]
fn save_review_a_launch_is_refused_while_another_instance_of_the_game_runs() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("first");
    h.make_instance("second");
    h.open_view_session("first");

    let error = agora_core::game_instance::launch_with(
        &h.ctx,
        "second",
        &def,
        Default::default(),
        &|| agora_core::game_discovery::discover_with_folders(&h.ctx.paths),
        &RefusesToStart,
    )
    .map(|_| ())
    .expect_err("a second copy of one game must not start");
    assert!(
        matches!(
            error,
            agora_core::game_instance::InstanceError::AnotherInstanceRunning { .. }
        ),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("The Elder Scrolls V: Skyrim Special Edition"),
        "{message}"
    );
    assert!(
        message.contains("first"),
        "the refusal names the running instance: {message}"
    );
    assert!(
        message.contains("--alongside"),
        "it offers the override: {message}"
    );
}

#[test]
fn a_missing_base_row_cannot_hide_a_live_launch_peer() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("first");
    h.make_instance("second");
    h.open_view_session("first");
    h.ctx
        .db()
        .unwrap()
        .execute(
            "DELETE FROM game_instance_bases WHERE instance_id = 'first'",
            [],
        )
        .unwrap();
    assert!(matches!(
        agora_core::game_instance::check_no_other_instance_running(&h.ctx, "second", &def, false),
        Err(agora_core::game_instance::InstanceError::AnotherInstanceRunning { instance_id, .. })
            if instance_id == "first"
    ));
}

#[test]
fn save_review_a_launch_is_not_refused_by_another_game() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("second");
    h.make_instance_of_game("elsewhere", &GameId::new("other-game").unwrap());
    h.open_view_session("elsewhere");

    // Past the game-level question: the launch fails later, at the spawn step this test refuses.
    let error = launch_answering(&h, &def, "second", false).expect_err("the fake launcher refuses");
    assert!(
        !matches!(
            error,
            agora_core::game_instance::InstanceError::AnotherInstanceRunning { .. }
        ),
        "another game's session is not a reason to refuse: {error:?}"
    );
}

#[test]
fn save_review_a_launch_is_refused_when_the_other_instances_liveness_cannot_be_told() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("first");
    h.make_instance("second");
    // A launch that recorded nothing to verify: it may still be running, so it counts as live.
    agora_core::instance_runtime::publish_starting(&h.ctx.paths, "first").unwrap();

    let error = launch_answering(&h, &def, "second", false)
        .expect_err("a session that cannot be told apart must refuse");
    let message = error.to_string();
    assert!(message.contains("could not tell"), "{message}");
    assert!(message.contains("first"), "{message}");
}

#[test]
fn save_review_a_launch_alongside_starts_beside_the_running_instance() {
    let h = Harness::new();
    let def = skyrim();
    h.make_instance("first");
    h.make_instance("second");
    h.open_view_session("first");

    let error = launch_answering(&h, &def, "second", true)
        .expect_err("this test's launcher never spawns a game");
    assert!(
        !matches!(
            error,
            agora_core::game_instance::InstanceError::AnotherInstanceRunning { .. }
        ),
        "the user's answer lets the launch past the guard: {error:?}"
    );
}
