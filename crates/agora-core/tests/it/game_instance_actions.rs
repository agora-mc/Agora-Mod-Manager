//! Rename, clone, stop, play time and Recently deleted for generic game instances.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agora_core::ctx::CoreContext;
use agora_core::game_instance::trash::{self, PurgeSummary};
use agora_core::game_instance::{
    self, CloneOptions, GameInstanceManifest, InstanceError, SavesChoice,
};
use agora_core::process_identity::{self, ProcessIdentity};
use agora_core::settings::SettingsService;
use agora_game_api::{
    BaseMode, BaseReference, GameDefinition, GameId, Layer, LayerId, LayerSource, RelPath,
    RuntimeIdentity, StoreId,
};
use tempfile::TempDir;

fn runtime() -> RuntimeIdentity {
    RuntimeIdentity {
        game: GameId::new("skyrim-se").expect("a game id"),
        store: StoreId::new("steam").expect("a store id"),
        version: "1.6.1170.0".into(),
        build: None,
    }
}

fn manifest(id: &str, name: &str) -> GameInstanceManifest {
    let runtime = runtime();
    let mut manifest = GameInstanceManifest::new(
        runtime.game.clone(),
        id,
        name,
        Some(runtime.clone()),
        BaseReference::Pinned {
            id: "base-1".into(),
            runtime,
            mode: BaseMode::Linked,
        },
    );
    manifest.layers = agora_game_api::LayerStack::new(vec![Layer {
        id: LayerId::new("content-1").expect("a layer id"),
        enabled: true,
        mount_path: RelPath::new("Data").expect("a mount path"),
        source_path: RelPath::default(),
        source: LayerSource::Content {
            content: "stored-content-1".into(),
        },
        whiteouts: Vec::new(),
        own_copy: false,
    }])
    .expect("a valid layer stack");
    manifest
}

fn definition() -> GameDefinition {
    serde_json::from_value(serde_json::json!({
        "id": "skyrim-se",
        "name": "Skyrim Special Edition",
        "stores": [],
        "version_sources": [],
        "deployment": "virtual_file_system",
        "content_rules": [],
        "framework_ids": [],
        "tool_ids": [],
        "launch": {
            "executable": { "root": "runtime", "path": "" },
            "arguments": [],
            "environment": {},
            "working_directory": { "root": "runtime", "path": "" }
        },
        "user_files": [],
        "save_paths": [],
        "linked_archive_patterns": []
    }))
    .expect("a game definition the core reads")
}

struct Fixture {
    _tmp: TempDir,
    root: PathBuf,
    ctx: CoreContext,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("a temp dir");
        let root = tmp.path().join("app_data");
        let ctx = CoreContext::for_testing(root.clone());
        agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).expect("a state db");
        Self {
            _tmp: tmp,
            root,
            ctx,
        }
    }

    fn reopen(&self) -> CoreContext {
        CoreContext::for_testing(self.root.clone())
    }
}

/// Write an instance row and folder without building a base. Good enough for everything that
/// judges the instance's own state.
fn write_instance(ctx: &CoreContext, manifest: &GameInstanceManifest) -> PathBuf {
    let dir = ctx
        .paths
        .instance_dir(&manifest.instance_id)
        .expect("an instance dir");
    std::fs::create_dir_all(&dir).expect("the instance folder");
    std::fs::write(
        dir.join("instance_manifest.json"),
        serde_json::to_vec_pretty(manifest).expect("a manifest"),
    )
    .expect("the manifest file");
    let conn =
        agora_core::db::local_state_connection(&ctx.paths.local_state_db()).expect("a connection");
    conn.execute(
        "INSERT INTO instances (instance_id, game, name, created_at, last_launched_at)
         VALUES (?1, ?2, ?3, datetime('now'), NULL)",
        rusqlite::params![
            &manifest.instance_id,
            manifest.game.as_str(),
            &manifest.name
        ],
    )
    .expect("the instance row");
    conn.execute(
        "INSERT INTO game_instance_bases (instance_id, base_json) VALUES (?1, ?2)",
        rusqlite::params![
            &manifest.instance_id,
            serde_json::to_string(&manifest.base).expect("a base record")
        ],
    )
    .expect("the base record");
    dir
}

fn write_journal(
    ctx: &CoreContext,
    instance_id: &str,
    started_at: chrono::DateTime<chrono::Utc>,
    processes: Vec<ProcessIdentity>,
) -> PathBuf {
    let path = ctx.paths.user_files_journal_path("skyrim-se", "steam");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("the session folder");
    }
    let journal = agora_core::game_user_files::with_new_envelope(
        serde_json::json!({
            "game": "skyrim-se",
            "store": "steam",
            "instance_id": instance_id,
            "created_at": started_at.to_rfc3339(),
            "running_from": ctx.paths.instances_root().join(instance_id),
            "processes": processes,
            "files": []
        }),
        &agora_game_api::GameId::new("skyrim-se").unwrap(),
        &agora_game_api::StoreId::steam(),
        agora_core::game_user_files::SessionState::Swapped,
    )
    .expect("an envelope");
    std::fs::write(&path, serde_json::to_vec(&journal).expect("a journal")).expect("the journal");
    path
}

fn spawn_sleeper() -> std::process::Child {
    if cfg!(windows) {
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
    }
}

fn live_identity(child: &std::process::Child) -> ProcessIdentity {
    process_identity::capture(child.id()).expect("the child's identity")
}

/// The first process `parent` started, with the start time that tells it from a reused pid.
fn first_child_of(parent: u32) -> Option<(u32, u64)> {
    let mut system = sysinfo::System::new();
    system.refresh_processes();
    system
        .processes()
        .iter()
        .find(|(_, process)| process.parent() == Some(sysinfo::Pid::from_u32(parent)))
        .map(|(pid, process)| (pid.as_u32(), process.start_time()))
}

/// Whether that process is still running, by the same check Stop uses: an exited process can stay
/// in Windows' process list for a moment while something holds a handle to it, and that is not
/// running (a stricter process-list check failed this test under load).
fn is_alive(pid: u32, start_time: u64) -> bool {
    let identity = ProcessIdentity {
        pid,
        start_time,
        expected_exe: None,
        job: None,
    };
    process_identity::check(&identity) == process_identity::ProcessCheck::Alive
}

fn fake_trash() -> (game_instance::TrashFn, Arc<Mutex<Vec<PathBuf>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let trash: game_instance::TrashFn = Arc::new(move |path: &Path| {
        recorded
            .lock()
            .expect("the trash log")
            .push(path.to_path_buf());
        std::fs::remove_dir_all(path).map_err(|error| error.to_string())
    });
    (trash, seen)
}

#[test]
fn rename_keeps_the_id_and_survives_a_restart() {
    let f = Fixture::new();
    let source = manifest("grounded-1", "Grounded");
    write_instance(&f.ctx, &source);

    game_instance::rename(&f.ctx, "grounded-1", "  Grounded Again  ").expect("the rename");

    let reopened = f.reopen();
    let record = game_instance::get(&reopened, "grounded-1")
        .expect("a read")
        .expect("the instance");
    assert_eq!(record.name, "Grounded Again");
    assert_eq!(record.instance_id, "grounded-1", "the id does not change");
    let manifest = game_instance::get_manifest(&reopened, "grounded-1").expect("the manifest");
    assert_eq!(manifest.name, "Grounded Again");
    assert_eq!(manifest.instance_id, "grounded-1");

    assert!(
        game_instance::rename(&f.ctx, "grounded-1", "   ").is_err(),
        "a blank name is refused"
    );
}

#[test]
fn clone_copies_layers_order_inis_and_generated_files_but_never_saves() {
    let f = Fixture::new();
    let source = manifest("grounded-1", "Grounded");
    let dir = write_instance(&f.ctx, &source);
    std::fs::write(
        dir.join("plugin_list_state.json"),
        br#"{"order":["a.esm","b.esp"]}"#,
    )
    .expect("the plugin state");
    std::fs::create_dir_all(dir.join("user")).expect("the user folder");
    std::fs::write(
        dir.join("user").join("Skyrim.ini"),
        b"[General]\nLanguage=EN\n",
    )
    .expect("the INI");
    std::fs::create_dir_all(dir.join("generated").join("nemesis").join("gen-1"))
        .expect("the generated folder");
    std::fs::write(
        dir.join("generated")
            .join("nemesis")
            .join("gen-1")
            .join("out.esp"),
        b"generated",
    )
    .expect("the generated file");
    std::fs::create_dir_all(dir.join("logs")).expect("the logs folder");
    std::fs::write(dir.join("logs").join("session.log"), b"old log").expect("the log");

    let cloned = game_instance::clone_instance(
        &f.ctx,
        "grounded-1",
        "Grounded Copy",
        &definition(),
        CloneOptions::default(),
    )
    .expect("the clone");

    assert_ne!(cloned.instance_id, "grounded-1");
    assert_eq!(cloned.name, "Grounded Copy");
    let cloned_dir = f
        .ctx
        .paths
        .instance_dir(&cloned.instance_id)
        .expect("a dir");
    let cloned_manifest =
        game_instance::get_manifest(&f.ctx, &cloned.instance_id).expect("the clone manifest");
    assert_eq!(cloned_manifest.layers, source.layers, "layers are the same");
    assert_eq!(cloned_manifest.instance_id, cloned.instance_id);
    assert_eq!(cloned_manifest.name, "Grounded Copy");
    assert_eq!(
        cloned_manifest.saves,
        SavesChoice::Shared,
        "the default clone copies no saves and leaves the choice where it was"
    );
    assert_eq!(
        std::fs::read(cloned_dir.join("plugin_list_state.json")).expect("the plugin state"),
        br#"{"order":["a.esm","b.esp"]}"#,
        "plugin order is copied"
    );
    assert_eq!(
        std::fs::read(cloned_dir.join("user").join("Skyrim.ini")).expect("the INI"),
        b"[General]\nLanguage=EN\n",
        "INIs are copied"
    );
    assert!(
        cloned_dir
            .join("generated")
            .join("nemesis")
            .join("gen-1")
            .join("out.esp")
            .is_file(),
        "tool output is copied"
    );
    assert!(
        !cloned_dir.join("logs").exists(),
        "per-launch logs are not the instance's content"
    );
    assert!(
        game_instance::get(&f.ctx, &cloned.instance_id)
            .expect("a read")
            .is_some(),
        "the clone is in the list"
    );
}

#[test]
fn clone_refuses_while_the_source_is_running() {
    let f = Fixture::new();
    let source = manifest("grounded-1", "Grounded");
    write_instance(&f.ctx, &source);
    write_journal(
        &f.ctx,
        "grounded-1",
        chrono::Utc::now(),
        vec![process_identity::capture_self().expect("this process")],
    );

    let error = game_instance::clone_instance(
        &f.ctx,
        "grounded-1",
        "Grounded Copy",
        &definition(),
        CloneOptions::default(),
    )
    .expect_err("a running source is refused");
    assert!(matches!(error, InstanceError::Running(id) if id == "grounded-1"));
    assert_eq!(
        game_instance::list(&f.ctx).expect("the list").len(),
        1,
        "nothing was left behind"
    );
}

#[test]
fn a_failed_clone_leaves_nothing_behind_and_succeeds_once_the_cause_is_gone() {
    let f = Fixture::new();
    let source = manifest("grounded-1", "Grounded");
    let dir = write_instance(&f.ctx, &source);

    // A link inside the instance is not copied: the clone fails rather than silently dropping it.
    let target = f.root.join("outside");
    std::fs::create_dir_all(&target).expect("the link target");
    let link = dir.join("linked");
    #[cfg(windows)]
    let created = std::process::Command::new("cmd.exe")
        .args(["/c", "mklink", "/J"])
        .arg(&link)
        .arg(&target)
        .output()
        .map(|_| link.exists())
        .unwrap_or(false);
    #[cfg(not(windows))]
    let created = std::os::unix::fs::symlink(&target, &link).is_ok();
    assert!(created, "the test could not create a link");

    let error = game_instance::clone_instance(
        &f.ctx,
        "grounded-1",
        "Grounded Copy",
        &definition(),
        CloneOptions::default(),
    )
    .expect_err("a link fails the clone");
    assert!(error.to_string().contains("link"), "{error}");
    assert_eq!(
        game_instance::list(&f.ctx).expect("the list").len(),
        1,
        "the failed clone added no instance"
    );
    let leftovers: Vec<_> = std::fs::read_dir(f.ctx.paths.instances_root())
        .expect("the instances root")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name != "grounded-1")
        .collect();
    assert!(leftovers.is_empty(), "the failed clone left {leftovers:?}");
    assert!(
        std::fs::read_dir(f.ctx.paths.staging_root())
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true),
        "the staging folder was left behind"
    );

    // Negative control: with the cause removed, the same clone succeeds.
    #[cfg(windows)]
    let _ = std::fs::remove_dir(&link);
    #[cfg(not(windows))]
    let _ = std::fs::remove_file(&link);
    game_instance::clone_instance(
        &f.ctx,
        "grounded-1",
        "Grounded Copy",
        &definition(),
        CloneOptions::default(),
    )
    .expect("the clone works once the link is gone");
}

#[test]
fn stop_ends_agoras_process_tree_and_not_an_unrelated_process() {
    let f = Fixture::new();
    let source = manifest("grounded-1", "Grounded");
    write_instance(&f.ctx, &source);

    let mut game = spawn_sleeper();
    // Give the shell time to start the process it runs before the tree is walked.
    std::thread::sleep(std::time::Duration::from_millis(250));
    let identity = live_identity(&game);
    let child = first_child_of(game.id());
    // The liveness check can see a running child, so its "not running" after Stop means something.
    if let Some((pid, start_time)) = child {
        assert!(
            is_alive(pid, start_time),
            "the game's child runs before Stop"
        );
    }
    let mut innocent = spawn_sleeper();
    let innocent_identity = live_identity(&innocent);

    let started = chrono::Utc::now() - chrono::Duration::minutes(90);
    let journal = write_journal(&f.ctx, "grounded-1", started, vec![identity.clone()]);

    let stopped = game_instance::stop(&f.ctx, "grounded-1", &definition()).expect("the stop");
    assert_eq!(stopped.instance_id, "grounded-1");
    assert!(
        stopped.processes_ended >= 1,
        "no process was ended: {stopped:?}"
    );
    assert!(
        stopped.play_time_ms >= 90 * 60 * 1000,
        "the session was not added to the play time: {stopped:?}"
    );
    assert!(
        process_identity::check(&identity) == process_identity::ProcessCheck::Gone,
        "the stopped game is still alive"
    );
    if let Some((pid, start_time)) = child {
        assert!(
            !is_alive(pid, start_time),
            "a child the game started was left running"
        );
    } else if cfg!(windows) {
        panic!("the test could not see the process the game started");
    }
    assert!(
        !journal.exists(),
        "the normal session end did not run (the journal is still there)"
    );
    assert!(
        process_identity::check(&innocent_identity) == process_identity::ProcessCheck::Alive,
        "a process Agora did not start was killed"
    );

    let _ = innocent.kill();
    let _ = innocent.wait();
    let _ = game.wait();
}

#[test]
fn stop_refuses_when_nothing_is_running() {
    let f = Fixture::new();
    let source = manifest("grounded-1", "Grounded");
    write_instance(&f.ctx, &source);

    let error =
        game_instance::stop(&f.ctx, "grounded-1", &definition()).expect_err("nothing is running");
    assert!(matches!(error, InstanceError::NothingRunning(id) if id == "grounded-1"));
}

#[test]
fn play_time_accumulates_across_sessions() {
    let f = Fixture::new();
    let source = manifest("grounded-1", "Grounded");
    write_instance(&f.ctx, &source);

    let now = chrono::Utc::now();
    let first = write_journal(
        &f.ctx,
        "grounded-1",
        now - chrono::Duration::minutes(90),
        Vec::new(),
    );
    let ended = game_instance::end_session(&f.ctx, &definition(), &StoreId::steam())
        .expect("the first session ends")
        .expect("a session was there");
    assert_eq!(ended.instance_id, "grounded-1");
    assert!(!first.exists());

    write_journal(
        &f.ctx,
        "grounded-1",
        now - chrono::Duration::minutes(30),
        Vec::new(),
    );
    game_instance::end_session(&f.ctx, &definition(), &StoreId::steam())
        .expect("the second session ends")
        .expect("a session was there");

    let stats = game_instance::play_stats(&f.ctx, "grounded-1").expect("the play time");
    assert!(
        stats.total_play_ms >= 120 * 60 * 1000,
        "sessions did not accumulate: {stats:?}"
    );
    assert!(stats.last_played_at.is_some());
}

#[test]
fn delete_goes_to_recently_deleted_and_restore_puts_it_back() {
    let f = Fixture::new();
    let source = manifest("grounded-1", "Grounded");
    write_instance(&f.ctx, &source);
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db())
        .expect("a connection");
    conn.execute(
        "UPDATE instances SET total_play_ms = 12345 WHERE instance_id = 'grounded-1'",
        [],
    )
    .expect("the play time");

    let outcome = game_instance::delete(&f.ctx, "grounded-1").expect("the delete");
    let entry_id = outcome.trash_entry_id.clone().expect("a trash entry");
    assert!(!f
        .ctx
        .paths
        .instance_dir("grounded-1")
        .expect("a dir")
        .exists());
    assert!(
        game_instance::get(&f.ctx, "grounded-1")
            .expect("a read")
            .is_none(),
        "the row is gone from the list"
    );
    assert!(
        f.ctx
            .paths
            .recently_deleted_games_root()
            .join(&entry_id)
            .join("instance")
            .join("instance_manifest.json")
            .is_file(),
        "the files went to Agora's trash"
    );

    let restored = trash::restore(&f.ctx, &entry_id, None).expect("the restore");
    assert_eq!(restored.instance_id, "grounded-1");
    assert!(!restored.renamed);
    let record = game_instance::get(&f.ctx, "grounded-1")
        .expect("a read")
        .expect("the restored instance");
    assert_eq!(record.name, "Grounded");
    let stats = game_instance::play_stats(&f.ctx, "grounded-1").expect("the play time");
    assert_eq!(stats.total_play_ms, 12345, "play time survives the trash");
}

#[test]
fn restoring_a_taken_id_is_refused_and_a_new_name_works() {
    let f = Fixture::new();
    let source = manifest("grounded-1", "Grounded");
    write_instance(&f.ctx, &source);
    let outcome = game_instance::delete(&f.ctx, "grounded-1").expect("the delete");
    let entry_id = outcome.trash_entry_id.expect("a trash entry");

    // The id is used again by a different instance.
    write_instance(&f.ctx, &manifest("grounded-1", "Someone Else"));

    let error = trash::restore(&f.ctx, &entry_id, None).expect_err("the id is taken");
    assert!(matches!(error, InstanceError::RestoreIdTaken(id) if id == "grounded-1"));

    let restored = trash::restore(&f.ctx, &entry_id, Some("Grounded Restored"))
        .expect("restoring under a new name");
    assert!(restored.renamed);
    assert_ne!(restored.instance_id, "grounded-1");
    assert_eq!(restored.original_instance_id, "grounded-1");
    let restored_record = game_instance::get(&f.ctx, &restored.instance_id)
        .expect("a read")
        .expect("the restored instance");
    assert_eq!(restored_record.name, "Grounded Restored");
    let live = game_instance::get(&f.ctx, "grounded-1")
        .expect("a read")
        .expect("the live instance");
    assert_eq!(
        live.name, "Someone Else",
        "the live instance was not touched"
    );
}

#[test]
fn purge_removes_only_the_entry_it_was_given() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("one-1", "One"));
    write_instance(&f.ctx, &manifest("two-2", "Two"));
    let first = game_instance::delete(&f.ctx, "one-1")
        .expect("the first delete")
        .trash_entry_id
        .expect("an entry");
    let second = game_instance::delete(&f.ctx, "two-2")
        .expect("the second delete")
        .trash_entry_id
        .expect("an entry");

    let (trash, seen) = fake_trash();
    trash::purge(&f.ctx, &first, &trash).expect("the purge");
    assert_eq!(seen.lock().expect("the log").len(), 1);
    assert!(!f
        .ctx
        .paths
        .recently_deleted_games_root()
        .join(&first)
        .exists());
    assert!(
        f.ctx
            .paths
            .recently_deleted_games_root()
            .join(&second)
            .exists(),
        "the other entry was removed too"
    );

    // Purging everything takes the other one and leaves nothing.
    let summary = trash::purge_all(&f.ctx, "skyrim-se", &trash);
    assert_eq!(
        summary,
        PurgeSummary {
            purged: 1,
            failed: 0,
            kept: 0
        }
    );
    assert!(trash::list(&f.ctx, "skyrim-se").is_empty());
}

#[test]
fn cleanup_respects_the_retention_setting() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("short-1", "Short window"));
    game_instance::delete(&f.ctx, "short-1")
        .expect("the delete")
        .trash_entry_id
        .expect("an entry");

    let settings = SettingsService::new(f.ctx.clone());
    settings
        .set(trash::RETENTION_SETTING, &serde_json::json!(1))
        .expect("the setting");
    let (trash, _seen) = fake_trash();
    let later = chrono::Utc::now() + chrono::Duration::days(2);
    let summary = trash::cleanup(&f.ctx, later, &trash);
    assert_eq!(summary.purged, 1, "an expired entry is purged");

    write_instance(&f.ctx, &manifest("long-2", "Long window"));
    game_instance::delete(&f.ctx, "long-2")
        .expect("the delete")
        .trash_entry_id
        .expect("an entry");
    settings
        .set(trash::RETENTION_SETTING, &serde_json::json!(30))
        .expect("the setting");
    let summary = trash::cleanup(&f.ctx, later, &trash);
    assert_eq!(summary.purged, 0, "a 30-day window keeps a 2-day-old entry");
    assert_eq!(summary.kept, 1);
}

#[test]
fn a_clone_of_own_saves_starts_from_a_fresh_folder() {
    let f = Fixture::new();
    let mut source = manifest("grounded-1", "Grounded");
    source.saves = SavesChoice::Own;
    write_instance(&f.ctx, &source);

    // This game has no save rule, so an Own-saves clone cannot be pointed at a folder. It must
    // fail, and leave nothing behind, rather than copy the source's setting by accident.
    let error = game_instance::clone_instance(
        &f.ctx,
        "grounded-1",
        "Grounded Copy",
        &definition(),
        CloneOptions::default(),
    )
    .expect_err("a game with no save rule cannot own saves");
    assert!(error.to_string().contains("save"), "{error}");
    assert_eq!(
        game_instance::list(&f.ctx).expect("the list").len(),
        1,
        "the failed clone added no instance"
    );
}

// ---------------------------------------------------------------------------
// Adversarial pass
// ---------------------------------------------------------------------------

#[test]
fn purge_all_leaves_a_folder_that_is_not_an_entry() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("one-1", "One"));
    game_instance::delete(&f.ctx, "one-1").expect("the delete");
    // Something that is not Agora's entry sits in the trash area (a user's own folder, or a
    // half-written entry from another version).
    let stranger = f
        .ctx
        .paths
        .recently_deleted_games_root()
        .join("not-an-entry");
    std::fs::create_dir_all(&stranger).expect("the stranger folder");
    std::fs::write(stranger.join("keep.txt"), b"mine").expect("a file");

    let (trash, seen) = fake_trash();
    trash::purge_all(&f.ctx, "skyrim-se", &trash);
    assert!(
        stranger.join("keep.txt").is_file(),
        "purge-all removed a folder that is not an Agora entry: {:?}",
        seen.lock().expect("the log")
    );
}

#[test]
fn delete_refuses_a_running_instance_whose_manifest_lacks_a_runtime_identity() {
    let f = Fixture::new();
    // Pinned base names the store, but the manifest kept no runtime identity.
    let mut source = manifest("grounded-1", "Grounded");
    source.runtime_identity = None;
    write_instance(&f.ctx, &source);
    write_journal(
        &f.ctx,
        "grounded-1",
        chrono::Utc::now(),
        vec![process_identity::capture_self().expect("this process")],
    );
    let error = game_instance::delete(&f.ctx, "grounded-1").expect_err("a running game");
    assert!(
        matches!(error, InstanceError::Running(_)),
        "deleted (or failed for another reason) while the game ran: {error}"
    );
    assert!(f
        .ctx
        .paths
        .instance_dir("grounded-1")
        .expect("a dir")
        .exists());
}

/// A delete with a launch recorded but never finished is can't-tell: it refuses, and it must not
/// call the instance running, because there is no game for the player to close. This is the
/// branch the five callers used to reach by comparing `ERR_INSTANCE_RUNNING`.
#[test]
fn delete_refuses_an_indeterminate_launch_without_calling_it_running() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    agora_core::instance_runtime::publish_starting(&f.ctx.paths, "grounded-1")
        .expect("a starting lease");

    let error = game_instance::delete(&f.ctx, "grounded-1").expect_err("an unfinished launch");
    match error {
        InstanceError::Other(message) => assert!(
            message.contains("not possible to tell"),
            "the refusal must say it could not tell, not that it is running: {message}"
        ),
        other => panic!("an unfinished launch was not can't-tell: {other:?}"),
    }
    assert!(
        game_instance::get(&f.ctx, "grounded-1")
            .expect("a read")
            .is_some(),
        "nothing may be deleted"
    );
}

#[test]
fn clone_checks_for_a_running_game_after_it_holds_the_lock() {
    use agora_core::lock_manager::LockResource;
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    // A launch holds the instance lock; the clone queues behind it. When the launch finishes the
    // game is running, so the clone must refuse.
    let launch = f
        .ctx
        .lock_manager
        .acquire(LockResource::Instance("grounded-1".into()), "launch")
        .expect("the launch lock");
    let ctx = f.ctx.clone();
    let worker = std::thread::spawn(move || {
        game_instance::clone_instance(
            &ctx,
            "grounded-1",
            "Grounded Copy",
            &definition(),
            CloneOptions::default(),
        )
    });
    std::thread::sleep(std::time::Duration::from_millis(400));
    write_journal(
        &f.ctx,
        "grounded-1",
        chrono::Utc::now(),
        vec![process_identity::capture_self().expect("this process")],
    );
    drop(launch);
    let result = worker.join().expect("the clone thread");
    assert!(
        matches!(result, Err(InstanceError::Running(_))),
        "cloned a running game's files: {result:?}"
    );
}

#[test]
fn rename_waits_for_the_instance_lock() {
    use agora_core::lock_manager::LockResource;
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let held = f
        .ctx
        .lock_manager
        .acquire(LockResource::Instance("grounded-1".into()), "deploy")
        .expect("the lock");
    let ctx = f.ctx.clone();
    let worker = std::thread::spawn(move || game_instance::rename(&ctx, "grounded-1", "Other"));
    std::thread::sleep(std::time::Duration::from_millis(400));
    let finished_while_locked = worker.is_finished();
    drop(held);
    let _ = worker.join();
    assert!(
        !finished_while_locked,
        "rename rewrote the manifest while another operation held the instance"
    );
}

#[test]
fn a_delete_cut_off_before_the_row_went_can_still_be_restored() {
    let f = Fixture::new();
    let source = manifest("grounded-1", "Grounded");
    write_instance(&f.ctx, &source);
    let entry_id = game_instance::delete(&f.ctx, "grounded-1")
        .expect("the delete")
        .trash_entry_id
        .expect("an entry");
    // The app died after the folder moved and before the row was deleted: the row is back and
    // its folder is gone, while the entry holds the files.
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db())
        .expect("a connection");
    conn.execute(
        "INSERT INTO instances (instance_id, game, name, created_at, last_launched_at)
         VALUES ('grounded-1', 'skyrim-se', 'Grounded', datetime('now'), NULL)",
        [],
    )
    .expect("the stale row");
    conn.execute(
        "INSERT INTO game_instance_bases (instance_id, base_json) VALUES ('grounded-1', ?1)",
        [serde_json::to_string(&source.base).expect("a base")],
    )
    .expect("the stale row's base");

    let restored = trash::restore(&f.ctx, &entry_id, None);
    assert!(
        restored.is_ok(),
        "the instance is lost after a crash: {restored:?}"
    );
    assert!(f
        .ctx
        .paths
        .instance_dir("grounded-1")
        .expect("a dir")
        .is_dir());
}

/// Only "not found" is evidence that a crashed delete moved an instance folder. A folder recovery
/// cannot examine — a permission denial, a sharing violation, any other error — says nothing, and
/// reading it as "gone" deletes the row of an instance that has since reused the id.
#[cfg(debug_assertions)]
#[test]
fn a_folder_recovery_cannot_examine_keeps_the_row_of_the_instance_that_reuses_the_id() {
    use std::sync::atomic::Ordering;

    let f = Fixture::new();
    // An instance was deleted, so its entry holds files and its row is gone.
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let entry_id = game_instance::delete(&f.ctx, "grounded-1")
        .expect("the delete")
        .trash_entry_id
        .expect("an entry");
    // Then the id was used again, by an instance that is live now.
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded Again"));
    let hits = f
        .ctx
        .test_seams
        .deny_path_probe(f.ctx.paths.instance_dir("grounded-1").expect("a dir"));

    let (actions, warnings) = trash::recover_interrupted_reporting(&f.ctx);

    assert!(
        hits.load(Ordering::Relaxed) > 0,
        "recovery must ask the operating system about the folder"
    );
    let live = game_instance::get(&f.ctx, "grounded-1").expect("a read");
    assert_eq!(
        live.as_ref().map(|record| record.name.as_str()),
        Some("Grounded Again"),
        "the live instance's row was deleted on an unreadable folder: {actions:?}"
    );
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db())
        .expect("a connection");
    let bases: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM game_instance_bases WHERE instance_id = 'grounded-1'",
            [],
            |row| row.get(0),
        )
        .expect("the base count");
    assert_eq!(bases, 1, "its base record must survive too");
    drop(conn);
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains(&entry_id) && warning.contains("left alone")),
        "the entry recovery could not judge is reported: {warnings:?}"
    );
    assert!(
        f.ctx
            .paths
            .recently_deleted_games_root()
            .join(&entry_id)
            .is_dir(),
        "the entry stays as it is"
    );
}

#[test]
fn a_session_is_counted_once_when_two_callers_end_it_together() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    write_journal(
        &f.ctx,
        "grounded-1",
        chrono::Utc::now() - chrono::Duration::minutes(10),
        Vec::new(),
    );
    let store = StoreId::new("steam").expect("a store id");
    let mut workers = Vec::new();
    for _ in 0..4 {
        let ctx = f.ctx.clone();
        let store = store.clone();
        workers.push(std::thread::spawn(move || {
            game_instance::end_session(&ctx, &definition(), &store)
        }));
    }
    for worker in workers {
        let _ = worker.join().expect("a thread");
    }
    let stats = game_instance::play_stats(&f.ctx, "grounded-1").expect("the stats");
    assert!(
        stats.total_play_ms < 12 * 60 * 1000,
        "the session was added more than once: {stats:?}"
    );
}

#[test]
fn purge_refuses_an_id_that_climbs_out_of_the_trash() {
    let f = Fixture::new();
    let outside = f.root.join("outside");
    std::fs::create_dir_all(&outside).expect("an outside folder");
    std::fs::write(outside.join("keep.txt"), b"x").expect("a file");
    std::fs::create_dir_all(f.ctx.paths.recently_deleted_games_root()).expect("the trash");
    let (trash, seen) = fake_trash();
    for bad in ["..", "../outside", "..\\outside", "a/../../outside"] {
        assert!(trash::purge(&f.ctx, bad, &trash).is_err(), "{bad}");
        assert!(trash::restore(&f.ctx, bad, None).is_err(), "{bad}");
    }
    assert!(seen.lock().expect("the log").is_empty());
    assert!(outside.join("keep.txt").is_file());
}

#[cfg(windows)]
#[test]
fn purging_an_entry_with_a_junction_inside_leaves_the_junctions_target() {
    let f = Fixture::new();
    let dir = write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let precious = f.root.join("precious");
    std::fs::create_dir_all(&precious).expect("a target");
    std::fs::write(precious.join("save.ess"), b"my save").expect("a file");
    junction::create(&precious, dir.join("linked")).expect("a junction");

    let entry_id = game_instance::delete(&f.ctx, "grounded-1")
        .expect("the delete")
        .trash_entry_id
        .expect("an entry");
    // A trash that follows links, like a careless recursive delete would.
    let careless: game_instance::TrashFn =
        Arc::new(|path: &Path| std::fs::remove_dir_all(path).map_err(|error| error.to_string()));
    trash::purge(&f.ctx, &entry_id, &careless).expect("the purge");
    assert!(
        precious.join("save.ess").is_file(),
        "the junction's target was deleted"
    );
}

// ---------------------------------------------------------------------------
// Stop through the job object: the launcher exits, only its child is left
// ---------------------------------------------------------------------------

/// Launch a "loader" that starts a long-lived child and exits at once, the way
/// `skse64_loader.exe` starts `SkyrimSE.exe`, through the real launch path.
#[cfg(windows)]
fn launch_loader_that_exits() -> agora_core::game_launch::LaunchedGame {
    use agora_core::game_launch::{PreparedLaunch, ResolvedLaunch};
    let resolved = ResolvedLaunch {
        program: PathBuf::from("cmd.exe"),
        args: ["/c", "start", "/b", "ping", "-n", "120", "127.0.0.1"]
            .iter()
            .map(Into::into)
            .collect(),
        env: Default::default(),
        cwd: std::env::temp_dir(),
    };
    let prepared = PreparedLaunch::undeployed(resolved, Vec::new(), None);
    agora_core::game_launch::launch(&prepared).expect("the loader launches")
}

#[cfg(windows)]
fn ping_started_by(loader_pid: u32) -> (u32, u64) {
    for _ in 0..100 {
        let mut system = sysinfo::System::new();
        system.refresh_processes();
        if let Some((pid, process)) = system.processes().iter().find(|(_, process)| {
            process.parent() == Some(sysinfo::Pid::from_u32(loader_pid))
                && process.name().to_ascii_lowercase().starts_with("ping")
        }) {
            return (pid.as_u32(), process.start_time());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("the loader never started its child");
}

#[cfg(windows)]
#[test]
fn stop_ends_the_game_after_its_launcher_has_exited() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let mut launched = launch_loader_that_exits();
    let (game_pid, game_start) = ping_started_by(launched.pid());
    let _ = launched.child.wait();
    // The loader itself has exited (its pid is either gone or an exited process the OS still
    // lists), but the job it made still holds the game it started. So the same identity reads
    // gone without the job and alive with it: callers must end the job rather than signal a pid
    // that may belong to someone else (MASTER_SPEC §32.13).
    let mut loader_only = launched.identity.clone();
    loader_only.job = None;
    assert_eq!(
        process_identity::check(&loader_only),
        process_identity::ProcessCheck::Gone,
        "the loader is meant to have exited"
    );
    assert_eq!(
        process_identity::check(&launched.identity),
        process_identity::ProcessCheck::Alive,
        "the job the loader made still holds the game"
    );
    assert!(is_alive(game_pid, game_start), "the game must outlive it");
    assert!(
        launched.identity.job.is_some(),
        "the launch made no job object"
    );

    // A process Agora did not start: no job, and the same command line shape.
    let mut innocent = spawn_sleeper();
    let innocent_identity = live_identity(&innocent);

    let journal = write_journal(
        &f.ctx,
        "grounded-1",
        chrono::Utc::now() - chrono::Duration::minutes(30),
        vec![launched.identity.clone()],
    );
    let stopped = game_instance::stop(&f.ctx, "grounded-1", &definition()).expect("the stop");
    assert!(stopped.processes_ended >= 1, "{stopped:?}");
    assert!(
        !is_alive(game_pid, game_start),
        "the game the loader started was left running"
    );
    assert!(!journal.exists(), "the normal session end did not run");
    assert!(
        stopped.play_time_ms >= 30 * 60 * 1000,
        "play time not recorded: {stopped:?}"
    );
    assert!(
        process_identity::check(&innocent_identity) == process_identity::ProcessCheck::Alive,
        "a process outside the job was ended"
    );
    let _ = innocent.kill();
    let _ = innocent.wait();
}

#[cfg(windows)]
#[test]
fn a_recorded_job_cannot_reach_a_process_that_merely_reuses_a_pid() {
    // An identity whose pid and start time name a stranger is not the stranger's to lose: the
    // job is the only thing Stop ends by, and a job name says nothing about any pid.
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let mut stranger = spawn_sleeper();
    let stranger_identity = live_identity(&stranger);
    let mut recorded = stranger_identity.clone();
    recorded.start_time = recorded.start_time.wrapping_add(1000); // a reused pid: the wrong start
    recorded.job = Some(r"Local\agora-session-00000000000000000000000000000000".into());
    write_journal(&f.ctx, "grounded-1", chrono::Utc::now(), vec![recorded]);

    // The stranger runs from nowhere near the game, so the session reads as not running.
    let result = game_instance::stop(&f.ctx, "grounded-1", &definition());
    assert!(result.is_err(), "{result:?}");
    assert!(
        process_identity::check(&stranger_identity) == process_identity::ProcessCheck::Alive,
        "a process whose pid was reused was ended"
    );
    let _ = stranger.kill();
    let _ = stranger.wait();
}

#[test]
fn purge_all_is_scoped_to_one_game() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("sky-1", "Sky"));
    let mut other = manifest("grounded-1", "Grounded");
    other.game = GameId::new("grounded").expect("a game id");
    write_instance(&f.ctx, &other);
    game_instance::delete(&f.ctx, "sky-1").expect("the first delete");
    game_instance::delete(&f.ctx, "grounded-1").expect("the second delete");

    let (trash, _seen) = fake_trash();
    let summary = trash::purge_all(&f.ctx, "skyrim-se", &trash);
    assert_eq!(summary.purged, 1);
    assert!(trash::list(&f.ctx, "skyrim-se").is_empty());
    assert_eq!(
        trash::list(&f.ctx, "grounded").len(),
        1,
        "emptying one game's deleted list removed another game's"
    );
}

#[test]
fn purge_for_game_takes_one_entry_or_every_entry_of_that_game() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("sky-1", "Sky"));
    write_instance(&f.ctx, &manifest("sky-2", "Sky two"));
    let mut other = manifest("grounded-1", "Grounded");
    other.game = GameId::new("grounded").expect("a game id");
    write_instance(&f.ctx, &other);
    let first = game_instance::delete(&f.ctx, "sky-1")
        .expect("the first delete")
        .trash_entry_id
        .expect("an entry");
    game_instance::delete(&f.ctx, "sky-2").expect("the second delete");
    game_instance::delete(&f.ctx, "grounded-1").expect("the third delete");

    let (trash, _seen) = fake_trash();
    let one = trash::purge_for_game(&f.ctx, "skyrim-se", Some(&first), &trash).expect("one");
    assert_eq!(
        one,
        PurgeSummary {
            purged: 1,
            failed: 0,
            kept: 0
        }
    );
    assert_eq!(trash::list(&f.ctx, "skyrim-se").len(), 1);

    let all = trash::purge_for_game(&f.ctx, "skyrim-se", None, &trash).expect("all");
    assert_eq!(all.purged, 1);
    assert!(trash::list(&f.ctx, "skyrim-se").is_empty());
    assert_eq!(trash::list(&f.ctx, "grounded").len(), 1);

    assert!(trash::purge_for_game(&f.ctx, "skyrim-se", Some("no-such-entry"), &trash).is_err());
}

#[test]
fn a_restore_cut_off_after_the_move_is_finished_by_recovery() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let entry_id = game_instance::delete(&f.ctx, "grounded-1")
        .expect("the delete")
        .trash_entry_id
        .expect("an entry");
    // The state a crash leaves: the marker written, the folder moved, no row yet.
    let entry = f.ctx.paths.recently_deleted_games_root().join(&entry_id);
    std::fs::write(
        entry.join("restoring.json"),
        br#"{"new_id":"grounded-1","new_name":"Grounded"}"#,
    )
    .expect("the marker");
    std::fs::write(
        entry.join("instance").join(".agora-restore-marker.json"),
        serde_json::json!({ "entry_id": entry_id }).to_string(),
    )
    .expect("the marker inside the moved folder");
    std::fs::rename(
        entry.join("instance"),
        f.ctx.paths.instance_dir("grounded-1").expect("a dir"),
    )
    .expect("the move");
    assert!(game_instance::get(&f.ctx, "grounded-1")
        .expect("a read")
        .is_none());

    trash::recover_interrupted(&f.ctx);
    let record = game_instance::get(&f.ctx, "grounded-1")
        .expect("a read")
        .expect("the instance came back");
    assert_eq!(record.name, "Grounded");
    assert!(!entry.exists(), "the finished entry was left behind");
}

#[test]
fn a_restore_cut_off_before_the_move_is_called_off() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let entry_id = game_instance::delete(&f.ctx, "grounded-1")
        .expect("the delete")
        .trash_entry_id
        .expect("an entry");
    let entry = f.ctx.paths.recently_deleted_games_root().join(&entry_id);
    std::fs::write(
        entry.join("restoring.json"),
        br#"{"new_id":"grounded-9","new_name":"Elsewhere"}"#,
    )
    .expect("the marker");
    // Both markers were written but the rename never happened. Cancelling the restore must clear
    // both, not leave the inner marker behind in the trashed folder.
    std::fs::write(
        entry.join("instance").join(".agora-restore-marker.json"),
        serde_json::json!({ "entry_id": entry_id }).to_string(),
    )
    .expect("the inner marker");

    trash::recover_interrupted(&f.ctx);
    assert!(!entry.join("restoring.json").exists());
    assert!(entry.join("instance").is_dir(), "the files must stay put");
    assert!(
        !entry
            .join("instance")
            .join(".agora-restore-marker.json")
            .exists(),
        "calling off the restore left its inner marker behind"
    );
    let restored = trash::restore(&f.ctx, &entry_id, None).expect("the restore still works");
    assert_eq!(restored.instance_id, "grounded-1");
}

/// A crash after the row was inserted but before the entry was tidied: recovery must not rewrite
/// the live instance again, and it must tidy the entry now that the marker proves ownership.
#[test]
fn a_committed_restore_cut_off_before_tidy_is_tidied_without_rewriting() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let entry_id = game_instance::delete(&f.ctx, "grounded-1")
        .expect("the delete")
        .trash_entry_id
        .expect("an entry");
    let entry = f.ctx.paths.recently_deleted_games_root().join(&entry_id);
    std::fs::write(
        entry.join("restoring.json"),
        br#"{"new_id":"grounded-1","new_name":"Renamed"}"#,
    )
    .unwrap();
    std::fs::write(
        entry.join("instance").join(".agora-restore-marker.json"),
        serde_json::json!({ "entry_id": entry_id }).to_string(),
    )
    .unwrap();
    let dest = f.ctx.paths.instance_dir("grounded-1").expect("a dir");
    std::fs::rename(entry.join("instance"), &dest).unwrap();
    let before = std::fs::read(dest.join("instance_manifest.json")).unwrap();
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db())
        .expect("a connection");
    conn.execute(
        "INSERT INTO instances (instance_id, game, name, created_at, last_launched_at)
         VALUES ('grounded-1', 'skyrim-se', 'Renamed', datetime('now'), NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO game_instance_bases (instance_id, base_json) VALUES ('grounded-1', ?1)",
        [serde_json::to_string(&manifest("grounded-1", "Grounded").base).unwrap()],
    )
    .unwrap();
    drop(conn);

    let (actions, warnings) = trash::recover_interrupted_reporting(&f.ctx);

    assert!(warnings.is_empty(), "no warning: {warnings:?}");
    assert!(actions.iter().any(|a| a.contains("already")), "{actions:?}");
    assert_eq!(
        std::fs::read(dest.join("instance_manifest.json")).unwrap(),
        before,
        "the live instance was not rewritten"
    );
    assert!(
        !dest.join(".agora-restore-marker.json").exists(),
        "marker cleaned up"
    );
    assert!(!entry.exists(), "the entry was tidied");
    assert!(
        game_instance::get(&f.ctx, "grounded-1").unwrap().is_some(),
        "the row is still there"
    );
}

/// A stale `restoring.json` from one trash entry must not let recovery rewrite the manifest of
/// a different folder that later came to occupy the destination id. The folder has to carry the
/// marker the delete wrote for this entry.
#[test]
fn a_stale_restore_marker_does_not_claim_a_reused_destination() {
    let f = Fixture::new();
    // A foreign instance folder at the destination id, with no row yet (creation in flight).
    let foreign = write_instance(&f.ctx, &manifest("target-id", "Foreign"));
    let before = std::fs::read(foreign.join("instance_manifest.json")).unwrap();
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db())
        .expect("a connection");
    conn.execute("DELETE FROM instances WHERE instance_id = 'target-id'", [])
        .unwrap();
    drop(conn);

    // A different instance whose restore was cut off after the files moved out of the entry.
    write_instance(&f.ctx, &manifest("victim", "Victim"));
    let entry_id = game_instance::delete(&f.ctx, "victim")
        .expect("the delete")
        .trash_entry_id
        .expect("an entry");
    let entry = f.ctx.paths.recently_deleted_games_root().join(&entry_id);
    std::fs::write(
        entry.join("restoring.json"),
        br#"{"new_id":"target-id","new_name":"Renamed"}"#,
    )
    .unwrap();
    std::fs::remove_dir_all(entry.join("instance")).unwrap();

    let (_actions, warnings) = trash::recover_interrupted_reporting(&f.ctx);

    assert_eq!(
        std::fs::read(foreign.join("instance_manifest.json")).unwrap(),
        before,
        "a reused destination must be left alone"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("marker") && w.contains("left as it is")),
        "the refusal is reported: {warnings:?}"
    );
}

#[cfg(windows)]
#[test]
fn without_a_job_a_game_whose_launcher_exited_is_refused_and_left_alone() {
    // The negative control for stopping through the job: the same chain, with the job forgotten,
    // is not something Agora can prove it started.
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let mut launched = launch_loader_that_exits();
    let (game_pid, game_start) = ping_started_by(launched.pid());
    let _ = launched.child.wait();
    let mut identity = launched.identity.clone();
    let job = identity.job.take().expect("the launch made a job");
    // Make the session read as running without a job: the game runs from the instance folder.
    write_journal(&f.ctx, "grounded-1", chrono::Utc::now(), vec![identity]);
    let result = game_instance::stop(&f.ctx, "grounded-1", &definition());
    assert!(result.is_err(), "{result:?}");
    assert!(
        is_alive(game_pid, game_start),
        "a process was ended without proof"
    );
    let _ = agora_core::process_job::terminate(&job);
}

#[test]
fn delete_refuses_a_running_instance_whose_session_is_known_only_to_the_ledger() {
    use agora_core::session_ledger::{self, LaunchManifest, Owner};

    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db())
        .expect("a connection");
    session_ledger::begin(
        &conn,
        "grounded-1",
        "2026-01-01T00:00:00Z",
        &LaunchManifest::default(),
        Owner::current(),
    )
    .expect("an open session");

    let error = game_instance::delete(&f.ctx, "grounded-1").expect_err("a running game");
    assert!(
        matches!(error, InstanceError::Running(_)),
        "deleted while a ledger-only session was live: {error}"
    );
    assert!(f
        .ctx
        .paths
        .instance_dir("grounded-1")
        .expect("a dir")
        .exists());
}

#[test]
fn delete_and_restore_preserves_load_order_rules() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db()).unwrap();
    conn.execute(
        "INSERT INTO plugin_load_order_rules (instance_id, list_id, item, after_item) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params!["grounded-1", "plugins", "B.esp", "A.esp"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO plugin_load_order_rules (instance_id, list_id, item, after_item) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params!["grounded-1", "other", "D.esp", "C.esp"],
    )
    .unwrap();
    drop(conn);

    let entry_id = game_instance::delete(&f.ctx, "grounded-1")
        .unwrap()
        .trash_entry_id
        .unwrap();
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db()).unwrap();
    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM plugin_load_order_rules WHERE instance_id = 'grounded-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0, "delete trigger removed the rules");
    drop(conn);

    trash::restore(&f.ctx, &entry_id, None).unwrap();
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db()).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT list_id, item, after_item FROM plugin_load_order_rules WHERE instance_id = 'grounded-1' ORDER BY list_id, item, after_item",
        )
        .unwrap();
    let got: Vec<(String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        got,
        vec![
            ("other".into(), "D.esp".into(), "C.esp".into()),
            ("plugins".into(), "B.esp".into(), "A.esp".into()),
        ]
    );
}

#[test]
fn restoring_a_deleted_instance_under_a_new_id_restores_its_load_order_rules() {
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db()).unwrap();
    conn.execute(
        "INSERT INTO plugin_load_order_rules (instance_id, list_id, item, after_item) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params!["grounded-1", "plugins", "B.esp", "A.esp"],
    )
    .unwrap();
    drop(conn);

    let entry_id = game_instance::delete(&f.ctx, "grounded-1")
        .unwrap()
        .trash_entry_id
        .unwrap();
    // The original id is free again, but restoring under a new name must move the rules too.
    let restored = trash::restore(&f.ctx, &entry_id, Some("Grounded Restored")).unwrap();
    assert!(restored.renamed);
    assert_ne!(restored.instance_id, "grounded-1");

    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db()).unwrap();
    let got: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM plugin_load_order_rules WHERE instance_id = ?1 AND list_id = 'plugins' AND item = 'B.esp' AND after_item = 'A.esp'",
            [&restored.instance_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(got, 1, "rules restored under the new id");
}

#[test]
fn stop_finds_and_stops_a_session_recorded_only_in_the_ledger() {
    use agora_core::session_ledger::{self, LaunchManifest, Owner};
    use std::process::Command;
    use std::time::{Duration, Instant};

    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let mut child = if cfg!(windows) {
        Command::new("cmd")
            .args(["/C", "ping -n 60 127.0.0.1 > nul"])
            .spawn()
            .expect("spawn sleeper")
    } else {
        Command::new("sh")
            .args(["-c", "sleep 60"])
            .spawn()
            .expect("spawn sleeper")
    };
    let identity = agora_core::process_identity::capture(child.id()).expect("child identity");
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db()).expect("db");
    session_ledger::begin(
        &conn,
        "grounded-1",
        "2026-01-01T00:00:00Z",
        &LaunchManifest::default(),
        Owner {
            pid: identity.pid,
            started: identity.start_time,
        },
    )
    .expect("legacy ledger session without a game identity");
    assert!(game_instance::stop(&f.ctx, "grounded-1", &definition()).is_err());
    assert!(
        child.try_wait().unwrap().is_none(),
        "the watcher's PID is not a stop target"
    );
    let session = session_ledger::begin_with_process(
        &conn,
        "grounded-1",
        "2026-01-01T00:00:01Z",
        &LaunchManifest::default(),
        Owner::current(),
        Some(&identity),
    )
    .expect("open ledger session with the original game identity");
    drop(conn);

    let stopped = game_instance::stop(&f.ctx, "grounded-1", &definition()).expect("stop");
    assert_eq!(stopped.instance_id, "grounded-1");
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db()).unwrap();
    assert!(
        session_ledger::get(&conn, &session)
            .unwrap()
            .unwrap()
            .stop_requested
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            other => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("ledger-only session process was not stopped: {other:?}");
            }
        }
    }
}

#[test]
fn round_two_unverified_ledger_stop_does_not_record_a_stop_request() {
    use agora_core::session_ledger::{self, LaunchManifest, Owner};
    struct Inconclusive;
    impl process_identity::ProcessView for Inconclusive {
        fn lookup(&self, _pid: u32) -> process_identity::Lookup {
            process_identity::Lookup::CantTell("target was not verified".into())
        }
        fn job_members(&self, _job: &str) -> Result<usize, String> {
            Ok(0)
        }
    }
    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db()).unwrap();
    session_ledger::begin_with_process(
        &conn,
        "grounded-1",
        "2026-01-01T00:00:00Z",
        &LaunchManifest::default(),
        Owner::current(),
        Some(&ProcessIdentity {
            pid: u32::MAX - 2,
            start_time: 1,
            expected_exe: Some("unknown.exe".into()),
            job: None,
        }),
    )
    .unwrap();
    assert!(
        !session_ledger::open_sessions_for_instance(&conn, "grounded-1").unwrap()[0].stop_requested
    );
    f.ctx
        .test_seams
        .set_process_view(Some(Arc::new(Inconclusive)));
    assert!(game_instance::stop(&f.ctx, "grounded-1", &definition()).is_err());
    assert!(f.ctx.test_seams.process_view_hits() > 0);
    assert!(
        !session_ledger::open_sessions_for_instance(&conn, "grounded-1").unwrap()[0].stop_requested
    );
}

#[test]
fn a_ledger_only_session_end_records_playtime_once() {
    use agora_core::session_ledger::{self, LaunchManifest, Owner};
    use agora_game_api::crash::ExitObservation;

    let f = Fixture::new();
    write_instance(&f.ctx, &manifest("grounded-1", "Grounded"));
    let conn = agora_core::db::local_state_connection(&f.ctx.paths.local_state_db()).expect("db");
    let session_id = session_ledger::begin(
        &conn,
        "grounded-1",
        "2026-01-01T00:00:00Z",
        &LaunchManifest::default(),
        Owner::current(),
    )
    .expect("session");
    drop(conn);

    let report = agora_core::game_launch::SessionExitReport {
        processes: Vec::new(),
        relaunched_outside: false,
        exit: ExitObservation::unavailable("ended"),
        game_runtime_ms: Some(120_000),
    };
    let v1 = session_ledger::record_end(&f.ctx, &session_id, &definition(), &report, 120_000);
    assert!(v1.is_some(), "first end should close the session");
    let stats = game_instance::play_stats(&f.ctx, "grounded-1").expect("stats");
    assert!(
        stats.total_play_ms >= 120_000,
        "playtime not recorded: {stats:?}"
    );

    let v2 = session_ledger::record_end(&f.ctx, &session_id, &definition(), &report, 120_000);
    assert!(v2.is_none(), "second end must not re-close");
    let stats2 = game_instance::play_stats(&f.ctx, "grounded-1").expect("stats");
    assert_eq!(
        stats2.total_play_ms, stats.total_play_ms,
        "playtime double-counted"
    );
}
