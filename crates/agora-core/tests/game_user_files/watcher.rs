use super::*;
use agora_core::game_user_files::{
    self,
    watcher::{self, Session},
};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CHILD_TEST: &str = "watcher_tests::watcher_fixture_child";
const INSTANCE: &str = "watched-instance";
const ORIGINAL: &[u8] = b"Vanilla\r\n\xff";
const SWAPPED: &[u8] = b"Modded\r\n\xfe";
const EDITED: &[u8] = b"Edited while swapped\r\n\xf0";

fn child_command(root: &Path, role: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", CHILD_TEST, "--nocapture"])
        .env("AGORA_WATCHER_TEST_ROOT", root)
        .env("AGORA_WATCHER_TEST_ROLE", role)
        .stdin(Stdio::null());
    command
}

fn await_file(path: &Path) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match fs::read(path) {
            Ok(bytes) if !bytes.is_empty() => return bytes,
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => panic!("read {}: {error}", path.display()),
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn watcher_fixture_child() {
    let Some(root) = std::env::var_os("AGORA_WATCHER_TEST_ROOT").map(PathBuf::from) else {
        return;
    };
    let role = std::env::var("AGORA_WATCHER_TEST_ROLE").unwrap();
    let def = test_skyrim_definition();
    let ctx = CoreContext::for_testing(root.clone()).with_games(skyrim_registry(&def));
    let store = StoreId::steam();
    if role == "watch" {
        let session: Session =
            serde_json::from_str(&std::env::var("AGORA_WATCHER_TEST_SESSION").unwrap()).unwrap();
        let outcome = watcher::watch(&ctx.paths, &session, || {
            if std::env::var_os("AGORA_WATCHER_TEST_PAUSE").is_some() {
                let root = root.clone();
                ctx.test_seams
                    .set_user_files_recovery_checked(Some(Arc::new(move || {
                        fs::write(root.join("restore-checked"), b"ready").unwrap();
                        await_file(&root.join("proceed"));
                    })));
            }
            Ok(ctx.clone())
        });
        let result = match outcome {
            Ok(Some(report)) if report.error.is_none() => format!("restored {}", report.restored),
            Ok(Some(report)) => format!("error: {report:?}"),
            Ok(None) => "gone".to_owned(),
            Err(error) => format!("error: {error}"),
        };
        fs::write(root.join("watch-result"), result).unwrap();
        return;
    }

    let ctx = ctx.with_user_files_watcher(|paths, session| {
        let mut command = child_command(paths.root(), "watch");
        command.env(
            "AGORA_WATCHER_TEST_SESSION",
            serde_json::to_string(session)?,
        );
        watcher::start_detached(command, paths, session)
    });
    let from = root.join("running-from");
    let (swap, notice) =
        game_user_files::swap_in_for_launch(&ctx, INSTANCE, &def, &store, &from).unwrap();
    assert!(notice.is_none(), "{notice:?}");
    if role == "mid-launch" {
        fs::write(root.join("launcher-ready"), b"ready").unwrap();
        await_file(&root.join("proceed"));
        return;
    }

    game_user_files::mark_spawning_for_launch(&ctx, &def.id, &store, &swap.launch_id).unwrap();
    if role == "spawn-unverified" {
        fs::write(root.join("launcher-ready"), b"ready").unwrap();
        await_file(&root.join("proceed"));
        return;
    }
    let pid = if let Some(pid) = std::env::var_os("AGORA_WATCHER_TEST_GAME_PID") {
        pid.to_str().unwrap().parse().unwrap()
    } else {
        // The real fake-game process from the existing process-liveness tests. Dropping
        // its handle mimics a launch without --wait: the fixture launcher exits first.
        let mut game = sleeper_command(4).spawn().unwrap();
        let pid = game.id();
        std::thread::spawn(move || game.wait());
        pid
    };
    record_process(
        &ctx,
        &def.id,
        &store,
        process_identity::capture(pid).unwrap(),
    )
    .unwrap();
    fs::write(root.join("launcher-ready"), pid.to_string()).unwrap();
}

struct Fixture {
    harness: TestHarness,
    def: GameDefinition,
    ctx: CoreContext,
    real: PathBuf,
    copy: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let harness = TestHarness::new();
        let def = test_skyrim_definition();
        let ctx = harness.ctx.clone().with_games(skyrim_registry(&def));
        let real = harness
            .local_dir()
            .join("Skyrim Special Edition/Plugins.txt");
        let copy = harness.instance_dir(INSTANCE).join("user/Plugins.txt");
        for (path, bytes) in [(&real, ORIGINAL), (&copy, SWAPPED)] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        fs::create_dir_all(ctx.paths.root().join("running-from")).unwrap();
        Self {
            harness,
            def,
            ctx,
            real,
            copy,
        }
    }

    fn launcher(&self, role: &str, game: Option<&Sleeper>, pause: bool) -> Sleeper {
        let mut command = child_command(self.ctx.paths.root(), role);
        if let Some(game) = game {
            command.env("AGORA_WATCHER_TEST_GAME_PID", game.0.id().to_string());
        }
        if pause {
            command.env("AGORA_WATCHER_TEST_PAUSE", "1");
        }
        Sleeper(command.spawn().unwrap())
    }

    fn wait_for_restore_check(&self) {
        await_file(&self.ctx.paths.root().join("restore-checked"));
    }

    fn release_watcher(&self) {
        fs::write(self.ctx.paths.root().join("proceed"), b"go").unwrap();
    }

    fn assert_result(&self, result: &[u8]) {
        assert_eq!(
            await_file(&self.ctx.paths.root().join("watch-result")),
            result
        );
    }

    fn assert_bytes(&self, real: &[u8], copy: &[u8]) {
        assert_eq!(fs::read(&self.real).unwrap(), real);
        assert_eq!(fs::read(&self.copy).unwrap(), copy);
    }

    fn assert_journal_gone(&self) {
        let path = self.ctx.paths.user_files_journal_path("skyrim-se", "steam");
        assert_eq!(fs::metadata(path).unwrap_err().kind(), ErrorKind::NotFound);
    }
}

#[test]
fn watcher_restores_byte_for_byte_after_no_wait_launch_exits() {
    let f = Fixture::new();
    let mut launcher = f.launcher("launch", None, false);
    assert!(launcher.0.wait().unwrap().success());
    f.assert_result(b"restored 1");
    f.assert_bytes(ORIGINAL, SWAPPED);
    f.assert_journal_gone();
}

#[test]
fn watcher_leaves_files_swapped_until_game_exits_after_parent_dies() {
    let f = Fixture::new();
    let game = spawn_sleeper();
    let mut launcher = f.launcher("launch", Some(&game), false);
    assert!(launcher.0.wait().unwrap().success());
    // Cross a polling interval with the launcher gone and the game alive.
    std::thread::sleep(Duration::from_millis(2200));
    f.assert_bytes(SWAPPED, SWAPPED);
    drop(game);
    f.assert_result(b"restored 1");
    f.assert_bytes(ORIGINAL, SWAPPED);
}

#[test]
fn watcher_recovers_dead_launcher_before_spawn_like_startup() {
    let f = Fixture::new();
    let launcher = f.launcher("mid-launch", None, false);
    await_file(&f.ctx.paths.root().join("launcher-ready"));
    f.assert_bytes(SWAPPED, SWAPPED);
    drop(launcher);
    f.assert_result(b"restored 1");
    f.assert_bytes(ORIGINAL, SWAPPED);
    let (actions, warnings) = game_user_files::recover_finished_sessions(&f.ctx);
    assert!(actions.is_empty() && warnings.is_empty());
}

#[test]
fn watcher_races_foreground_restore_and_exits_cleanly_when_it_wins() {
    let f = Fixture::new();
    let mut launcher = f.launcher("launch", None, true);
    assert!(launcher.0.wait().unwrap().success());
    f.wait_for_restore_check();
    let report = restore(&f.ctx, &f.def, &StoreId::steam()).unwrap();
    assert!(!report.files.is_empty());
    fs::write(&f.real, EDITED).unwrap();
    f.release_watcher();
    f.assert_result(b"gone");
    f.assert_bytes(EDITED, SWAPPED);
}

#[test]
fn watcher_leaves_a_replacement_session_for_the_same_instance_alone() {
    let f = Fixture::new();
    let mut launcher = f.launcher("launch", None, true);
    assert!(launcher.0.wait().unwrap().success());
    f.wait_for_restore_check();
    restore(&f.ctx, &f.def, &StoreId::steam()).unwrap();
    swap_one_file(&f.harness, &f.def, INSTANCE, &f.ctx);
    let path = f.ctx.paths.user_files_journal_path("skyrim-se", "steam");
    let newer = fs::read(&path).unwrap();
    f.release_watcher();
    f.assert_result(b"gone");
    assert_eq!(fs::read(path).unwrap(), newer);
    assert_eq!(fs::read(&f.real).unwrap(), b"Instance copy\n");
}

#[test]
fn watcher_carries_edits_back_to_the_instance_copy() {
    let f = Fixture::new();
    let game = spawn_sleeper();
    let mut launcher = f.launcher("launch", Some(&game), false);
    assert!(launcher.0.wait().unwrap().success());
    fs::write(&f.real, EDITED).unwrap();
    drop(game);
    f.assert_result(b"restored 1");
    f.assert_bytes(ORIGINAL, EDITED);
}

#[test]
fn watcher_keeps_unverified_spawn_and_reports_why() {
    let f = Fixture::new();
    let launcher = f.launcher("spawn-unverified", None, false);
    await_file(&f.ctx.paths.root().join("launcher-ready"));
    drop(launcher);
    let result = await_file(&f.ctx.paths.root().join("watch-result"));
    let result = String::from_utf8(result).unwrap();
    assert!(
        result.starts_with("error:") && result.contains("spawning"),
        "{result}"
    );
    f.assert_bytes(SWAPPED, SWAPPED);
}

#[test]
fn watcher_start_failure_warns_and_a_second_attempt_does_not_start_another() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let f = Fixture::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let ctx = f.ctx.clone().with_user_files_watcher({
        let starts = Arc::clone(&starts);
        move |_, _| {
            starts.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::new(
                ErrorKind::NotFound,
                "fake watcher missing",
            ))
        }
    });
    let launch = || {
        game_user_files::swap_in_for_launch(
            &ctx,
            INSTANCE,
            &f.def,
            &StoreId::steam(),
            &f.harness.running_from,
        )
    };
    let (_, notice) = launch().unwrap();
    assert!(notice.unwrap().contains("the next time Agora runs"));
    assert!(launch().is_err());
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(fs::read_to_string(
        agora_core::game_instance::launch_log_path(&ctx, INSTANCE).unwrap()
    )
    .unwrap()
    .contains("fake watcher missing"));
    f.assert_bytes(SWAPPED, SWAPPED);
}
