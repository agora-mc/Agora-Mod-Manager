//! `agora pack list|add|update|remove|detach`: the pack merge adapter (MASTER_SPEC 34.7).
//!
//! Every fixture is built here: an instance is a manifest plus a row in the local
//! database, and a pack archive is a real .mrpack zip with its files embedded, so
//! nothing here reaches the network. The merge itself is the Minecraft package's
//! planner and staged apply; these tests only check what the CLI asks it for and
//! what it reports.

use std::collections::BTreeMap;
use std::io::Write;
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
    // Claim a folder no one has: nextest runs each test in its own process with the counter at 0,
    // and Windows reuses process ids, so a folder an earlier test failed to delete can carry the
    // same name. Reusing it handed one test another's leftover instance.
    let path = loop {
        let candidate = std::env::temp_dir().join(format!(
            "agora-cli-pack-merge-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::create_dir(&candidate) {
            Ok(()) => break candidate,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("failed to create temp dir: {e}"),
        }
    };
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

fn run_agora_json(data_dir: &Path, args: &[&str]) -> std::process::Output {
    let mut full: Vec<&str> = vec!["--json"];
    full.extend_from_slice(args);
    run_agora(data_dir, &full)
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

fn parse_json(output: &std::process::Output) -> serde_json::Value {
    let stdout = stdout_of(output);
    serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!("stdout must be one JSON object: {error}\nstdout:\n{stdout}")
    })
}

/// The member a change added: the last one `pack list` reports.
fn last_member(listed: &serde_json::Value) -> String {
    listed["members"]
        .as_array()
        .expect("members array")
        .last()
        .expect("at least one member")
        .get("member_id")
        .and_then(|id| id.as_str())
        .expect("a member id")
        .to_string()
}

// ---------------------------------------------------------------------------
// Instances
// ---------------------------------------------------------------------------

/// One installed file, as the instance's manifest records it.
struct Installed {
    /// Path inside the instance, e.g. `mods/sodium.jar` or `config/mine.toml`.
    file: String,
    body: Vec<u8>,
    /// `mod_jar_id`, which is what a look-alike question is about.
    jar_id: Option<String>,
    /// The Modrinth project this was installed from, if any.
    modrinth_id: Option<String>,
    /// Full ids of the mods this one requires.
    depends_on: Vec<String>,
}

fn installed(file: &str, body: &str) -> Installed {
    Installed {
        file: file.into(),
        body: body.as_bytes().to_vec(),
        jar_id: None,
        modrinth_id: None,
        depends_on: Vec::new(),
    }
}

/// A data root holding one Minecraft instance, its row, and its files.
///
/// Files under `mods/` also get a manifest entry, because that is what makes
/// them content the planner reasons about; a config the player edited is just a
/// file on disk, with no entry at all.
fn create_instance(data_dir: &Path, id: &str, files: &[Installed]) {
    let db_path = data_dir.join("local_state.db");
    if !db_path.exists() {
        agora_core::db::init_local_state_db(&db_path).unwrap();
    }
    let instance_dir = data_dir.join("instances").join(id);
    std::fs::create_dir_all(instance_dir.join("mods")).unwrap();
    for file in files {
        let path = instance_dir.join(&file.file);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, &file.body).unwrap();
    }
    let entry = |file: &Installed| {
        serde_json::json!({
            // A manifest entry keeps the file name, not its folder: the folder
            // comes from the content type.
            "filename": file.file.rsplit('/').next().unwrap(),
            "source": "manual",
            "version": null,
            "sha256": agora_game_minecraft::hash::sha256_hex(&file.body),
            "installed_at": "2024-01-01T00:00:00Z",
            "java_packages": [],
            "modrinth_id": file.modrinth_id,
            "registry_id": null,
            "mod_jar_id": file.jar_id,
            "provided_mod_ids": [],
            "enabled": true,
            "content_type": "mod",
            "depends_on": file.depends_on,
            "optional_deps": [],
            "incompatible_deps": [],
            "source_url": null,
        })
    };
    let manifest = serde_json::json!({
        "instance_id": id,
        "name": id,
        "minecraft_version": MINECRAFT,
        "loader": LOADER,
        "loader_version": LOADER_VERSION,
        "is_locked": false,
        "mods": files
            .iter()
            .filter(|file| file.file.starts_with("mods/"))
            .map(entry)
            .collect::<Vec<_>>(),
        "resourcepacks": [],
        "shaders": [],
        "datapacks": [],
        "worlds": [],
        "user_preferences": {},
    });
    std::fs::write(
        instance_dir.join("instance_manifest.json"),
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

/// Make an instance look like one a pack created: the import path records the
/// pack as its Base member in the sidecar, with its own member id, and it is the
/// only way a base comes about (MASTER_SPEC 34.4, owner decision 2026-12-04).
fn as_pack_created_instance(data_dir: &Path, id: &str, pack_name: &str, file: &str) {
    let instance_dir = instance_dir(data_dir, id);
    let manifest_path = instance_dir.join("instance_manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    let origin: agora_core::models::PackOrigin = serde_json::from_value(serde_json::json!({
        "platform": "modrinth",
        "pack_name": pack_name,
        "pack_minecraft_version": MINECRAFT,
        "pack_loader": LOADER,
        "pack_loader_version": LOADER_VERSION,
        "installed_at": "2024-01-01T00:00:00Z",
    }))
    .unwrap();
    manifest["pack_origin"] = serde_json::to_value(&origin).unwrap();
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let bytes = std::fs::read(instance_dir.join(file)).unwrap();
    let mut state = agora_core::pack_state::PackState::default();
    state.set_base(
        &origin,
        vec![agora_core::pack_state::BaselineFile {
            path: file.into(),
            sha256: agora_game_minecraft::hash::sha256_hex(&bytes),
            size: bytes.len() as u64,
            project: None,
            provider: None,
            version_id: None,
        }],
        None,
    );
    agora_core::pack_state::write_unpublished(&instance_dir, &state).unwrap();
}

/// Make an instance look like one a pack made before `agora-packs.json`
/// existed: a `pack_origin` in the manifest and a baseline in the database, and
/// no sidecar file.
fn as_legacy_pack(data_dir: &Path, id: &str, files: &[&str]) {
    let instance_dir = data_dir.join("instances").join(id);
    let manifest_path = instance_dir.join("instance_manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["pack_origin"] = serde_json::json!({
        "platform": "modrinth",
        "pack_name": "Legacy Pack",
        "project_id": "legacypack",
        "version_id": "legacy-version",
        "version_number": "1.0.0",
        "installed_at": "2024-01-01T00:00:00Z",
    });
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let rows: Vec<agora_core::db::InstancePackFile> = files
        .iter()
        .map(|file| agora_core::db::InstancePackFile {
            relative_path: (*file).to_string(),
            sha256: agora_game_minecraft::hash::sha256_hex(
                &std::fs::read(instance_dir.join(file)).unwrap(),
            ),
            size: std::fs::metadata(instance_dir.join(file)).unwrap().len(),
        })
        .collect();
    let conn = rusqlite::Connection::open(data_dir.join("local_state.db")).unwrap();
    agora_core::db::replace_instance_pack_files(&conn, id, &rows).unwrap();
}

fn instance_dir(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("instances").join(id)
}

/// Every file under the instance folder with its SHA-256, so a command that
/// must not write is caught writing.
fn folder_snapshot(dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(
                relative,
                agora_game_minecraft::hash::sha256_hex(&std::fs::read(&path).unwrap()),
            );
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Pack archives
// ---------------------------------------------------------------------------

/// One file a pack ships, with the project id its download URL names.
struct PackFile {
    path: String,
    bytes: Vec<u8>,
    project: Option<String>,
}

fn pack_file(path: &str, bytes: &[u8], project: Option<&str>) -> PackFile {
    PackFile {
        path: path.into(),
        bytes: bytes.to_vec(),
        project: project.map(str::to_string),
    }
}

/// A minimal Fabric jar carrying only `fabric.mod.json`, which is where a mod's
/// own id comes from.
fn fabric_jar(id: &str, version: &str) -> Vec<u8> {
    use zip::write::SimpleFileOptions;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file("fabric.mod.json", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(
        serde_json::json!({ "schemaVersion": 1, "id": id, "version": version })
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    zip.finish().unwrap().into_inner()
}

/// A Fabric jar that also declares what it `breaks`, which is where a review's
/// declared incompatibilities come from.
fn fabric_jar_breaking(id: &str, version: &str, breaks: &[(&str, &str)]) -> Vec<u8> {
    use zip::write::SimpleFileOptions;
    let breaks: serde_json::Map<String, serde_json::Value> = breaks
        .iter()
        .map(|(id, range)| ((*id).to_string(), serde_json::json!(range)))
        .collect();
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file("fabric.mod.json", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(
        serde_json::json!({
            "schemaVersion": 1,
            "id": id,
            "version": version,
            "breaks": breaks,
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    zip.finish().unwrap().into_inner()
}

/// A real .mrpack whose listed files are embedded in the archive, so staging
/// never needs the network. Pins match [`create_instance`]'s runtime exactly.
fn build_mrpack(dir: &Path, name: &str, files: &[PackFile]) -> PathBuf {
    build_pinned_mrpack(dir, name, files, MINECRAFT, "fabric-loader")
}

fn build_pinned_mrpack(
    dir: &Path,
    name: &str,
    files: &[PackFile],
    minecraft: &str,
    loader_key: &str,
) -> PathBuf {
    use zip::write::SimpleFileOptions;
    let path = dir.join(format!("{name}.mrpack"));
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    let options = SimpleFileOptions::default();
    let index_files: Vec<serde_json::Value> = files
        .iter()
        .map(|file| {
            let download = match &file.project {
                Some(project) => format!(
                    "https://cdn.modrinth.com/data/{project}/versions/{name}/{}",
                    file.path.rsplit('/').next().unwrap()
                ),
                None => format!("https://example.invalid/{name}/{}", file.path),
            };
            serde_json::json!({
                "path": file.path,
                "hashes": {
                    "sha1": agora_game_minecraft::hash::sha1_hex(&file.bytes),
                    "sha512": agora_game_minecraft::hash::sha512_hex(&file.bytes),
                },
                "downloads": [download],
            })
        })
        .collect();
    let index = serde_json::json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": "2.0.0",
        "name": name,
        "dependencies": { "minecraft": minecraft, (loader_key): LOADER_VERSION },
        "files": index_files,
    });
    zip.start_file("modrinth.index.json", options).unwrap();
    zip.write_all(serde_json::to_string_pretty(&index).unwrap().as_bytes())
        .unwrap();
    for file in files {
        zip.start_file(&file.path, options).unwrap();
        zip.write_all(&file.bytes).unwrap();
    }
    zip.finish().unwrap();
    path
}

fn arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

#[test]
fn pack_list_shows_a_legacy_base_member_without_writing_the_sidecar() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "legacy",
        &[installed("mods/sodium.jar", "sodium")],
    );
    as_legacy_pack(&data_dir, "legacy", &["mods/sodium.jar"]);
    let before = folder_snapshot(&instance_dir(&data_dir, "legacy"));

    let output = run_agora(&data_dir, &["pack", "list", "legacy"]);
    assert_success(&output);
    let stdout = stdout_of(&output);
    assert!(stdout.contains("base"), "{stdout}");
    assert!(stdout.contains("Legacy Pack"), "{stdout}");
    assert!(stdout.contains("modrinth"), "{stdout}");
    assert!(stdout.contains("legacypack"), "{stdout}");
    assert_eq!(
        before,
        folder_snapshot(&instance_dir(&data_dir, "legacy")),
        "reading the pack state must write nothing"
    );
    assert!(!sidecar_path(&data_dir, "legacy").exists());

    let json = parse_json(&run_agora_json(&data_dir, &["pack", "list", "legacy"]));
    let members = json["members"].as_array().expect("members array");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["role"], "base");
    assert_eq!(members[0]["member_id"], "base");
    assert_eq!(members[0]["source"]["display_name"], "Legacy Pack");
    assert_eq!(members[0]["source"]["provider"], "modrinth");
    assert_eq!(members[0]["baseline"].as_array().unwrap().len(), 1);
    assert_eq!(json["legacy"], true);
}

fn sidecar_path(data_dir: &Path, id: &str) -> PathBuf {
    instance_dir(data_dir, id).join("agora-packs.json")
}

#[test]
fn pack_list_shows_the_base_and_a_merged_member() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "two", &[installed("mods/sodium.jar", "sodium")]);
    as_legacy_pack(&data_dir, "two", &["mods/sodium.jar"]);
    let kit = build_mrpack(
        &data_dir,
        "optimisation-kit",
        &[
            pack_file("config/perf.toml", b"fast = true", None),
            pack_file("mods/krypton.jar", b"krypton", Some("krypton")),
        ],
    );
    let added = run_agora(
        &data_dir,
        &["pack", "add", "two", &arg(&kit), "--yes", "--allow-broken"],
    );
    assert_success(&added);

    let json = parse_json(&run_agora_json(&data_dir, &["pack", "list", "two"]));
    let members = json["members"].as_array().expect("members array");
    assert_eq!(members.len(), 2, "{json}");
    assert_eq!(members[0]["role"], "base");
    assert_eq!(members[1]["role"], "merged");
    assert_eq!(members[1]["source"]["display_name"], "optimisation-kit");
    assert_eq!(members[1]["pins"]["minecraft"], MINECRAFT);
    assert_eq!(json["legacy"], false, "the add wrote the sidecar");

    let stdout = stdout_of(&run_agora(&data_dir, &["pack", "list", "two"]));
    assert!(stdout.contains("merged"), "{stdout}");
    assert!(stdout.contains("optimisation-kit"), "{stdout}");
}

#[test]
fn pack_list_refuses_an_unknown_instance() {
    let (_tmp, data_dir) = temp_data_dir();
    let output = run_agora(&data_dir, &["pack", "list", "no-such-instance"]);
    assert!(!output.status.success());
    assert!(
        stderr_of(&output).contains("not found"),
        "{}",
        stderr_of(&output)
    );
}

// ---------------------------------------------------------------------------
// add
// ---------------------------------------------------------------------------

#[test]
fn pack_add_dry_run_changes_nothing() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "dry", &[installed("mods/sodium.jar", "sodium")]);
    let kit = build_mrpack(
        &data_dir,
        "dry-kit",
        &[pack_file("config/dry.toml", b"dry = true", None)],
    );
    let before = folder_snapshot(&instance_dir(&data_dir, "dry"));

    let output = run_agora(&data_dir, &["pack", "add", "dry", &arg(&kit), "--dry-run"]);
    assert_success(&output);
    let stdout = stdout_of(&output);
    assert!(stdout.contains("dry-kit"), "{stdout}");
    assert!(stdout.contains("dry-run"), "{stdout}");
    assert_eq!(
        before,
        folder_snapshot(&instance_dir(&data_dir, "dry")),
        "--dry-run must not touch the instance folder"
    );
}

#[test]
fn pack_add_then_remove_restores_the_instance() {
    assert_pack_round_trip(None);
}

#[test]
fn pack_add_then_remove_keeps_an_edit_after_the_merge() {
    assert_pack_round_trip(Some(b"edit after merge"));
}

fn assert_pack_round_trip(edit: Option<&[u8]>) {
    const ID: &str = "round";
    const JAR: &str = "mods/sodium.jar";
    const CONFIG: &str = "config/mine.toml";
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        ID,
        &[installed(JAR, "sodium"), installed(CONFIG, "mine = true")],
    );
    let base = build_mrpack(
        &data_dir,
        "round-base",
        &[pack_file("config/base.toml", b"base", None)],
    );
    assert_success(&run_agora(
        &data_dir,
        &["pack", "add", ID, &arg(&base), "--yes"],
    ));
    let dir = instance_dir(&data_dir, ID);
    let live_files = || {
        let mut files = folder_snapshot(&dir);
        files.retain(|path, _| {
            path != "instance_manifest.json" && !path.starts_with(".agora_snapshots/")
        });
        files
    };
    let manifest = || {
        let path = dir.join("instance_manifest.json");
        serde_json::to_value(agora_core::helpers::read_manifest(&path).unwrap()).unwrap()
    };
    let row = || {
        let conn = rusqlite::Connection::open(data_dir.join("local_state.db")).unwrap();
        let row = agora_core::db::get_instance(&conn, ID).unwrap().unwrap();
        serde_json::to_value(row).unwrap()
    };
    let mut expected_files = live_files();
    let expected_manifest = manifest();
    let expected_row = row();
    assert_eq!(
        manifest_entry(&data_dir, ID, "sodium.jar")["pack_managed"],
        false
    );
    let kit = build_mrpack(
        &data_dir,
        "round-kit",
        &[
            pack_file(JAR, b"sodium", None),
            pack_file(CONFIG, b"theirs = true", None),
            pack_file("config/extra.toml", b"extra = true", None),
        ],
    );

    let added = run_agora(
        &data_dir,
        &["pack", "add", ID, &arg(&kit), "--yes", "--take-pack-files"],
    );
    assert_success(&added);
    assert_eq!(std::fs::read(dir.join(CONFIG)).unwrap(), b"theirs = true");
    assert_eq!(
        manifest_entry(&data_dir, ID, "sodium.jar")["pack_managed"],
        true
    );
    let original_hash = agora_game_minecraft::hash::sha256_hex(b"mine = true");
    assert_eq!(
        std::fs::read(dir.join(".agora-displaced").join(original_hash)).unwrap(),
        b"mine = true"
    );
    if let Some(edit) = edit {
        std::fs::write(dir.join(CONFIG), edit).unwrap();
        expected_files.insert(CONFIG.into(), agora_game_minecraft::hash::sha256_hex(edit));
    }
    let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", ID]));
    let members = listed["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(members[1]["role"], "merged");
    assert!(members[1]["baseline"]
        .as_array()
        .unwrap()
        .iter()
        .any(|file| file["path"] == JAR));
    let member = last_member(&listed);

    let removed = run_agora(&data_dir, &["pack", "remove", ID, &member, "--yes"]);
    assert_success(&removed);
    assert_eq!(live_files(), expected_files);
    assert_eq!(manifest(), expected_manifest);
    assert_eq!(row(), expected_row);
}

/// One manifest entry, as the instance records it.
fn manifest_entry(data_dir: &Path, id: &str, file: &str) -> serde_json::Value {
    let path = instance_dir(data_dir, id).join("instance_manifest.json");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mods = if manifest["minecraft"]["mods"].is_array() {
        manifest["minecraft"]["mods"].clone()
    } else {
        manifest["mods"].clone()
    };
    mods.as_array()
        .expect("mods array")
        .iter()
        .find(|entry| entry["filename"] == file)
        .cloned()
        .unwrap_or_else(|| panic!("{file} is not in the manifest"))
}

// ---------------------------------------------------------------------------
// conflict defaults
// ---------------------------------------------------------------------------

/// The player installed a build of a mod by hand and the pack ships another
/// version of the same project: a version decision whose default keeps the
/// installed one.
#[test]
fn pack_add_take_pack_and_keep_installed_pick_the_right_side() {
    for take in [true, false] {
        let (_tmp, data_dir) = temp_data_dir();
        create_instance(
            &data_dir,
            "pick",
            &[Installed {
                file: "mods/demo-mine.jar".into(),
                body: b"mine".to_vec(),
                jar_id: None,
                modrinth_id: Some("demo".into()),
                depends_on: Vec::new(),
            }],
        );
        let archive = build_mrpack(
            &data_dir,
            "pick-pack",
            &[pack_file("mods/demo-pack.jar", b"pack", Some("demo"))],
        );
        let archive_arg = arg(&archive);
        let side = if take {
            "--take-pack"
        } else {
            "--keep-installed"
        };

        let reviewed = parse_json(&run_agora_json(
            &data_dir,
            &["pack", "add", "pick", &archive_arg, "--dry-run", side],
        ));
        let decision = reviewed["decisions"]
            .as_array()
            .expect("decisions")
            .iter()
            .find(|decision| decision["kind"] == "version")
            .unwrap_or_else(|| panic!("no version decision in {reviewed}"));
        let default = decision["default"].clone();
        let selected = decision["selected"].clone();
        if take {
            assert_ne!(selected, default, "--take-pack must not keep the default");
            assert_eq!(
                selected,
                serde_json::json!(agora_game_minecraft::hash::sha256_hex(b"pack")),
                "--take-pack must offer the pack's own version"
            );
        } else {
            assert_eq!(selected, default, "--keep-installed keeps the default");
        }

        assert_success(&run_agora(
            &data_dir,
            &["pack", "add", "pick", &archive_arg, "--yes", side],
        ));
        let dir = instance_dir(&data_dir, "pick");
        if take {
            assert_eq!(
                std::fs::read_to_string(dir.join("mods/demo-pack.jar")).unwrap_or_default(),
                "pack",
                "--take-pack deployed the wrong side"
            );
        } else {
            assert_eq!(
                std::fs::read_to_string(dir.join("mods/demo-mine.jar")).unwrap_or_default(),
                "mine",
                "--keep-installed deployed the wrong side"
            );
        }
    }
}

#[test]
fn pack_add_without_an_answer_to_a_look_alike_question_refuses_and_names_the_flag() {
    let (_tmp, data_dir) = temp_data_dir();
    // The player installed one build by hand; the pack ships another build of a
    // mod that claims the same jar id.
    create_instance(
        &data_dir,
        "look-alike",
        &[Installed {
            file: "mods/demo-mine.jar".into(),
            body: b"mine".to_vec(),
            jar_id: Some("demo".into()),
            modrinth_id: None,
            depends_on: Vec::new(),
        }],
    );
    let pack = build_mrpack(
        &data_dir,
        "look-alike-kit",
        &[pack_file(
            "mods/demo-pack.jar",
            &fabric_jar("demo", "2.0.0"),
            Some("beta"),
        )],
    );
    let before = folder_snapshot(&instance_dir(&data_dir, "look-alike"));

    let refused = run_agora(
        &data_dir,
        &["pack", "add", "look-alike", &arg(&pack), "--yes"],
    );
    assert!(
        !refused.status.success(),
        "an open question must refuse\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&refused),
        stderr_of(&refused)
    );
    let stderr = stderr_of(&refused);
    assert!(stderr.contains("--same-mod"), "{stderr}");
    assert!(stderr.contains("demo"), "{stderr}");
    assert_eq!(
        before,
        folder_snapshot(&instance_dir(&data_dir, "look-alike")),
        "a refused change writes nothing"
    );

    let answered = run_agora(
        &data_dir,
        &[
            "pack",
            "add",
            "look-alike",
            &arg(&pack),
            "--yes",
            "--same-mod",
            "demo=different",
        ],
    );
    assert_success(&answered);
    assert!(instance_dir(&data_dir, "look-alike")
        .join("mods/demo-pack.jar")
        .exists());
}

#[test]
fn pack_pin_mismatch_requires_an_answer_and_explains_both_flags() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "mismatch", &[]);
    let pack = build_pinned_mrpack(
        &data_dir,
        "newer-kit",
        &[pack_file("config/demo.toml", b"demo = true", None)],
        "1.21.1",
        "fabric-loader",
    );
    let before = folder_snapshot(&instance_dir(&data_dir, "mismatch"));
    let output = run_agora_json(
        &data_dir,
        &["pack", "add", "mismatch", &arg(&pack), "--yes"],
    );
    assert!(!output.status.success());
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("--migrate") && stderr.contains("pack's pins"),
        "{stderr}"
    );
    assert!(
        stderr.contains("--adapt") && stderr.contains("instance's pins"),
        "{stderr}"
    );
    let review = parse_json(&output);
    assert_eq!(review["applicable"], false);
    assert!(review["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|decision| {
            decision["kind"] == "pack_pin_mismatch" && decision["selected"].is_null()
        }));
    assert_eq!(
        before,
        folder_snapshot(&instance_dir(&data_dir, "mismatch"))
    );
}

#[test]
fn pack_pin_mismatch_adapts_config_and_persists_target_pins() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "mismatch", &[]);
    let pack = build_pinned_mrpack(
        &data_dir,
        "newer-kit",
        &[pack_file("config/demo.toml", b"demo = true", None)],
        "1.21.1",
        "fabric-loader",
    );
    let output = run_agora_json(
        &data_dir,
        &["pack", "add", "mismatch", &arg(&pack), "--adapt", "--yes"],
    );
    assert_success(&output);
    let review = parse_json(&output);
    assert!(review["issues"].as_array().unwrap().iter().any(|issue| {
        issue["kind"] == "adaptation_unknown" && issue["path"] == "config/demo.toml"
    }));
    let listed = run_agora_json(&data_dir, &["pack", "list", "mismatch"]);
    assert_success(&listed);
    let member = &parse_json(&listed)["members"][0];
    assert_eq!(member["pins"]["minecraft"], "1.21.1");
    assert_eq!(member["adapted_to"]["minecraft"], MINECRAFT);
    assert_eq!(
        std::fs::read(instance_dir(&data_dir, "mismatch").join("config/demo.toml")).unwrap(),
        b"demo = true"
    );
}

#[test]
fn pack_pin_mismatch_across_loader_families_offers_only_adapt() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "mismatch", &[]);
    let pack = build_pinned_mrpack(
        &data_dir,
        "different-loader-kit",
        &[pack_file("config/demo.toml", b"demo = true", None)],
        MINECRAFT,
        "quilt-loader",
    );
    let output = run_agora(
        &data_dir,
        &["pack", "add", "mismatch", &arg(&pack), "--yes"],
    );
    assert!(!output.status.success());
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("--adapt") && stderr.contains("loader family"),
        "{stderr}"
    );
    assert!(!stderr.contains("--migrate"), "{stderr}");
}

#[test]
fn pack_add_refuses_a_broken_plan_without_allow_broken() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "broken",
        &[Installed {
            file: "mods/needs-api.jar".into(),
            body: b"needs".to_vec(),
            jar_id: None,
            modrinth_id: None,
            depends_on: vec!["fabric-api".into()],
        }],
    );
    let kit = build_mrpack(
        &data_dir,
        "broken-kit",
        &[pack_file("config/broken.toml", b"x = 1", None)],
    );

    let refused = run_agora(&data_dir, &["pack", "add", "broken", &arg(&kit), "--yes"]);
    assert!(
        !refused.status.success(),
        "a broken plan must refuse\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&refused),
        stderr_of(&refused)
    );
    let stderr = stderr_of(&refused);
    assert!(stderr.contains("--allow-broken"), "{stderr}");
    assert!(stderr.contains("fabric-api"), "{stderr}");
    assert!(!instance_dir(&data_dir, "broken")
        .join("config/broken.toml")
        .exists());

    let applied = run_agora(
        &data_dir,
        &[
            "pack",
            "add",
            "broken",
            &arg(&kit),
            "--yes",
            "--allow-broken",
        ],
    );
    assert_success(&applied);
    assert!(instance_dir(&data_dir, "broken")
        .join("config/broken.toml")
        .exists());
}

/// Owner decision 2026-12-04: a hard break whose range holds stops the game
/// from starting, so the CLI blocks it exactly like a broken dependency and
/// needs `--allow-broken`; a version outside the range is no finding at all.
#[test]
fn pack_add_refuses_a_break_that_holds_without_allow_broken() {
    for (iris, blocked) in [("1.7.0", true), ("1.8.0-beta.3+mc1.21.1", false)] {
        let (_tmp, data_dir) = temp_data_dir();
        create_instance(&data_dir, "breaks", &[installed("mods/base.jar", "base")]);
        let sodium = fabric_jar_breaking("sodium", "0.6.0-beta.1", &[("iris", "<=1.7.3")]);
        let iris = fabric_jar("iris", iris);
        let pack = build_mrpack(
            &data_dir,
            "breaks-pack",
            &[
                pack_file("mods/sodium.jar", &sodium, None),
                pack_file("mods/iris.jar", &iris, None),
            ],
        );

        let output = run_agora(&data_dir, &["pack", "add", "breaks", &arg(&pack), "--yes"]);
        let dir = instance_dir(&data_dir, "breaks");
        if blocked {
            assert!(
                !output.status.success(),
                "a break that holds must refuse\nstdout:\n{}\nstderr:\n{}",
                stdout_of(&output),
                stderr_of(&output)
            );
            let stderr = stderr_of(&output);
            assert!(stderr.contains("--allow-broken"), "{stderr}");
            assert!(stderr.contains("declares itself incompatible"), "{stderr}");
            assert!(stderr.contains("iris"), "{stderr}");
            assert!(!dir.join("mods/iris.jar").exists());

            let applied = run_agora(
                &data_dir,
                &[
                    "pack",
                    "add",
                    "breaks",
                    &arg(&pack),
                    "--yes",
                    "--allow-broken",
                ],
            );
            assert_success(&applied);
            assert!(dir.join("mods/iris.jar").exists());
        } else {
            assert_success(&output);
            assert!(dir.join("mods/iris.jar").exists());
        }
    }
}

/// A break Agora cannot evaluate says so in its own words and never blocks: the
/// text names the break, not a missing dependency (owner decision 2026-12-04).
#[test]
fn pack_add_reports_a_break_it_cannot_check_without_blocking() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "unknown-break",
        &[installed("mods/base.jar", "base")],
    );
    let sodium = fabric_jar_breaking("sodium", "0.6.0-beta.1", &[("iris", ">1.x")]);
    let iris = fabric_jar("iris", "1.8.0-beta.3+mc1.21.1");
    let pack = build_mrpack(
        &data_dir,
        "unknown-break-pack",
        &[
            pack_file("mods/sodium.jar", &sodium, None),
            pack_file("mods/iris.jar", &iris, None),
        ],
    );

    let output = run_agora_json(
        &data_dir,
        &["pack", "add", "unknown-break", &arg(&pack), "--yes"],
    );
    assert_success(&output);
    let review = parse_json(&output);
    let issue = review["issues"]
        .as_array()
        .expect("issues")
        .iter()
        .find(|issue| issue["kind"] == "unverifiable_incompatibility")
        .unwrap_or_else(|| panic!("no unverifiable break in {review}"));
    assert_eq!(issue["incompatible"], "iris");
    assert_eq!(issue["path"], "mods/sodium.jar");
    assert_eq!(review["status"], "applied", "{review}");
    assert!(instance_dir(&data_dir, "unknown-break")
        .join("mods/iris.jar")
        .exists());
}

#[test]
fn pack_add_without_yes_prints_the_review_and_changes_nothing() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "noyes",
        &[installed("mods/sodium.jar", "sodium")],
    );
    let kit = build_mrpack(
        &data_dir,
        "noyes-kit",
        &[pack_file("config/noyes.toml", b"x = 1", None)],
    );
    let before = folder_snapshot(&instance_dir(&data_dir, "noyes"));

    let output = run_agora(&data_dir, &["pack", "add", "noyes", &arg(&kit)]);
    assert!(!output.status.success());
    assert!(
        stderr_of(&output).contains("Nothing was changed"),
        "{}",
        stderr_of(&output)
    );
    assert_eq!(before, folder_snapshot(&instance_dir(&data_dir, "noyes")));
}

// ---------------------------------------------------------------------------
// json
// ---------------------------------------------------------------------------

#[test]
fn pack_json_reports_decisions_issues_and_the_outcome() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "json",
        &[installed("config/keep.toml", "mine = true")],
    );
    let kit = build_mrpack(
        &data_dir,
        "json-kit",
        &[pack_file("config/keep.toml", b"theirs = true", None)],
    );

    let planned = parse_json(&run_agora_json(
        &data_dir,
        &["pack", "add", "json", &arg(&kit), "--dry-run"],
    ));
    assert_eq!(planned["status"], "planned");
    assert_eq!(planned["instance"], "json");
    assert_eq!(planned["applicable"], true);
    assert_eq!(planned["broken"], false);
    let decisions = planned["decisions"].as_array().expect("decisions array");
    assert!(
        decisions.iter().any(|decision| decision["kind"] == "file"),
        "{planned}"
    );
    assert!(planned["issues"].is_array(), "{planned}");
    assert!(
        planned.get("outcome").is_none(),
        "a dry run applies nothing"
    );

    let applied = parse_json(&run_agora_json(
        &data_dir,
        &["pack", "add", "json", &arg(&kit), "--yes"],
    ));
    assert_eq!(applied["status"], "applied");
    assert_eq!(applied["outcome"]["cleanupPending"], false);
    assert!(
        applied["outcome"].get("snapshotId").is_some(),
        "the outcome names the undo point: {applied}"
    );
}

/// `--no-snapshot` skips the undo point the setting asks for, for this change only; `--snapshot`
/// takes one the setting turned off. The JSON outcome says which happened.
#[test]
fn pack_snapshot_flags_answer_for_one_change() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "snap", &[installed("config/a.toml", "a = 1")]);
    let first = build_mrpack(
        &data_dir,
        "snap-first",
        &[pack_file("config/first.toml", b"x = 1", None)],
    );
    let skipped = parse_json(&run_agora_json(
        &data_dir,
        &[
            "pack",
            "add",
            "snap",
            &arg(&first),
            "--yes",
            "--no-snapshot",
        ],
    ));
    assert_eq!(skipped["status"], "applied", "{skipped}");
    assert!(skipped["outcome"]["snapshotId"].is_null(), "{skipped}");

    assert_success(&run_agora(
        &data_dir,
        &["settings", "set", "snapshot_before_pack_changes", "false"],
    ));
    let second = build_mrpack(
        &data_dir,
        "snap-second",
        &[pack_file("config/second.toml", b"y = 1", None)],
    );
    let taken = parse_json(&run_agora_json(
        &data_dir,
        &["pack", "add", "snap", &arg(&second), "--yes", "--snapshot"],
    ));
    assert_eq!(taken["status"], "applied", "{taken}");
    assert!(taken["outcome"]["snapshotId"].is_string(), "{taken}");

    let both = run_agora(
        &data_dir,
        &[
            "pack",
            "add",
            "snap",
            &arg(&second),
            "--snapshot",
            "--no-snapshot",
        ],
    );
    assert!(!both.status.success(), "the two flags conflict");
}

// ---------------------------------------------------------------------------
// remove / detach
// ---------------------------------------------------------------------------

#[test]
fn pack_remove_of_the_base_member_refuses_and_detach_keeps_the_files() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "base", &[installed("mods/sodium.jar", "sodium")]);
    as_legacy_pack(&data_dir, "base", &["mods/sodium.jar"]);

    let refused = run_agora(&data_dir, &["pack", "remove", "base", "base", "--yes"]);
    assert!(!refused.status.success());
    assert!(
        stderr_of(&refused).contains("Detach the base pack"),
        "{}",
        stderr_of(&refused)
    );
    assert!(instance_dir(&data_dir, "base")
        .join("mods/sodium.jar")
        .exists());

    let detached = run_agora(&data_dir, &["pack", "detach", "base", "base", "--yes"]);
    assert_success(&detached);
    assert!(
        instance_dir(&data_dir, "base")
            .join("mods/sodium.jar")
            .exists(),
        "detach keeps what the member installed"
    );
    let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", "base"]));
    assert_eq!(listed["members"].as_array().unwrap().len(), 0, "{listed}");
}

// ---------------------------------------------------------------------------
// --while-running
// ---------------------------------------------------------------------------

/// A game running in an instance, as the launcher records it: a runtime lease
/// naming a live process. Dropping it closes the game.
///
/// The lease is only busy while the process it names is alive, so this holds a
/// sleeper open instead of writing a lease by hand.
struct RunningGame {
    game: std::process::Child,
}

impl RunningGame {
    fn start(data_dir: &Path, instance: &str) -> Self {
        let game = if cfg!(windows) {
            Command::new("cmd.exe")
                .args(["/c", "more"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("sleeper")
        } else {
            Command::new("sleep")
                .arg("120")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("sleeper")
        };
        let ctx = agora_core::ctx::CoreContext::for_testing(data_dir.to_path_buf());
        let identity =
            agora_core::process_identity::capture(game.id()).expect("capture the game's process");
        let generation = agora_core::instance_runtime::publish_starting(&ctx.paths, instance)
            .expect("publish the starting lease");
        agora_core::instance_runtime::publish_running(&ctx.paths, instance, &generation, identity)
            .expect("publish the running lease");
        assert_eq!(
            agora_core::instance_runtime::game_activity(&ctx, instance),
            agora_core::instance_runtime::GameActivity::Running,
            "the instance must read as running before the test relies on it"
        );
        Self { game }
    }
}

impl Drop for RunningGame {
    fn drop(&mut self) {
        let _ = self.game.kill();
        let _ = self.game.wait();
    }
}

/// An instance with one merged member, made of a pack that ships `file`, and the
/// member's id.
fn instance_with_a_merged_member(data_dir: &Path, id: &str, file: &str) -> String {
    create_instance(data_dir, id, &[installed("mods/sodium.jar", "sodium")]);
    as_legacy_pack(data_dir, id, &["mods/sodium.jar"]);
    let pack = build_mrpack(
        data_dir,
        &format!("{id}-member"),
        &[pack_file(file, b"merged = true", None)],
    );
    assert_success(&run_agora(
        data_dir,
        &["pack", "add", id, &arg(&pack), "--yes"],
    ));
    assert!(
        instance_dir(data_dir, id).join(file).exists(),
        "the fixture's member must have installed {file}"
    );
    last_member(&parse_json(&run_agora_json(
        data_dir,
        &["pack", "list", id],
    )))
}

#[test]
fn pack_add_while_the_game_runs_needs_the_flag() {
    const ID: &str = "run-add";
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, ID, &[installed("mods/sodium.jar", "sodium")]);
    as_legacy_pack(&data_dir, ID, &["mods/sodium.jar"]);
    let pack = build_mrpack(
        &data_dir,
        "run-add-pack",
        &[pack_file("config/run.toml", b"run = true", None)],
    );
    let before = folder_snapshot(&instance_dir(&data_dir, ID));

    let game = RunningGame::start(&data_dir, ID);
    let refused = run_agora(&data_dir, &["pack", "add", ID, &arg(&pack), "--yes"]);
    assert!(
        !refused.status.success(),
        "an add while the game runs must be refused: {}",
        stdout_of(&refused)
    );
    let stderr = stderr_of(&refused);
    assert!(stderr.contains("still running"), "{stderr}");
    assert!(stderr.contains("Minecraft: Java Edition"), "{stderr}");
    assert_eq!(
        before,
        folder_snapshot(&instance_dir(&data_dir, ID)),
        "a refused add must change nothing"
    );

    let added = run_agora(
        &data_dir,
        &["pack", "add", ID, &arg(&pack), "--while-running", "--yes"],
    );
    assert_success(&added);
    assert_eq!(
        std::fs::read(instance_dir(&data_dir, ID).join("config/run.toml")).unwrap(),
        b"run = true"
    );
    drop(game);
}

#[test]
fn pack_remove_while_the_game_runs_needs_the_flag() {
    const ID: &str = "run-rm";
    let (_tmp, data_dir) = temp_data_dir();
    let member = instance_with_a_merged_member(&data_dir, ID, "config/rm.toml");
    let dir = instance_dir(&data_dir, ID);

    let game = RunningGame::start(&data_dir, ID);
    let refused = run_agora(&data_dir, &["pack", "remove", ID, &member, "--yes"]);
    assert!(
        !refused.status.success(),
        "a remove while the game runs must be refused: {}",
        stdout_of(&refused)
    );
    let stderr = stderr_of(&refused);
    assert!(stderr.contains("still running"), "{stderr}");
    assert!(
        dir.join("config/rm.toml").exists(),
        "a refused remove must leave the member's files"
    );

    let removed = run_agora(
        &data_dir,
        &["pack", "remove", ID, &member, "--while-running", "--yes"],
    );
    assert_success(&removed);
    assert!(!dir.join("config/rm.toml").exists());
    drop(game);
}

#[test]
fn pack_detach_while_the_game_runs_needs_the_flag() {
    const ID: &str = "run-det";
    let (_tmp, data_dir) = temp_data_dir();
    let member = instance_with_a_merged_member(&data_dir, ID, "config/det.toml");
    let dir = instance_dir(&data_dir, ID);

    let game = RunningGame::start(&data_dir, ID);
    let refused = run_agora(&data_dir, &["pack", "detach", ID, &member, "--yes"]);
    assert!(
        !refused.status.success(),
        "a detach while the game runs must be refused: {}",
        stdout_of(&refused)
    );
    let stderr = stderr_of(&refused);
    assert!(stderr.contains("still running"), "{stderr}");
    let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", ID]));
    assert_eq!(
        listed["members"].as_array().unwrap().len(),
        2,
        "a refused detach must keep the member: {listed}"
    );

    let detached = run_agora(
        &data_dir,
        &["pack", "detach", ID, &member, "--while-running", "--yes"],
    );
    assert_success(&detached);
    assert!(
        dir.join("config/det.toml").exists(),
        "detach keeps what the member installed"
    );
    let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", ID]));
    assert_eq!(listed["members"].as_array().unwrap().len(), 1, "{listed}");
    drop(game);
}

// ---------------------------------------------------------------------------
// update
// ---------------------------------------------------------------------------

#[test]
fn pack_update_from_an_archive_updates_the_named_member() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "upd", &[installed("mods/sodium.jar", "sodium")]);
    let kit = build_mrpack(
        &data_dir,
        "upd-one",
        &[pack_file("config/upd.toml", b"one = 1", None)],
    );
    assert_success(&run_agora(
        &data_dir,
        &["pack", "add", "upd", &arg(&kit), "--yes"],
    ));
    let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", "upd"]));
    let member = last_member(&listed);
    let newer = build_mrpack(
        &data_dir,
        "upd-two",
        &[pack_file("config/upd.toml", b"two = 2", None)],
    );
    let updated = run_agora(
        &data_dir,
        &[
            "pack",
            "update",
            "upd",
            &member,
            "--file",
            &arg(&newer),
            "--yes",
        ],
    );
    assert_success(&updated);
    assert_eq!(
        std::fs::read_to_string(instance_dir(&data_dir, "upd").join("config/upd.toml")).unwrap(),
        "two = 2"
    );
    let after = parse_json(&run_agora_json(&data_dir, &["pack", "list", "upd"]));
    assert_eq!(after["members"].as_array().unwrap().len(), 1, "{after}");
    assert_eq!(last_member(&after), member, "the same member was updated");
}

#[test]
fn pack_add_asks_whether_a_same_name_local_archive_updates_a_member() {
    let (_tmp, data_dir) = temp_data_dir();
    let id = "local-update";
    let config = "config/local.toml";
    create_instance(&data_dir, id, &[]);
    let first = build_mrpack(
        &data_dir,
        "Example Kit",
        &[pack_file(config, b"first", None)],
    );
    assert_success(&run_agora(
        &data_dir,
        &["pack", "add", id, &arg(&first), "--yes"],
    ));
    let member = last_member(&parse_json(&run_agora_json(
        &data_dir,
        &["pack", "list", id],
    )));
    let before = folder_snapshot(&instance_dir(&data_dir, id));
    assert_success(&run_agora(
        &data_dir,
        &["pack", "add", id, &arg(&first), "--yes"],
    ));
    assert_eq!(folder_snapshot(&instance_dir(&data_dir, id)), before);

    let second = build_mrpack(
        &data_dir,
        " example KIT ",
        &[pack_file(config, b"second", None)],
    );
    let download = data_dir.join("download.mrpack");
    std::fs::rename(second, &download).unwrap();
    let archive = arg(&download);
    let refused = run_agora_json(&data_dir, &["pack", "add", id, &archive, "--yes"]);
    assert!(!refused.status.success());
    assert!(stderr_of(&refused).contains("--update-member"));
    assert!(stderr_of(&refused).contains("--new-member"));
    let review = parse_json(&refused);
    let decision = review["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|decision| decision["kind"] == "local_archive")
        .unwrap();
    assert_eq!(decision["members"][0]["memberId"], member);
    assert!(decision["default"].is_null());
    assert!(decision["selected"].is_null());
    assert_eq!(folder_snapshot(&instance_dir(&data_dir, id)), before);

    let updated = run_agora_json(
        &data_dir,
        &["pack", "add", id, &archive, "--update-member", "--yes"],
    );
    assert_success(&updated);
    let review = parse_json(&updated);
    assert!(review["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|decision| {
            decision["kind"] == "local_archive" && decision["selected"]["update_member"] == member
        }));
    let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", id]));
    assert_eq!(listed["members"].as_array().unwrap().len(), 1);
    assert_eq!(last_member(&listed), member);
    assert_eq!(
        std::fs::read(instance_dir(&data_dir, id).join(config)).unwrap(),
        b"second"
    );

    let fork = build_mrpack(
        &data_dir,
        "Example Kit",
        &[pack_file(config, b"fork", None)],
    );
    assert_success(&run_agora(
        &data_dir,
        &["pack", "add", id, &arg(&fork), "--new-member", "--yes"],
    ));
    let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", id]));
    assert_eq!(listed["members"].as_array().unwrap().len(), 2);
    assert_eq!(listed["members"][0]["member_id"], member);
    assert_ne!(last_member(&listed), member);
}

/// The form the CLI documented before pack merging existed still updates the
/// base pack from an .mrpack.
#[test]
fn pack_update_with_an_archive_positional_still_updates_the_base_pack() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "legacy-upd",
        &[installed("mods/sodium.jar", "sodium")],
    );
    as_legacy_pack(&data_dir, "legacy-upd", &["mods/sodium.jar"]);
    let newer = build_mrpack(
        &data_dir,
        "legacy-newer",
        &[pack_file("config/legacy.toml", b"new = true", None)],
    );

    let output = run_agora(
        &data_dir,
        &[
            "pack",
            "update",
            "legacy-upd",
            &arg(&newer),
            "--while-running",
            "--yes",
        ],
    );
    assert_success(&output);
    assert!(instance_dir(&data_dir, "legacy-upd")
        .join("config/legacy.toml")
        .exists());
}

/// Owner decision 2026-12-04: the older `pack update <INSTANCE> <MRPACK>` form on
/// an instance with no base adds the archive exactly as `pack add` does, so the
/// member it makes is a merged one the player can remove.
#[test]
fn pack_update_of_a_pack_free_instance_adds_a_removable_merged_member() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "legacy-add",
        &[installed("mods/sodium.jar", "sodium")],
    );
    let archive = build_mrpack(
        &data_dir,
        "legacy-first",
        &[pack_file("config/first.toml", b"first = true", None)],
    );
    assert_success(&run_agora(
        &data_dir,
        &["pack", "update", "legacy-add", &arg(&archive), "--yes"],
    ));

    let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", "legacy-add"]));
    let members = listed["members"].as_array().expect("members array");
    assert_eq!(members.len(), 1, "{listed}");
    assert_eq!(members[0]["role"], "merged", "{listed}");
    assert_success(&run_agora(
        &data_dir,
        &[
            "pack",
            "remove",
            "legacy-add",
            &last_member(&listed),
            "--yes",
        ],
    ));
    let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", "legacy-add"]));
    assert_eq!(listed["members"].as_array().unwrap().len(), 0, "{listed}");
}

/// The same form one run later: a local member already has the archive's declared
/// name, so `pack add`'s update-or-separate question applies and its flags answer it.
#[test]
fn pack_update_of_a_pack_free_instance_matches_a_local_member_by_name() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "legacy-named",
        &[installed("mods/sodium.jar", "sodium")],
    );
    let first = build_mrpack(
        &data_dir,
        "Example Kit",
        &[pack_file("config/kit.toml", b"first", None)],
    );
    assert_success(&run_agora(
        &data_dir,
        &["pack", "update", "legacy-named", &arg(&first), "--yes"],
    ));
    let member = last_member(&parse_json(&run_agora_json(
        &data_dir,
        &["pack", "list", "legacy-named"],
    )));
    let second = build_mrpack(
        &data_dir,
        "Example Kit",
        &[pack_file("config/kit.toml", b"second", None)],
    );

    let asked = run_agora(
        &data_dir,
        &["pack", "update", "legacy-named", &arg(&second), "--yes"],
    );
    assert!(!asked.status.success(), "the question has no default");
    assert!(
        stderr_of(&asked).contains("--update-member"),
        "{}",
        stderr_of(&asked)
    );

    assert_success(&run_agora(
        &data_dir,
        &[
            "pack",
            "update",
            "legacy-named",
            &arg(&second),
            "--update-member",
            "--yes",
        ],
    ));
    let listed = parse_json(&run_agora_json(
        &data_dir,
        &["pack", "list", "legacy-named"],
    ));
    assert_eq!(listed["members"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(last_member(&listed), member, "the same member was updated");
    assert_eq!(
        std::fs::read(instance_dir(&data_dir, "legacy-named").join("config/kit.toml")).unwrap(),
        b"second"
    );
}

#[test]
fn pack_update_with_file_needs_exactly_one_member() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "upd-args",
        &[installed("mods/sodium.jar", "sodium")],
    );
    as_legacy_pack(&data_dir, "upd-args", &["mods/sodium.jar"]);
    let newer = build_mrpack(
        &data_dir,
        "upd-args-pack",
        &[pack_file("config/x.toml", b"x = 1", None)],
    );
    let output = run_agora(
        &data_dir,
        &[
            "pack",
            "update",
            "upd-args",
            "--file",
            &arg(&newer),
            "--yes",
        ],
    );
    assert!(!output.status.success());
    assert!(
        stderr_of(&output).contains("member"),
        "{}",
        stderr_of(&output)
    );
}

// ---------------------------------------------------------------------------
// update-preview
// ---------------------------------------------------------------------------

/// MASTER_SPEC 34.7: `pack update-preview` is the older name for the base
/// pack's update preview. It must print what the merge command prints, because
/// it is one review, not a second one over the legacy merge engine.
#[test]
fn pack_update_preview_prints_exactly_what_the_merge_dry_run_prints() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(&data_dir, "prev", &[installed("mods/sodium.jar", "sodium")]);
    as_legacy_pack(&data_dir, "prev", &["mods/sodium.jar"]);
    let newer = build_mrpack(
        &data_dir,
        "prev-newer",
        &[pack_file("config/prev.toml", b"new = true", None)],
    );
    let before = folder_snapshot(&instance_dir(&data_dir, "prev"));

    let preview = run_agora(&data_dir, &["pack", "update-preview", "prev", &arg(&newer)]);
    let dry_run = run_agora(
        &data_dir,
        &[
            "pack",
            "update",
            "prev",
            "base",
            "--file",
            &arg(&newer),
            "--dry-run",
        ],
    );
    assert_success(&preview);
    assert_success(&dry_run);
    assert_eq!(
        stdout_of(&preview),
        stdout_of(&dry_run),
        "update-preview must print what `pack update --file --dry-run` prints"
    );
    assert_eq!(stderr_of(&preview), stderr_of(&dry_run));
    assert_eq!(
        before,
        folder_snapshot(&instance_dir(&data_dir, "prev")),
        "a preview must write nothing"
    );

    let preview_json = parse_json(&run_agora_json(
        &data_dir,
        &["pack", "update-preview", "prev", &arg(&newer)],
    ));
    let dry_run_json = parse_json(&run_agora_json(
        &data_dir,
        &[
            "pack",
            "update",
            "prev",
            "base",
            "--file",
            &arg(&newer),
            "--dry-run",
        ],
    ));
    assert_eq!(preview_json, dry_run_json);
}

/// An instance that has an `agora-packs.json` names its base member with a
/// uuid, not the legacy `base`: the preview follows whichever id the state has,
/// and the review is the one a merge prints.
#[test]
fn pack_update_preview_follows_a_base_member_that_is_not_legacy() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "prev-uuid",
        &[installed("config/a.toml", "one = 1")],
    );
    as_pack_created_instance(&data_dir, "prev-uuid", "prev-uuid-first", "config/a.toml");
    assert!(sidecar_path(&data_dir, "prev-uuid").exists());
    let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", "prev-uuid"]));
    let base = listed["members"].as_array().expect("members array")[0]["member_id"]
        .as_str()
        .expect("a member id")
        .to_string();
    assert_ne!(base, "base", "the sidecar names its member: {listed}");
    // The player edits the config the pack installed: the pack's newer bytes are
    // then a question the review asks, with the player's file as the default.
    std::fs::write(
        instance_dir(&data_dir, "prev-uuid").join("config/a.toml"),
        "mine = true",
    )
    .unwrap();
    let newer = build_mrpack(
        &data_dir,
        "prev-uuid-newer",
        &[pack_file("config/a.toml", b"one = 2", None)],
    );

    let preview = run_agora(
        &data_dir,
        &["pack", "update-preview", "prev-uuid", &arg(&newer)],
    );
    let dry_run = run_agora(
        &data_dir,
        &[
            "pack",
            "update",
            "prev-uuid",
            &base,
            "--file",
            &arg(&newer),
            "--dry-run",
        ],
    );
    assert_success(&preview);
    assert_success(&dry_run);
    assert_eq!(stdout_of(&preview), stdout_of(&dry_run));
    assert!(
        stdout_of(&preview).contains("config/a.toml"),
        "the review names the file the pack changes:\n{}",
        stdout_of(&preview)
    );
}

/// An instance with no pack member at all: the preview is the first merge, the
/// same review the older form of `pack update` prints there, and it writes
/// nothing.
#[test]
fn pack_update_preview_of_an_instance_without_a_pack_previews_the_first_merge() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "prev-empty",
        &[installed("mods/sodium.jar", "sodium")],
    );
    let pack = build_mrpack(
        &data_dir,
        "prev-first",
        &[pack_file("config/first.toml", b"first = true", None)],
    );
    let before = folder_snapshot(&instance_dir(&data_dir, "prev-empty"));

    let output = run_agora(
        &data_dir,
        &["pack", "update-preview", "prev-empty", &arg(&pack)],
    );
    assert_success(&output);
    assert_eq!(
        stdout_of(&output),
        stdout_of(&run_agora(
            &data_dir,
            &["pack", "update", "prev-empty", &arg(&pack), "--dry-run"]
        )),
        "with no member to update, the preview is the first merge `pack update` makes"
    );
    assert_eq!(
        before,
        folder_snapshot(&instance_dir(&data_dir, "prev-empty")),
        "a preview must write nothing"
    );
}

/// Pack members exist but no base: the older update form adds the archive as
/// `pack add` does there, and the preview is that same review (owner decision
/// 2026-12-04: only the pack an instance was created from is its base).
#[test]
fn pack_update_preview_without_a_base_member_previews_the_add() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "prev-detached",
        &[installed("mods/sodium.jar", "sodium")],
    );
    as_legacy_pack(&data_dir, "prev-detached", &["mods/sodium.jar"]);
    let kit = build_mrpack(
        &data_dir,
        "prev-detached-kit",
        &[pack_file("config/kit.toml", b"kit = true", None)],
    );
    assert_success(&run_agora(
        &data_dir,
        &["pack", "add", "prev-detached", &arg(&kit), "--yes"],
    ));
    assert_success(&run_agora(
        &data_dir,
        &["pack", "detach", "prev-detached", "base", "--yes"],
    ));
    let listed = parse_json(&run_agora_json(
        &data_dir,
        &["pack", "list", "prev-detached"],
    ));
    let members = listed["members"].as_array().expect("members array");
    assert_eq!(members.len(), 1, "only the merged member is left: {listed}");
    assert_eq!(members[0]["role"], "merged");
    let newer = build_mrpack(
        &data_dir,
        "prev-detached-newer",
        &[pack_file("config/kit.toml", b"kit = 2", None)],
    );
    let before = folder_snapshot(&instance_dir(&data_dir, "prev-detached"));

    let preview = run_agora(
        &data_dir,
        &["pack", "update-preview", "prev-detached", &arg(&newer)],
    );
    assert_success(&preview);
    assert_eq!(
        stdout_of(&preview),
        stdout_of(&run_agora(
            &data_dir,
            &["pack", "update", "prev-detached", &arg(&newer), "--dry-run"]
        )),
        "with no base, the preview is the same add `pack update` makes"
    );
    assert_eq!(
        before,
        folder_snapshot(&instance_dir(&data_dir, "prev-detached")),
        "a preview must write nothing"
    );
}

#[test]
fn pack_install_and_add_share_tier_manifest_validation() {
    let (_tmp, data_dir) = temp_data_dir();
    create_instance(
        &data_dir,
        "kinds",
        &[installed("mods/sodium.jar", "sodium")],
    );
    let manifest = data_dir.join("tier1.json");
    std::fs::write(
        &manifest,
        serde_json::json!({
            "name": "Tier One Pack",
            "minecraft_version": MINECRAFT,
            "loader": LOADER,
            "loader_version": LOADER_VERSION,
            "mods": [],
        })
        .to_string(),
    )
    .unwrap();

    let install = run_agora(&data_dir, &["pack", "install", &arg(&manifest), "kinds"]);
    assert!(!install.status.success());
    assert!(
        stderr_of(&install).contains("must have at least one mod"),
        "pack install must read an Agora pack manifest:\n{}",
        stderr_of(&install)
    );

    let add = run_agora(
        &data_dir,
        &["pack", "add", "kinds", &arg(&manifest), "--dry-run"],
    );
    assert!(!add.status.success());
    assert!(
        stderr_of(&add).contains("must have at least one mod"),
        "pack add must read the same manifest:\n{}",
        stderr_of(&add)
    );
}

#[test]
fn pack_add_refuses_unasked_local_archive_flags() {
    let (_tmp, data_dir) = temp_data_dir();
    let id = "unasked-local-flags";
    create_instance(&data_dir, id, &[]);
    let first = build_mrpack(
        &data_dir,
        "First Pack",
        &[pack_file("config/first.toml", b"first", None)],
    );

    for flag in ["--update-member", "--new-member"] {
        let refused = run_agora(&data_dir, &["pack", "add", id, &arg(&first), flag, "--yes"]);
        assert!(
            !refused.status.success(),
            "{flag} must be refused when no local-archive question is asked"
        );
    }

    assert_success(&run_agora(
        &data_dir,
        &["pack", "add", id, &arg(&first), "--yes"],
    ));
    let before = folder_snapshot(&instance_dir(&data_dir, id));

    for flag in ["--update-member", "--new-member"] {
        let refused = run_agora(&data_dir, &["pack", "add", id, &arg(&first), flag, "--yes"]);
        assert!(
            !refused.status.success(),
            "{flag} must be refused when the archive is already installed"
        );
        assert_eq!(folder_snapshot(&instance_dir(&data_dir, id)), before);
    }
}

#[test]
fn pack_install_reviews_and_applies_through_pack_add() {
    let (_tmp, data_dir) = temp_data_dir();
    for id in ["wrapper", "add"] {
        create_instance(&data_dir, id, &[installed("mods/personal.jar", "personal")]);
    }
    let path = data_dir.join("kit.agora-pack.json");
    std::fs::write(&path, serde_json::json!({
        "format": "agora-pack/v1",
        "instance": {"id": "kit", "name": "Kit", "minecraft_version": MINECRAFT,
                     "loader": LOADER, "loader_version": LOADER_VERSION},
        "mods": [{"filename": "personal.jar", "sha256": agora_game_minecraft::hash::sha256_hex(b"personal")}]
    }).to_string()).unwrap();
    let before = folder_snapshot(&instance_dir(&data_dir, "wrapper"));
    let dry_run = run_agora_json(
        &data_dir,
        &["pack", "install", &arg(&path), "wrapper", "--dry-run"],
    );
    assert_success(&dry_run);
    let review = parse_json(&dry_run);
    assert_eq!(review["operation"], "add");
    assert_eq!(folder_snapshot(&instance_dir(&data_dir, "wrapper")), before);
    let without_yes = run_agora_json(&data_dir, &["pack", "install", &arg(&path), "wrapper"]);
    assert!(!without_yes.status.success());
    assert_eq!(parse_json(&without_yes), review);
    assert_eq!(folder_snapshot(&instance_dir(&data_dir, "wrapper")), before);

    for (id, command) in [
        (
            "wrapper",
            vec![
                "pack",
                "install",
                path.to_str().unwrap(),
                "wrapper",
                "--yes",
            ],
        ),
        (
            "add",
            vec!["pack", "add", "add", path.to_str().unwrap(), "--yes"],
        ),
    ] {
        assert_success(&run_agora(&data_dir, &command));
        assert_eq!(
            std::fs::read(instance_dir(&data_dir, id).join("mods/personal.jar")).unwrap(),
            b"personal"
        );
    }
    let member = |id| {
        let listed = parse_json(&run_agora_json(&data_dir, &["pack", "list", id]));
        let mut member = listed["members"][0].clone();
        let fields = member.as_object_mut().unwrap();
        fields.remove("member_id");
        fields.remove("installed_at");
        member
    };
    assert_eq!(member("wrapper"), member("add"));
    let mods = |id| {
        let path = instance_dir(&data_dir, id).join("instance_manifest.json");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        manifest["mods"].clone()
    };
    assert_eq!(mods("wrapper"), mods("add"));
}
