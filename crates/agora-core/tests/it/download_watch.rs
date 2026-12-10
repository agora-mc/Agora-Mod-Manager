//! Download watching (MASTER_SPEC §26.7): recognition by contents, partial files, the baseline,
//! ignoring, and adding without touching the player's file.

use std::fs::{File, FileTimes};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use agora_core::content_store::{self, AddOutcome};
use agora_core::ctx::Ctx;
use agora_core::download_watch::{
    self, AddDownloadOutcome, DownloadsError, ManualDownloadLook, WatchState,
    DOWNLOADS_FOLDER_SETTING, IGNORED_DOWNLOADS_SETTING, NOTICE_DOWNLOADS_SETTING,
};
use agora_core::game_registry::{DeclarativePackage, GameRegistry, PackageSource};
use agora_core::settings::SettingsService;
use agora_game_api::{ContentLayout, PackageDefinition, RelPath};

fn skyrim_layout() -> ContentLayout {
    ContentLayout {
        data_path: RelPath::new("Data").unwrap(),
        data_markers: vec![
            "*.esp".into(),
            "*.esm".into(),
            "*.esl".into(),
            "*.bsa".into(),
            "meshes".into(),
            "textures".into(),
            "scripts".into(),
            "skse".into(),
        ],
        root_markers: vec!["*.exe".into(), "*.dll".into()],
        thunderstore_bepinex: false,
    }
}

use crate::common::data_root::DataRoot;
fn test_ctx() -> (DataRoot, Ctx) {
    let tmp = DataRoot::new();
    let mut game = crate::common::skyrim_definition();
    game.content_layout = Some(skyrim_layout());
    let package = PackageDefinition {
        id: "test.skyrim".into(),
        version: semver::Version::new(0, 1, 0),
        api_range: semver::VersionReq::parse(">=0.1, <0.2").unwrap(),
        parents: Vec::new(),
        game_templates: std::collections::BTreeMap::new(),
        behaviours: None,
        games: vec![game],
        frameworks: Vec::new(),
        tools: Vec::new(),
    };
    let mut builder = GameRegistry::builder();
    builder
        .add(
            PackageSource::Compiled {
                crate_name: "test-skyrim".into(),
            },
            Arc::new(DeclarativePackage(package)),
        )
        .expect("the test Skyrim package is valid");
    let ctx = Ctx::for_testing(tmp.path().to_path_buf()).with_games(Arc::new(builder.build()));
    agora_core::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    (tmp, ctx)
}

fn set(ctx: &Ctx, key: &str, value: serde_json::Value) {
    SettingsService::new(ctx.clone()).set(key, &value).unwrap();
}

fn watch_folder(ctx: &Ctx, folder: &Path) {
    set(
        ctx,
        DOWNLOADS_FOLDER_SETTING,
        serde_json::json!(folder.to_string_lossy().to_string()),
    );
}

fn turn_on(ctx: &Ctx) {
    set(ctx, NOTICE_DOWNLOADS_SETTING, serde_json::json!(true));
}

fn create_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, content) in entries {
        zip.start_file(*name, options).unwrap();
        zip.write_all(content).unwrap();
    }
    zip.finish().unwrap();
}

fn create_7z(path: &Path, entries: &[(&str, &[u8])]) {
    let mut sz = sevenz_rust2::ArchiveWriter::create(path).unwrap();
    for (name, content) in entries {
        let entry = sevenz_rust2::ArchiveEntry::new_file(name);
        sz.push_archive_entry(entry, Some(std::io::Cursor::new(*content)))
            .unwrap();
    }
    sz.finish().unwrap();
}

/// A scan has to see the same size twice before it offers a file.
fn scan_until_stable(state: &mut WatchState, ctx: &Ctx) -> Vec<download_watch::StoredDownload> {
    let first = state.scan(ctx).unwrap();
    assert!(first.is_empty(), "the first look only records sizes");
    state.scan(ctx).unwrap()
}

#[test]
fn recognises_skyrim_archives_by_their_contents() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();

    // A FOMOD 7z.
    create_7z(
        &downloads.path().join("Cool Mod-42-1.0-1700000000.7z"),
        &[
            (
                "fomod/ModuleConfig.xml",
                b"<config><moduleName>Cool Mod</moduleName></config>",
            ),
            ("meshes/armor.nif", b"mesh"),
        ],
    );
    // A plain data-folder zip.
    let plain_path = downloads.path().join("Plain Mod.zip");
    create_zip(
        &plain_path,
        &[("Cool.esp", b"esp"), ("meshes/armor.nif", b"mesh")],
    );

    let added = scan_until_stable(&mut state, &ctx);
    assert_eq!(added.len(), 2);
    let fomod = added
        .iter()
        .find(|download| download.file_name.ends_with(".7z"))
        .unwrap();
    assert_eq!(fomod.game_id, "skyrim-se");
    assert_eq!(fomod.kind, "FOMOD installer");
    assert_eq!(fomod.reason, "has fomod/ModuleConfig.xml");
    assert_eq!(fomod.nexus_mod_id.as_deref(), Some("42"));

    let plain = added
        .iter()
        .find(|download| download.file_name == "Plain Mod.zip")
        .unwrap();
    assert_eq!(plain.game_id, "skyrim-se");
    assert_eq!(plain.kind, "game content");
    assert!(plain.reason.contains("Cool.esp"));
    assert_eq!(
        plain.nexus_mod_id, None,
        "a name outside the pattern has no label"
    );
}

#[test]
fn an_unrelated_zip_and_a_disguised_text_file_are_not_offered() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();

    create_zip(
        &downloads.path().join("holiday.zip"),
        &[("beach.jpg", b"photo"), ("menu.txt", b"menu")],
    );
    // A zip's bytes under a name the watcher never looks at.
    create_zip(&downloads.path().join("notes.txt"), &[("Cool.esp", b"esp")]);

    assert!(scan_until_stable(&mut state, &ctx).is_empty());
    assert!(download_watch::list(&ctx).unwrap().is_empty());
}

#[test]
fn partial_downloads_are_not_offered_until_complete() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();

    let partial = downloads.path().join("Cool.zip.crdownload");
    std::fs::write(&partial, b"PK").unwrap();
    state.scan(&ctx).unwrap();
    state.scan(&ctx).unwrap();
    state.scan(&ctx).unwrap();
    assert!(
        download_watch::list(&ctx).unwrap().is_empty(),
        "a browser partial is never offered"
    );

    // A .zip that is still being written is offered only once two polls see the same size.
    let growing = downloads.path().join("Growing.zip");
    create_zip(&growing, &[("Cool.esp", b"esp")]);
    state.scan(&ctx).unwrap(); // record the first size
    let mut append = std::fs::OpenOptions::new()
        .append(true)
        .open(&growing)
        .unwrap();
    append.write_all(b"more").unwrap();
    drop(append);
    assert!(
        state.scan(&ctx).unwrap().is_empty(),
        "a size that changed is still being written"
    );
    let offered = state.scan(&ctx).unwrap();
    assert_eq!(offered.len(), 1, "the stable file is offered");
}

#[test]
fn files_present_when_watching_starts_are_never_offered() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    create_zip(
        &downloads.path().join("Already Here.zip"),
        &[("Cool.esp", b"esp")],
    );

    let mut state = WatchState::start(&ctx).unwrap();
    assert!(scan_until_stable(&mut state, &ctx).is_empty());
    assert!(download_watch::list(&ctx).unwrap().is_empty());
}

#[test]
fn nothing_is_offered_while_the_setting_is_off() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    assert!(!download_watch::enabled(&ctx).unwrap(), "off by default");
    let mut state = WatchState::start(&ctx).unwrap();
    create_zip(&downloads.path().join("Cool.zip"), &[("Cool.esp", b"esp")]);
    state.scan(&ctx).unwrap();
    assert!(state.scan(&ctx).unwrap().is_empty());
    assert!(download_watch::list(&ctx).unwrap().is_empty());
}

#[test]
fn ignoring_a_download_keeps_it_out_of_later_scans() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();
    create_zip(&downloads.path().join("Cool.zip"), &[("Cool.esp", b"esp")]);

    let added = scan_until_stable(&mut state, &ctx);
    assert_eq!(added.len(), 1);
    download_watch::ignore(&ctx, &added[0].sha256).unwrap();

    assert!(download_watch::list(&ctx).unwrap().is_empty());
    assert!(download_watch::scan_folder_now(&ctx, downloads.path())
        .unwrap()
        .is_empty());
    let stored: serde_json::Value = SettingsService::new(ctx.clone())
        .get(IGNORED_DOWNLOADS_SETTING)
        .unwrap()
        .unwrap();
    assert_eq!(stored, serde_json::json!([added[0].sha256.clone()]));
}

#[test]
fn a_file_already_in_the_store_is_marked_and_not_offered_again() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();
    let path = downloads.path().join("Cool.zip");
    create_zip(&path, &[("Cool.esp", b"esp")]);
    let imported = content_store::add_archive(&ctx, &path, Some("Cool")).unwrap();
    assert!(matches!(imported, AddOutcome::Added { .. }));

    let added = scan_until_stable(&mut state, &ctx);
    assert_eq!(added.len(), 1);
    let rows = download_watch::list(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].already_in_library,
        "the same bytes are already in the library"
    );
}

#[test]
fn adding_to_the_library_leaves_the_download_untouched() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();
    let path = downloads.path().join("Cool.zip");
    create_zip(
        &path,
        &[("Cool.esp", b"esp"), ("meshes/armor.nif", b"mesh")],
    );
    let before = agora_core::helpers::hash_file_sha256(&path).unwrap();

    let added = scan_until_stable(&mut state, &ctx);
    let outcome = download_watch::add(&ctx, &added[0].sha256).unwrap();
    match outcome {
        AddDownloadOutcome::Added { item_id } => {
            let item = content_store::get_item(&ctx, &item_id).unwrap();
            assert_eq!(item.game_id.as_deref(), Some("skyrim-se"));
            assert_eq!(item.total_size, 7);
        }
        AddDownloadOutcome::NeedsInstaller { .. } => panic!("this archive has no installer"),
    }

    let after = agora_core::helpers::hash_file_sha256(&path).unwrap();
    assert_eq!(before, after, "the downloaded file is unchanged");
    assert!(path.is_file(), "the downloaded file is still there");
    assert!(download_watch::list(&ctx).unwrap().is_empty());
}

#[test]
fn a_changed_file_with_the_same_name_is_offered_again() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();
    let path = downloads.path().join("Cool.zip");
    create_zip(&path, &[("Cool.esp", b"esp")]);
    let first = scan_until_stable(&mut state, &ctx);
    assert_eq!(first.len(), 1);

    // Re-downloading replaces the bytes under the same name. It is new content, not the file
    // already seen, so it is offered again with a new hash.
    create_zip(&path, &[("Cool.esp", b"a different, longer payload")]);
    assert!(
        state.scan(&ctx).unwrap().is_empty(),
        "the new size is recorded first"
    );
    let again = state.scan(&ctx).unwrap();
    assert_eq!(again.len(), 1);
    assert_ne!(again[0].sha256, first[0].sha256);
}

#[test]
fn a_fomod_download_asks_the_existing_wizard_to_finish_it() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();
    create_7z(
        &downloads.path().join("Cool.7z"),
        &[
            (
                "fomod/ModuleConfig.xml",
                b"<config><moduleName>Cool Mod</moduleName></config>",
            ),
            ("meshes/armor.nif", b"mesh"),
        ],
    );

    let added = scan_until_stable(&mut state, &ctx);
    let outcome = download_watch::add(&ctx, &added[0].sha256).unwrap();
    match outcome {
        AddDownloadOutcome::NeedsInstaller { title, .. } => {
            assert_eq!(title, "Cool Mod");
        }
        AddDownloadOutcome::Added { .. } => panic!("a FOMOD archive must ask its questions"),
    }
}

#[test]
fn the_nexus_label_is_only_a_label() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();

    create_zip(
        &downloads.path().join("Cool-42-1.0.0-1700000000.zip"),
        &[("Cool.esp", b"esp")],
    );
    create_zip(&downloads.path().join("Cool.zip"), &[("Cool.esp", b"esp")]);

    let added = scan_until_stable(&mut state, &ctx);
    assert_eq!(added.len(), 2);
    for download in &added {
        assert_eq!(
            download.game_id, "skyrim-se",
            "the label changes no recognition"
        );
        assert_eq!(download.kind, "game content");
    }
    let labelled = added
        .iter()
        .find(|download| download.file_name.contains("-42-"))
        .unwrap();
    assert_eq!(labelled.nexus_mod_id.as_deref(), Some("42"));
    let plain = added
        .iter()
        .find(|download| download.file_name == "Cool.zip")
        .unwrap();
    assert_eq!(plain.nexus_mod_id, None);
}

// A re-download under the same name replaces its old notice: one file, one row.
#[test]
fn a_changed_file_replaces_its_old_notice() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();
    let path = downloads.path().join("Cool.zip");
    create_zip(&path, &[("Cool.esp", b"esp")]);
    assert_eq!(scan_until_stable(&mut state, &ctx).len(), 1);
    create_zip(&path, &[("Cool.esp", b"a different, longer payload")]);
    state.scan(&ctx).unwrap();
    assert_eq!(state.scan(&ctx).unwrap().len(), 1);

    let rows = download_watch::list(&ctx).unwrap();
    assert_eq!(rows.len(), 1, "one file, one row; got {} rows", rows.len());
}

// A baseline file replaced with different content is offered: the baseline remembers the content.
#[test]
fn a_baseline_file_replaced_with_new_content_is_offered() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    let path = downloads.path().join("Cool.zip");
    create_zip(&path, &[("Cool.esp", b"esp")]);
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();
    create_zip(&path, &[("Other.esp", b"a different, longer payload")]);
    let found = scan_until_stable(&mut state, &ctx);
    assert_eq!(found.len(), 1, "the replaced file is new content");
}

/// A catalog entry for another game, in a registry database the watcher can read.
fn write_manual_link_catalog(ctx: &Ctx, id: &str, name: &str, asset: &str) {
    let path = ctx.paths.registry_db();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE game_catalog_items (
            id TEXT PRIMARY KEY,
            game TEXT NOT NULL,
            name TEXT NOT NULL,
            author TEXT,
            content_type TEXT NOT NULL,
            download_strategy TEXT NOT NULL,
            source_identifier TEXT NOT NULL,
            sha256 TEXT,
            download_sources_json TEXT NOT NULL DEFAULT '[]',
            game_compatibility_json TEXT NOT NULL,
            provides_framework TEXT,
            description TEXT,
            license_id TEXT,
            page_url TEXT,
            icon_url TEXT,
            status TEXT NOT NULL DEFAULT 'active',
            date_added TEXT
        );",
    )
    .unwrap();
    let compatibility = serde_json::json!([{
        "stores": ["steam"],
        "game_versions": ["1.6.*"],
        "asset": asset,
    }]);
    let sources = serde_json::json!([{
        "strategy": "manual_link",
        "identifier": "https://www.nexusmods.com/skyrimspecialedition/mods/30379",
    }]);
    conn.execute(
        "INSERT INTO game_catalog_items
         (id, game, name, content_type, download_strategy, source_identifier,
          download_sources_json, game_compatibility_json)
         VALUES (?1, 'skyrim-se', ?2, 'mod', 'manual_link',
                 'https://www.nexusmods.com/skyrimspecialedition/mods/30379', ?3, ?4)",
        rusqlite::params![id, name, sources.to_string(), compatibility.to_string()],
    )
    .unwrap();
}

#[test]
fn a_download_matching_a_manual_link_asset_names_its_catalog_entry() {
    let (_tmp, ctx) = test_ctx();
    write_manual_link_catalog(&ctx, "skse", "SKSE64", "*-30379-*.7z");
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();

    // Contents no game package recognises: the catalog entry's asset pattern decides.
    create_7z(
        &downloads.path().join("SKSE64-30379-2-3-1-1700000000.7z"),
        &[("readme.txt", b"not game content")],
    );

    let added = scan_until_stable(&mut state, &ctx);
    assert_eq!(added.len(), 1, "{added:?}");
    assert_eq!(added[0].game_id, "skyrim-se");
    assert_eq!(added[0].kind, "manual download");
    assert_eq!(added[0].catalog_item_id.as_deref(), Some("skse"));
    assert_eq!(added[0].catalog_item_name.as_deref(), Some("SKSE64"));
    assert!(added[0].reason.contains("SKSE64"), "{}", added[0].reason);
}

#[test]
fn a_space_separated_browser_name_still_names_its_catalog_entry() {
    // The browser saves the name with spaces where Nexus publishes hyphens. The entry's pattern is
    // the identification, so the notice has to recognise the same file the manual install takes.
    let (_tmp, ctx) = test_ctx();
    write_manual_link_catalog(&ctx, "skse", "SKSE64", "*-30379-*");
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();

    create_7z(
        &downloads
            .path()
            .join("Skyrim Script Extender (SKSE64) Steam 30379 2.3.1 1756313528.7z"),
        &[("readme.txt", b"not game content")],
    );

    let added = scan_until_stable(&mut state, &ctx);
    assert_eq!(added.len(), 1, "{added:?}");
    assert_eq!(added[0].catalog_item_id.as_deref(), Some("skse"));
}

#[test]
fn a_zip_the_reader_refuses_is_recorded_rather_than_dropped() {
    // `../escape.txt` is a name that leaves the archive: the store refuses the whole archive, and
    // that refusal used to be swallowed like a file that is not an archive at all. It is a notice of
    // its own now, carrying the reader's reason, and it is not counted as a mod waiting to be added.
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();

    create_zip(
        &downloads.path().join("Climbing Mod.zip"),
        &[("Cool.esp", b"esp"), ("../escape.txt", b"out")],
    );

    assert!(
        scan_until_stable(&mut state, &ctx).is_empty(),
        "a refused archive is not a mod waiting in the library"
    );
    let rows = download_watch::list(&ctx).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, "refused");
    assert!(rows[0].reason.contains("escape.txt"), "{}", rows[0].reason);

    let scanned = download_watch::scan_folder_now(&ctx, downloads.path()).unwrap();
    assert_eq!(scanned.len(), 1, "{scanned:?}");
    assert_eq!(scanned[0].kind, "refused");
    assert!(scanned[0].reason.contains("escape.txt"));
}

#[test]
fn a_file_that_is_not_an_archive_stays_quiet() {
    // The other half of the rule: a `.zip` whose bytes are not a zip is not content, and is never
    // reported as a refusal.
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    turn_on(&ctx);
    let mut state = WatchState::start(&ctx).unwrap();

    std::fs::write(downloads.path().join("broken.zip"), b"not a zip at all").unwrap();

    assert!(scan_until_stable(&mut state, &ctx).is_empty());
    assert!(download_watch::list(&ctx).unwrap().is_empty());
    assert!(download_watch::scan_folder_now(&ctx, downloads.path())
        .unwrap()
        .is_empty());
}

// ---------------------------------------------------------------------------
// The narrow look the "download it yourself" dialog runs
// ---------------------------------------------------------------------------

/// A file the browser saved, with the modification time the folder reports for it.
fn saved(path: &Path, bytes: &[u8], modified_unix: u64) {
    std::fs::write(path, bytes).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_times(
        FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(modified_unix)),
    )
    .unwrap();
}

/// The look offers a file only once two looks see the same size, exactly like the watcher.
fn look_until_stable(
    look: &mut ManualDownloadLook,
    asset: &str,
) -> Option<download_watch::FoundDownload> {
    assert!(
        look.look(asset).unwrap().is_none(),
        "the first look only records the sizes it sees"
    );
    look.look(asset).unwrap()
}

#[test]
fn the_look_finds_the_newest_file_the_entry_names() {
    let downloads = tempfile::tempdir().unwrap();
    let mut look = ManualDownloadLook::in_folder(downloads.path().to_path_buf());
    saved(
        &downloads.path().join("SKSE64-30379-2-2-6-1700000000.7z"),
        b"older",
        1_700_000_000,
    );
    saved(
        &downloads
            .path()
            .join("Skyrim Script Extender (SKSE64) Steam 30379 2.3.1 1756313528.7z"),
        b"newer",
        1_756_313_528,
    );
    // Not this entry's file, and not an archive the entry asks for.
    saved(
        &downloads
            .path()
            .join("Address Library-32444-1.6.1170-1700000000.7z"),
        b"other mod",
        1_760_000_000,
    );

    let found = look_until_stable(&mut look, "*-30379-*").expect("the newest SKSE file");
    assert_eq!(
        found.file_name,
        "Skyrim Script Extender (SKSE64) Steam 30379 2.3.1 1756313528.7z"
    );
    assert_eq!(found.size, 5);
    assert_eq!(
        std::path::Path::new(&found.path).file_name().unwrap(),
        std::ffi::OsStr::new(&found.file_name),
        "the path names the same file"
    );
}

#[test]
fn the_look_skips_partial_downloads_and_subfolders() {
    let downloads = tempfile::tempdir().unwrap();
    let mut look = ManualDownloadLook::in_folder(downloads.path().to_path_buf());
    let name = "SKSE64-30379-2-3-1-1700000000.7z";
    for partial in [
        format!("{name}.crdownload"),
        format!("{name}.part"),
        "SKSE64-30379-2-3-1-1700000000.7z.tmp".to_string(),
        "SKSE64-30379-2-3-1-1700000000.7z.download".to_string(),
    ] {
        saved(
            &downloads.path().join(partial),
            b"still coming",
            1_700_000_000,
        );
    }
    // A folder with a matching name is not a download.
    std::fs::create_dir(downloads.path().join("SKSE64-30379-9-9-9-1700000000.7z")).unwrap();

    assert_eq!(look_until_stable(&mut look, "*-30379-*"), None);
}

#[test]
fn the_look_waits_until_a_file_stops_growing() {
    let downloads = tempfile::tempdir().unwrap();
    let mut look = ManualDownloadLook::in_folder(downloads.path().to_path_buf());
    let path = downloads.path().join("SKSE64-30379-2-3-1-1700000000.7z");
    saved(&path, b"first half", 1_700_000_000);

    assert_eq!(
        look.look("*-30379-*").unwrap(),
        None,
        "the first look records"
    );
    // The browser is still writing: the size changed since the look before.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b" and the rest").unwrap();
    drop(file);
    assert_eq!(
        look.look("*-30379-*").unwrap(),
        None,
        "a file whose size changed is still being written"
    );

    let found = look.look("*-30379-*").unwrap().expect("the finished file");
    assert_eq!(found.file_name, "SKSE64-30379-2-3-1-1700000000.7z");
}

#[test]
fn an_unreadable_folder_is_an_error_not_nothing_found() {
    // A path that is a file, not a folder: the platform refuses to list it, and the look says so
    // rather than reporting that the player's file is not there.
    let dir = tempfile::tempdir().unwrap();
    let not_a_folder = dir.path().join("Downloads");
    std::fs::write(&not_a_folder, b"not a folder").unwrap();
    let mut look = ManualDownloadLook::in_folder(not_a_folder);

    let error = look.look("*-30379-*").expect_err("an unreadable folder");
    assert!(
        matches!(error, DownloadsError::Folder { .. }),
        "expected the folder error, got {error:?}"
    );
}

#[test]
fn the_look_uses_the_folder_setting_without_notice_downloads_turned_on() {
    let (_tmp, ctx) = test_ctx();
    let downloads = tempfile::tempdir().unwrap();
    watch_folder(&ctx, downloads.path());
    // "Notice mod downloads" stays off: the player asked for this one file by pressing Open page.
    let mut look = ManualDownloadLook::start(&ctx).unwrap();
    assert_eq!(look.folder(), downloads.path());

    saved(
        &downloads.path().join("SKSE64-30379-2-3-1-1700000000.7z"),
        b"the file",
        1_700_000_000,
    );
    assert!(look_until_stable(&mut look, "*-30379-*").is_some());
}
