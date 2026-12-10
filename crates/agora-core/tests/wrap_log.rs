//! What `agora games wrap` says it did: the wrap log and the last-launch record
//! (MASTER_SPEC §26.5).
//!
//! Steam throws a game's standard error away, so a launch that had no mods left no way to find out
//! why. These tests run the whole wrapper — no Linux view needed, because a run that chooses no
//! instance (or is told `--without-mods`) passes the command through on every platform, and that is
//! exactly the case that used to be silent.

use std::sync::{Mutex, MutexGuard};

use agora_core::ctx::CoreContext;
use agora_core::game_instance::{GameInstanceManifest, SavesChoice};
use agora_core::game_registry::{GameRegistry, PackageSource};
use agora_core::wrap_log;
use agora_game_api::{
    BaseReference, GameDefinition, GameId, GamePackage, InstallId, PackageDefinition,
    RuntimeIdentity, StoreId,
};
use tempfile::TempDir;

mod common;

use common::skyrim_definition as skyrim;

static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Steam's app id for Skyrim SE, the product the fixture definition declares. The wrapper reads it
/// the way Steam sets it, so this is how a test says which game Steam is starting.
const STEAM_APP_ID: &str = "489830";

struct Harness {
    _lock: MutexGuard<'static, ()>,
    _data: TempDir,
    _user: TempDir,
    ctx: CoreContext,
}

impl Harness {
    fn new() -> Self {
        let lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let data = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        std::env::set_var("AGORA_TEST_USER_DATA_ROOT", user.path());
        std::env::set_var("SteamAppId", STEAM_APP_ID);
        let ctx =
            CoreContext::for_testing(data.path().join("app_data")).with_games(registry(&skyrim()));
        agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        Self {
            _lock: lock,
            _data: data,
            _user: user,
            ctx,
        }
    }

    fn make_instance(&self, id: &str) {
        let dir = self.ctx.paths.instance_dir(id).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let game = GameId::new("skyrim-se").unwrap();
        let runtime = RuntimeIdentity {
            game: game.clone(),
            store: StoreId::steam(),
            version: "1.6.1170.0".into(),
            build: None,
        };
        let mut manifest = GameInstanceManifest::new(
            game,
            id,
            id,
            Some(runtime),
            BaseReference::Unpinned {
                install: InstallId::new("steam:489830").unwrap(),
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
            rusqlite::params![id, "skyrim-se", id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO game_instance_bases (instance_id, base_json) VALUES (?1, ?2)",
            rusqlite::params![id, base_json],
        )
        .unwrap();
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(self.ctx.paths.wrap_log_path()).unwrap_or_else(|error| {
            panic!(
                "the wrap log at {} could not be read: {error}",
                self.ctx.paths.wrap_log_path().display()
            )
        })
    }

    fn run(&self, command: &[String]) -> result_of_wrap::Reply {
        let host = agora_plugin_host::QuickJsHost::new();
        let packs: &[agora_core::crash_packs::LoadedCrashPack] = &[];
        let built_in: &[agora_game_api::crash::BuiltInPack] = &[];
        let live = agora_core::crash_live::LivePacks {
            packs,
            built_in,
            host: &host,
            instances: None,
        };
        result_of_wrap::Reply::of(agora_core::game_wrap::wrap(&self.ctx, &live, command))
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        std::env::remove_var("AGORA_TEST_USER_DATA_ROOT");
        std::env::remove_var("SteamAppId");
    }
}

/// The wrapper's answer, flattened so a test can assert on either half.
mod result_of_wrap {
    use agora_core::game_wrap::{WrapError, WrapOutcome};

    pub struct Reply {
        pub outcome: Result<WrapOutcome, WrapError>,
    }

    impl Reply {
        pub fn of(outcome: Result<WrapOutcome, WrapError>) -> Self {
            Self { outcome }
        }

        pub fn exit_code(&self) -> Option<i32> {
            match &self.outcome {
                Ok(WrapOutcome::Ran { exit_code, .. })
                | Ok(WrapOutcome::PassedThrough { exit_code, .. }) => *exit_code,
                Err(_) => None,
            }
        }

        pub fn passed_through(&self) -> bool {
            matches!(self.outcome, Ok(WrapOutcome::PassedThrough { .. }))
        }
    }
}

/// A program every platform has, which exits with `code` and does nothing else.
fn command_exiting(code: i32) -> Vec<String> {
    if cfg!(windows) {
        vec!["cmd".into(), "/c".into(), format!("exit {code}")]
    } else {
        vec!["sh".into(), "-c".into(), format!("exit {code}")]
    }
}

struct TestPackage(PackageDefinition);

impl GamePackage for TestPackage {
    fn definition(&self) -> &PackageDefinition {
        &self.0
    }
}

fn registry(def: &GameDefinition) -> std::sync::Arc<GameRegistry> {
    let mut builder = GameRegistry::builder();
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
                crate_name: "test".into(),
            },
            std::sync::Arc::new(TestPackage(package)),
        )
        .expect("register the test package");
    std::sync::Arc::new(builder.build())
}

#[test]
fn a_run_with_no_pending_launch_and_no_default_says_none_and_why() {
    let h = Harness::new();
    let reply = h.run(&command_exiting(3));
    assert!(reply.passed_through(), "the command ran untouched");
    assert_eq!(reply.exit_code(), Some(3));

    let log = h.log_text();
    assert_eq!(
        wrap_log::entry_count(&h.ctx.paths.wrap_log_path()),
        1,
        "one entry per run:\n{log}"
    );
    let entry = &wrap_log::entries(&h.ctx.paths.wrap_log_path(), 1)[0];
    assert!(
        entry.text.starts_with(&entry.at) && entry.text.contains("agora games wrap"),
        "the entry starts with an RFC 3339 header:\n{}",
        entry.text
    );
    assert!(
        entry
            .text
            .contains("  instance: none, no pending launch and no default instance for this game"),
        "the entry names no instance and the reason:\n{}",
        entry.text
    );
    assert!(
        entry
            .text
            .contains("  result: ran untouched: no pending launch and no default instance"),
        "{}",
        entry.text
    );
    assert!(entry.text.contains("  exit: 3"), "{}", entry.text);
    assert!(
        entry.text.contains("  command: "),
        "the entry names the command Steam passed:\n{}",
        entry.text
    );
    // A game with no instance at all cannot be attributed: nothing was recorded anywhere.
    assert!(wrap_log::read_last_launch(&h.ctx, "skyrim-one").is_none());
}

#[test]
fn a_run_no_instance_chose_is_recorded_on_the_games_only_instance() {
    let h = Harness::new();
    h.make_instance("only-one");
    let reply = h.run(&command_exiting(0));
    assert!(reply.passed_through(), "the command ran untouched");

    let record = wrap_log::read_last_launch(&h.ctx, "only-one")
        .expect("the run is recorded on the game's only instance");
    assert!(!record.mods_applied);
    assert_eq!(
        record.note.as_deref(),
        Some(agora_core::game_wrap::NO_PENDING_SINGLE_INSTANCE)
    );
    assert!(record.entry.contains("instance: none,"), "{}", record.entry);
    assert_eq!(
        record.at,
        wrap_log::entries(&h.ctx.paths.wrap_log_path(), 1)[0].at
    );
}

/// One live copy of a game at a time: a pending launch for a second instance of a game another
/// instance is running is refused, named, and recorded in the wrap log; the player's answer in the
/// pending launch lets it through. The refusal comes before the Steam and prefix work, so this runs
/// on every platform.
#[test]
fn a_pending_launch_for_a_second_instance_of_a_running_game_is_refused() {
    use agora_core::game_wrap::{PendingLaunch, PendingRoute};

    let h = Harness::new();
    h.make_instance("first");
    h.make_instance("second");
    let conn = agora_core::db::local_state_connection(&h.ctx.paths.local_state_db()).unwrap();
    agora_core::session_ledger::begin(
        &conn,
        "first",
        "2026-01-01T00:00:00Z",
        &agora_core::session_ledger::LaunchManifest::default(),
        agora_core::session_ledger::Owner::current(),
    )
    .unwrap();
    let pending = |alongside: bool| PendingLaunch {
        instance_id: "second".into(),
        game: "skyrim-se".into(),
        created_unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64,
        plain: false,
        without_mods: false,
        route: PendingRoute::Steam,
        alongside,
        skip_redirected: false,
    };

    agora_core::game_wrap::write_pending(&h.ctx, &pending(false)).unwrap();
    let reply = h.run(&command_exiting(0));
    let error = reply
        .outcome
        .expect_err("a second copy of one game must not start");
    assert!(
        matches!(
            error,
            agora_core::game_wrap::WrapError::Instance(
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
    assert!(
        error.to_string().contains("first") && error.to_string().contains("--alongside"),
        "{error}"
    );
    let log = h.log_text();
    assert!(
        log.contains(
            "ERR_INSTANCE_RUNNING: The Elder Scrolls V: Skyrim Special Edition is already \
                      running as first"
        ),
        "the wrap log carries the refusal:\n{log}"
    );

    agora_core::game_wrap::write_pending(&h.ctx, &pending(true)).unwrap();
    let answered = h.run(&command_exiting(0));
    assert!(
        !matches!(
            answered.outcome,
            Err(agora_core::game_wrap::WrapError::Instance(
                agora_core::game_instance::InstanceError::AnotherInstanceRunning { .. }
            ))
        ),
        "--alongside must let the second copy through: {:?}",
        answered.outcome
    );
}

#[test]
fn a_run_that_chose_an_instance_records_that_it_did_not_apply_the_mods() {
    let h = Harness::new();
    h.make_instance("skyrim-one");
    agora_core::game_wrap::write_pending(
        &h.ctx,
        &agora_core::game_wrap::PendingLaunch {
            instance_id: "skyrim-one".into(),
            game: "skyrim-se".into(),
            created_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64,
            plain: false,
            without_mods: true,
            route: agora_core::game_wrap::PendingRoute::Steam,
            alongside: false,
            skip_redirected: false,
        },
    )
    .unwrap();
    let reply = h.run(&command_exiting(0));
    assert!(reply.passed_through(), "the command ran untouched");

    let record = wrap_log::read_last_launch(&h.ctx, "skyrim-one")
        .expect("the run is recorded on the instance it was for");
    assert!(!record.mods_applied);
    assert_eq!(
        record.note.as_deref(),
        Some("the player chose --without-mods")
    );
    assert!(
        record
            .entry
            .contains("instance: 'skyrim-one', a pending launch from"),
        "the entry says which instance and how it was chosen:\n{}",
        record.entry
    );
    assert!(
        record.entry.contains("route: Steam store app"),
        "{}",
        record.entry
    );
    // The other instance of the game, and the log's last entry, are the run's own.
    let log = wrap_log::entries(&h.ctx.paths.wrap_log_path(), 1);
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].text, record.entry);
}

#[test]
fn a_log_that_cannot_be_written_does_not_stop_the_launch() {
    let h = Harness::new();
    // A file where the log's folder belongs: the log cannot be created at all.
    std::fs::write(h.ctx.paths.logs_root(), b"not a folder").unwrap();
    let reply = h.run(&command_exiting(4));
    assert!(reply.passed_through(), "the launch still runs the command");
    assert_eq!(reply.exit_code(), Some(4));
    assert!(!h.ctx.paths.wrap_log_path().exists());
}

#[test]
fn a_second_run_appends_rather_than_replacing_the_first() {
    let h = Harness::new();
    h.run(&command_exiting(0));
    h.run(&command_exiting(1));
    let entries = wrap_log::entries(&h.ctx.paths.wrap_log_path(), 10);
    assert_eq!(entries.len(), 2, "one entry per run");
    assert!(entries[1].text.contains("  exit: 1"), "{}", entries[1].text);
    assert!(
        entries[0].text.contains("  exit: 0"),
        "the older entry is kept:\n{}",
        entries[0].text
    );
}

#[test]
fn the_record_is_read_back_unchanged() {
    let h = Harness::new();
    h.make_instance("skyrim-one");
    let record = wrap_log::LastLaunch {
        at: "2026-12-03T19:10:11Z".into(),
        started_only: false,
        mods_applied: true,
        mechanism: "kernel overlayfs with userxattr".into(),
        note: None,
        entry: "2026-12-03T19:10:11Z agora games wrap\n  instance: 'skyrim-one'\n".into(),
        steam_prefix: None,
        retry: None,
    };
    wrap_log::write_last_launch(&h.ctx, "skyrim-one", &record);
    assert_eq!(
        wrap_log::read_last_launch(&h.ctx, "skyrim-one"),
        Some(record)
    );
    // Beside the instance, in its own logs folder, and nowhere else.
    assert_eq!(
        wrap_log::last_launch_path(&h.ctx, "skyrim-one").unwrap(),
        h.ctx
            .paths
            .instance_dir("skyrim-one")
            .unwrap()
            .join("logs/last-wrap.json")
    );
}
