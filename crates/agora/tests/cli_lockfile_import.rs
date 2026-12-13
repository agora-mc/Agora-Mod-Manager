//! `agora lockfile import`: restore an instance so it matches a lockfile.
//!
//! Every fixture is local. Two instances are a manifest plus a row in the local
//! database, and the jars a restore needs are seeded into the data root's
//! download cache, so a restore that would fetch them finds them already there
//! and nothing here reaches the network. The transaction itself is the
//! Minecraft package's `lockfile_service`, the same one the desktop command
//! runs; these tests check what the CLI reports and what it leaves behind.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const AGORA_BIN: &str = env!("CARGO_BIN_EXE_agora");
const CLI_TIMEOUT: Duration = Duration::from_secs(120);
const MINECRAFT: &str = "1.21";
const LOADER: &str = "fabric";
const LOADER_VERSION: &str = "0.16.0";

// ---------------------------------------------------------------------------
// Running the CLI
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn temp_data_dir() -> (TempDir, PathBuf) {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "agora-cli-lockfile-import-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&path).expect("failed to create temp dir");
    (TempDir { path: path.clone() }, path)
}

fn run_agora(data_dir: &Path, args: &[&str]) -> std::process::Output {
    let mut child = Command::new(AGORA_BIN)
        .arg("--data-dir")
        .arg(data_dir)
        .args(args)
        .env_remove("AGORA_TEST_MSA_CREDENTIALS_JSON")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run agora");
    let deadline = Instant::now() + CLI_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                panic!("agora command timed out: {args:?}");
            }
            Err(error) => panic!("failed while waiting for agora {args:?}: {error}"),
        }
    }
    child.wait_with_output().expect("collect agora output")
}

fn stdout_of(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        stdout_of(output),
        stderr_of(output)
    );
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// One artifact a fixture instance holds: its file name, its bytes, and where
/// the lockfile says a copy can be fetched from.
struct Artifact {
    filename: &'static str,
    body: &'static [u8],
    source_url: &'static str,
}

fn instance_dir(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("instances").join(id)
}

/// A data root holding one Minecraft instance: its files, its manifest entry
/// for each file, and its row in the local database.
fn create_instance(data_dir: &Path, id: &str, artifacts: &[Artifact]) {
    let db_path = data_dir.join("local_state.db");
    if !db_path.exists() {
        agora_core::db::init_local_state_db(&db_path).unwrap();
    }
    let dir = instance_dir(data_dir, id);
    std::fs::create_dir_all(dir.join("mods")).unwrap();
    for artifact in artifacts {
        std::fs::write(dir.join("mods").join(artifact.filename), artifact.body).unwrap();
    }
    let entry = |artifact: &Artifact| {
        serde_json::json!({
            "filename": artifact.filename,
            "source": "manual",
            "version": "1.0",
            "sha256": agora_game_minecraft::hash::sha256_hex(artifact.body),
            "installed_at": "2024-01-01T00:00:00Z",
            "java_packages": [],
            "modrinth_id": null,
            "registry_id": null,
            "mod_jar_id": null,
            "provided_mod_ids": [],
            "enabled": true,
            "content_type": "mod",
            "depends_on": [],
            "optional_deps": [],
            "incompatible_deps": [],
            "source_url": format!("{}/{filename}", artifact.source_url, filename = artifact.filename),
        })
    };
    let manifest = serde_json::json!({
        "instance_id": id,
        "name": id,
        "minecraft_version": MINECRAFT,
        "loader": LOADER,
        "loader_version": LOADER_VERSION,
        "is_locked": false,
        "mods": artifacts.iter().map(entry).collect::<Vec<_>>(),
        "resourcepacks": [],
        "shaders": [],
        "datapacks": [],
        "worlds": [],
        "user_preferences": {},
    });
    std::fs::write(
        dir.join("instance_manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    agora_core::db::upsert_instance(
        &conn,
        "minecraft",
        &agora_core::models::InstanceRow {
            instance_id: id.to_string(),
            name: id.to_string(),
            minecraft_version: MINECRAFT.to_string(),
            loader: LOADER.into(),
            loader_version: LOADER_VERSION.into(),
            is_modpack: false,
            is_locked: false,
            last_launched_at: None,
            jvm_memory_mb: 4096,
            jvm_memory_mode: "manual".into(),
            jvm_gc: "g1gc".into(),
            jvm_custom_args: String::new(),
            jvm_always_pre_touch: true,
            created_at: chrono::Utc::now().to_rfc3339(),
            java_path: None,
            java_incompatible_override: false,
            icon_path: None,
            launch_mode_override: "auto".into(),
            import_source: None,
            total_play_ms: 0,
        },
    )
    .unwrap();
}

/// Put the bytes a restore needs where the install pipeline looks for an
/// already-downloaded file, so the restore never has to fetch them.
fn seed_download_cache(data_dir: &Path, artifacts: &[Artifact]) {
    let blobs = agora_game_minecraft::mod_cache::ModCache::new(
        data_dir.join("download-cache").join("blobs"),
    );
    for artifact in artifacts {
        blobs.store_bytes(artifact.body, artifact.filename).unwrap();
    }
}

/// Export a lockfile with the CLI, the way a person would.
fn export_lockfile(data_dir: &Path, instance: &str, out: &Path) {
    let output = run_agora(
        data_dir,
        &[
            "lockfile",
            "export",
            instance,
            "--out",
            &out.to_string_lossy(),
        ],
    );
    assert_success(&output);
}

fn read_manifest(data_dir: &Path, id: &str) -> agora_core::models::InstanceManifest {
    agora_core::helpers::read_manifest(&instance_dir(data_dir, id).join("instance_manifest.json"))
        .expect("the instance manifest must be readable")
}

fn manifest_mod<'a>(
    manifest: &'a agora_core::models::InstanceManifest,
    filename: &str,
) -> &'a agora_core::models::InstalledMod {
    manifest
        .mods
        .iter()
        .find(|entry| entry.filename == filename)
        .unwrap_or_else(|| panic!("{filename} is missing from the manifest"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

const SODIUM: Artifact = Artifact {
    filename: "sodium.jar",
    body: b"the sodium fixture jar",
    source_url: "https://example.invalid/fixtures",
};

const LITHIUM: Artifact = Artifact {
    filename: "lithium.jar",
    body: b"the lithium fixture jar",
    source_url: "https://example.invalid/fixtures",
};

#[test]
fn lockfile_import_restores_a_fresh_instance() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "source", &[SODIUM, LITHIUM]);
    create_instance(&data_dir, "target", &[]);
    let lockfile = data_dir.join("source.lock.json");
    export_lockfile(&data_dir, "source", &lockfile);

    // A jar the lockfile names can be fetched from somewhere, so the restore
    // has it without the network.
    seed_download_cache(&data_dir, &[SODIUM, LITHIUM]);

    let output = run_agora(
        &data_dir,
        &["lockfile", "import", &lockfile.to_string_lossy(), "target"],
    );
    assert_success(&output);
    let stdout = stdout_of(&output);
    for name in [SODIUM.filename, LITHIUM.filename] {
        assert!(
            stdout.contains(name),
            "the restore must say it installed {name}:\n{stdout}"
        );
    }

    for artifact in [SODIUM, LITHIUM] {
        let restored = instance_dir(&data_dir, "target")
            .join("mods")
            .join(artifact.filename);
        let bytes = std::fs::read(&restored)
            .unwrap_or_else(|error| panic!("{} was not restored: {error}", restored.display()));
        assert_eq!(bytes, artifact.body, "restored bytes differ");
        let manifest = read_manifest(&data_dir, "target");
        let entry = manifest_mod(&manifest, artifact.filename);
        assert_eq!(
            entry.sha256,
            agora_game_minecraft::hash::sha256_hex(artifact.body),
            "the manifest must record the hash of what was restored"
        );
        assert!(
            entry.enabled,
            "an artifact the lockfile keeps on must be enabled"
        );
    }

    // The restore snapshotted first, so it can be undone.
    let snapshots = instance_dir(&data_dir, "target").join(".agora_snapshots");
    assert!(
        std::fs::read_dir(&snapshots)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false),
        "a restore must leave a recovery snapshot at {}",
        snapshots.display()
    );
}

#[test]
fn lockfile_import_refuses_an_artifact_the_source_cannot_provide() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "source", &[SODIUM, LITHIUM]);
    create_instance(&data_dir, "target", &[]);
    let lockfile_path = data_dir.join("source.lock.json");
    export_lockfile(&data_dir, "source", &lockfile_path);

    // The lockfile now pins bytes no source has, so the restore cannot verify
    // what it would install.
    let mut lockfile: agora_game_minecraft::lockfile::InstanceLockfile =
        serde_json::from_slice(&std::fs::read(&lockfile_path).unwrap()).unwrap();
    lockfile.artifacts[0].sha256 = "00".repeat(32);
    lockfile.content_hash = lockfile.recompute_content_hash().unwrap();
    std::fs::write(
        &lockfile_path,
        lockfile.to_pretty_json().unwrap().as_bytes(),
    )
    .unwrap();
    let unpinned = lockfile.artifacts[0].filename.clone();
    seed_download_cache(&data_dir, &[SODIUM, LITHIUM]);

    let output = run_agora(
        &data_dir,
        &[
            "lockfile",
            "import",
            &lockfile_path.to_string_lossy(),
            "target",
        ],
    );
    assert!(
        !output.status.success(),
        "a restore that cannot verify a file must fail\nstdout:\n{}",
        stdout_of(&output)
    );
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains(&unpinned),
        "the failure must name the file it could not restore:\n{stderr}"
    );

    // Nothing was written: no content, and the manifest is still empty.
    let mods = std::fs::read_dir(instance_dir(&data_dir, "target").join("mods")).unwrap();
    assert_eq!(
        mods.count(),
        0,
        "a failed restore must leave the instance's content alone"
    );
    assert!(
        read_manifest(&data_dir, "target").mods.is_empty(),
        "a failed restore must not record anything"
    );
}

#[test]
fn lockfile_import_says_so_when_the_instance_already_matches() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "source", &[SODIUM, LITHIUM]);
    create_instance(&data_dir, "target", &[SODIUM, LITHIUM]);
    let lockfile = data_dir.join("source.lock.json");
    export_lockfile(&data_dir, "source", &lockfile);
    seed_download_cache(&data_dir, &[SODIUM, LITHIUM]);
    let before = read_manifest(&data_dir, "target");

    let output = run_agora(
        &data_dir,
        &["lockfile", "import", &lockfile.to_string_lossy(), "target"],
    );
    assert_success(&output);
    let stdout = stdout_of(&output);
    assert!(
        stdout.contains("already matches"),
        "an instance that already matches must be reported as such:\n{stdout}"
    );
    assert!(
        !stdout.contains("Installed"),
        "nothing was installed, so nothing must be listed as installed:\n{stdout}"
    );
    for artifact in [SODIUM, LITHIUM] {
        let path = instance_dir(&data_dir, "target")
            .join("mods")
            .join(artifact.filename);
        assert_eq!(std::fs::read(path).unwrap(), artifact.body);
    }
    let after = read_manifest(&data_dir, "target");
    assert_eq!(
        serde_json::to_value(&after.mods).unwrap(),
        serde_json::to_value(&before.mods).unwrap(),
        "an instance already in sync must keep every entry as it was"
    );
    assert_eq!(after.is_locked, before.is_locked);
    assert_eq!(after.user_preferences, before.user_preferences);
}
