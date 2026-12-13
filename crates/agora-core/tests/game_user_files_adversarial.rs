#![allow(unused_imports, dead_code)]
use std::path::PathBuf;
use std::sync::Mutex;

use agora_core::ctx::CoreContext;
use agora_core::game_user_files::{
    finish_starting_launch, is_session_running, record_process, restore, status, swap_in, Journal,
    JournaledFile,
};
use agora_core::process_identity;
use agora_game_api::{
    DeploymentStrategy, GameDefinition, GameId, GamePath, RelPath, StoreId, StoreIdentifier,
    UserDataLocation, UserFileMapping, UserFileStrategy,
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
        let lock = TEST_LOCK.lock().unwrap();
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

    fn local_dir(&self) -> PathBuf {
        self.user_data_dir.path().join("local")
    }

    fn documents_dir(&self) -> PathBuf {
        self.user_data_dir.path().join("documents")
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
            UserFileMapping {
                source: GamePath::UserData {
                    location: UserDataLocation::LocalAppData,
                    path: RelPath::new("Skyrim Special Edition/Plugins.txt").unwrap(),
                },
                instance_path: RelPath::new("user/Plugins.txt").unwrap(),
                strategy: UserFileStrategy::JournaledSwap,
                stores: vec![StoreId::steam()],
            },
            UserFileMapping {
                source: GamePath::UserData {
                    location: UserDataLocation::Documents,
                    path: RelPath::new("My Games/Skyrim Special Edition/Skyrim.ini").unwrap(),
                },
                instance_path: RelPath::new("user/Skyrim.ini").unwrap(),
                strategy: UserFileStrategy::JournaledSwap,
                stores: vec![StoreId::steam()],
            },
            UserFileMapping {
                source: GamePath::UserData {
                    location: UserDataLocation::LocalAppData,
                    path: RelPath::new("Skyrim Special Edition GOG/Plugins.txt").unwrap(),
                },
                instance_path: RelPath::new("user/Plugins.txt").unwrap(),
                strategy: UserFileStrategy::JournaledSwap,
                stores: vec![StoreId::gog()],
            },
            UserFileMapping {
                source: GamePath::UserData {
                    location: UserDataLocation::Documents,
                    path: RelPath::new("My Games/Skyrim Special Edition GOG/Skyrim.ini").unwrap(),
                },
                instance_path: RelPath::new("user/Skyrim.ini").unwrap(),
                strategy: UserFileStrategy::JournaledSwap,
                stores: vec![StoreId::gog()],
            },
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

// ---------------------------------------------------------------------------
// Adversarial probes: a journal on disk is data, not instructions.
// ---------------------------------------------------------------------------

fn journal_path_of(h: &TestHarness, def: &GameDefinition) -> PathBuf {
    h.ctx
        .paths
        .user_files_journal_path(def.id.as_str(), StoreId::steam().as_str())
}

fn session_with_one_file(h: &TestHarness, def: &GameDefinition) -> PathBuf {
    let real = h
        .local_dir()
        .join("Skyrim Special Edition")
        .join("Plugins.txt");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, "original\n").unwrap();
    let inst = h.instance_dir("probe-a").join("user").join("Plugins.txt");
    std::fs::create_dir_all(inst.parent().unwrap()).unwrap();
    std::fs::write(&inst, "instance\n").unwrap();
    swap_in(&h.ctx, "probe-a", def, &StoreId::steam(), &h.running_from).unwrap();
    real
}

fn tamper(h: &TestHarness, def: &GameDefinition, f: impl Fn(&mut serde_json::Value)) {
    let jp = journal_path_of(h, def);
    let mut j: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&jp).unwrap()).unwrap();
    f(&mut j);
    std::fs::write(&jp, serde_json::to_vec(&j).unwrap()).unwrap();
}

#[test]
fn probe_tampered_real_path_cannot_overwrite_another_file() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    session_with_one_file(&h, &def);
    let victim = h._data_dir.path().join("victim.txt");
    std::fs::write(&victim, "keep me\n").unwrap();
    tamper(&h, &def, |j| {
        for f in j["files"].as_array_mut().unwrap() {
            f["real_path"] = serde_json::json!(victim.to_string_lossy());
        }
    });
    let _ = restore(&h.ctx, &def, &StoreId::steam());
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        "keep me\n",
        "restore overwrote a file the journal named"
    );
}

#[test]
fn probe_tampered_existed_false_cannot_delete_another_file() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    session_with_one_file(&h, &def);
    let victim = h._data_dir.path().join("victim2.txt");
    std::fs::write(&victim, "keep me\n").unwrap();
    tamper(&h, &def, |j| {
        for f in j["files"].as_array_mut().unwrap() {
            f["real_path"] = serde_json::json!(victim.to_string_lossy());
            f["existed"] = serde_json::json!(false);
            f["backup_path"] = serde_json::Value::Null;
        }
    });
    let _ = restore(&h.ctx, &def, &StoreId::steam());
    assert!(victim.exists(), "restore deleted a file the journal named");
}

#[test]
fn probe_tampered_instance_copy_path_cannot_write_elsewhere() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    session_with_one_file(&h, &def);
    let victim = h._data_dir.path().join("victim3.txt");
    std::fs::write(&victim, "keep me\n").unwrap();
    tamper(&h, &def, |j| {
        for f in j["files"].as_array_mut().unwrap() {
            f["instance_copy_path"] = serde_json::json!(victim.to_string_lossy());
        }
    });
    let _ = restore(&h.ctx, &def, &StoreId::steam());
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        "keep me\n",
        "restore wrote the session into a file the journal named"
    );
}

#[test]
fn probe_missing_backup_keeps_journal_and_real_file() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let real = session_with_one_file(&h, &def);
    let jp = journal_path_of(&h, &def);
    let j: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&jp).unwrap()).unwrap();
    let backup = PathBuf::from(j["files"][0]["backup_path"].as_str().expect("a backup"));
    std::fs::remove_file(&backup).unwrap();
    assert!(
        restore(&h.ctx, &def, &StoreId::steam()).is_err(),
        "restore without its backup succeeded"
    );
    assert!(jp.exists(), "journal deleted");
    assert!(real.exists(), "real file deleted");
}

#[test]
fn probe_garbage_journal_refuses_swap() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let real = h
        .local_dir()
        .join("Skyrim Special Edition")
        .join("Plugins.txt");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, "original\n").unwrap();
    let jp = journal_path_of(&h, &def);
    std::fs::create_dir_all(jp.parent().unwrap()).unwrap();
    std::fs::write(&jp, b"{ not json").unwrap();
    assert!(swap_in(&h.ctx, "probe-b", &def, &StoreId::steam(), &h.running_from).is_err());
    assert_eq!(std::fs::read_to_string(&real).unwrap(), "original\n");
}

#[test]
fn probe_garbage_journal_is_an_error_not_none() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let jp = journal_path_of(&h, &def);
    std::fs::create_dir_all(jp.parent().unwrap()).unwrap();
    std::fs::write(&jp, b"{ not json").unwrap();
    let state = status(&h.ctx, &def.id, &StoreId::steam());
    assert!(
        state.is_err(),
        "an unreadable journal must be an error state, not 'no session'"
    );
}

#[test]
fn a_refused_restore_leaves_another_launchs_starting_mark_alone() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let real = h
        .local_dir()
        .join("Skyrim Special Edition")
        .join("Plugins.txt");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(
        &real,
        "original
",
    )
    .unwrap();
    let copy = h.instance_dir("mark-a").join("user").join("Plugins.txt");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(
        &copy,
        "instance
",
    )
    .unwrap();
    swap_in(&h.ctx, "mark-a", &def, &StoreId::steam(), &h.running_from).unwrap();

    // A helper process is still running from the session, so restore refuses.
    let journal_path = journal_path_of(&h, &def);
    let mut journal: Journal =
        serde_json::from_str(&std::fs::read_to_string(&journal_path).unwrap()).unwrap();
    let launch_id = journal
        .launch_id
        .clone()
        .expect("swap_in records the launch that swapped the files in");
    journal.processes = vec![process_identity::capture_self().unwrap()];
    journal.starting_launcher = process_identity::capture_self();
    std::fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

    assert!(restore(&h.ctx, &def, &StoreId::steam()).is_err());
    assert!(
        status(&h.ctx, &def.id, &StoreId::steam())
            .unwrap()
            .unwrap()
            .running
    );

    // The helper is gone. A restore from the same process is still a different launch, so it must
    // not clear the launch's own starting mark: only the launch that swapped the files in may.
    let mut after: Journal =
        serde_json::from_str(&std::fs::read_to_string(&journal_path).unwrap()).unwrap();
    after.processes.clear();
    std::fs::write(&journal_path, serde_json::to_vec(&after).unwrap()).unwrap();
    assert!(
        status(&h.ctx, &def.id, &StoreId::steam())
            .unwrap()
            .unwrap()
            .running,
        "a restore from another launch cleared this launch's starting mark"
    );

    finish_starting_launch(&h.ctx, &def.id, &StoreId::steam(), &launch_id).unwrap();
    assert!(
        !status(&h.ctx, &def.id, &StoreId::steam())
            .unwrap()
            .unwrap()
            .running,
        "the launch that swapped the files in could not give up its own start"
    );
}

#[test]
fn a_hash_mismatch_names_the_real_file_and_its_backup() {
    use sha2::{Digest, Sha256};

    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let real = h
        .local_dir()
        .join("Skyrim Special Edition")
        .join("Plugins.txt");
    let copy = h
        .instance_dir("mismatch-a")
        .join("user")
        .join("Plugins.txt");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(
        &real,
        "the session's bytes
",
    )
    .unwrap();
    // The instance's copy still holds exactly what the session wrote, so only the real file
    // changed: the restore reaches the backup and reports its hash mismatch by name.
    std::fs::write(
        &copy,
        "the instance's bytes
",
    )
    .unwrap();
    let backup_dir = h
        .ctx
        .paths
        .user_files_backup_dir(def.id.as_str(), StoreId::steam().as_str());
    std::fs::create_dir_all(&backup_dir).unwrap();
    let backup = backup_dir.join("0");
    std::fs::write(&backup, "torn").unwrap();
    let sha = |b: &[u8]| format!("{:x}", Sha256::digest(b));
    let journal = Journal {
        envelope: agora_core::game_user_files::new_envelope(
            &def.id,
            &StoreId::steam(),
            agora_core::game_user_files::SessionState::Swapped,
        )
        .unwrap(),
        game: def.id.clone(),
        store: StoreId::steam(),
        instance_id: "mismatch-a".to_string(),
        created_at: "2026-11-01T00:00:00Z".to_string(),
        running_from: h.running_from.clone(),
        processes: Vec::new(),
        process_groups: Vec::new(),
        starting_launcher: None,
        launch_id: None,
        spawning: false,
        files: vec![JournaledFile {
            real_path: real.clone(),
            instance_path: RelPath::new("user/Plugins.txt").unwrap(),
            instance_copy_path: copy.clone(),
            existed: true,
            backup_path: Some(backup.clone()),
            original_sha256: Some(sha(b"the player's original
")),
            written_sha256: sha(b"the instance's bytes
"),
            swapped: true,
            state: Some(agora_core::game_user_files::FileState::Swapped),
            restored: false,
            // The production writer records where the real path resolves.
            real_resolved_path: std::fs::canonicalize(&real).ok(),
            created: false,
            created_identity: None,
            backup_identity: None,
            temp_backup_path: None,
            temp_backup_identity: None,
        }],
    };
    let journal_path = journal_path_of(&h, &def);
    std::fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

    let error = restore(&h.ctx, &def, &StoreId::steam())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Plugins.txt"),
        "the error does not name the real file: {error}"
    );
    assert!(
        error.contains(&backup.display().to_string()),
        "the error does not name the backup: {error}"
    );
}

#[test]
fn probe_restore_without_a_session_is_harmless() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();
    let r = restore(&h.ctx, &def, &StoreId::steam());
    // Either Ok with nothing restored or a clear "nothing to restore"; never a panic.
    let _ = r;
}

#[test]
fn a_failed_swap_whose_restore_fails_does_not_strand_the_starting_mark() {
    let h = TestHarness::new();
    let def = test_skyrim_definition();

    // A directory where the player's file should be fails the swap on read. It fails the
    // restore's read too, so `swap_in` returns an error and deliberately keeps the journal.
    let real = h
        .local_dir()
        .join("Skyrim Special Edition")
        .join("Plugins.txt");
    std::fs::create_dir_all(&real).unwrap();
    let copy = h
        .instance_dir("stranded-mark")
        .join("user")
        .join("Plugins.txt");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, "instance\n").unwrap();

    let error = swap_in(
        &h.ctx,
        "stranded-mark",
        &def,
        &StoreId::steam(),
        &h.running_from,
    )
    .expect_err("a directory where a file is expected fails the swap and its restore");
    assert!(
        error.to_string().contains("kept"),
        "the journal should be kept for recovery: {error}"
    );

    let journal_path = journal_path_of(&h, &def);
    assert!(journal_path.exists(), "the journal was not kept");
    let journal: Journal =
        serde_json::from_str(&std::fs::read_to_string(&journal_path).unwrap()).unwrap();
    assert!(
        journal.starting_launcher.is_none(),
        "a failed swap stranded the starting mark, so the session looks running forever: {error}"
    );
    assert!(
        !status(&h.ctx, &def.id, &StoreId::steam())
            .unwrap()
            .unwrap()
            .running,
        "a launch that never spawned still looks running"
    );
    assert!(
        restore(&h.ctx, &def, &StoreId::steam()).is_err(),
        "recovery must still report the file it cannot read, not be blocked by the mark"
    );
}
