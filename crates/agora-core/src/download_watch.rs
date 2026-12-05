//! Noticing mod archives the player downloads (MASTER_SPEC §26.7).
//!
//! Agora does not use the Nexus Mods or CurseForge APIs. Players download mods in their browser, and
//! this module recognises those downloads by what is inside them, offline and without extracting.
//! It never imports anything automatically, and it never moves, changes or deletes the file: the
//! player chooses "Add to library" or "Ignore" in the Library.
//!
//! Recognition is per game package: Minecraft knows its own jars and packs, and a declarative game
//! package's `content_layout` says which entries belong to it. Core itself names no game.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use agora_game_api::{ContentLayout, DownloadAdd, DownloadRecognition};
use serde::{Deserialize, Serialize};

use crate::content_store::{self, ContentError};
use crate::ctx::Ctx;
use crate::error::LauncherError;
use crate::game_support;
use crate::settings::SettingsService;

/// "Notice mod downloads": off by default, and Agora only watches while this is on.
pub const NOTICE_DOWNLOADS_SETTING: &str = "notice_mod_downloads";
/// The folder to watch. Absent means the user's Downloads folder.
pub const DOWNLOADS_FOLDER_SETTING: &str = "mod_downloads_watch_folder";
/// Whether a batch of new downloads shows one toast. On by default; the player can turn it off.
pub const DOWNLOADS_TOAST_SETTING: &str = "mod_downloads_toast";
/// The SHA-256 of downloads the player chose to ignore.
pub const IGNORED_DOWNLOADS_SETTING: &str = "ignored_mod_download_hashes";
/// The downloads Agora recognised and has not yet acted on.
pub const DOWNLOAD_NOTICES_SETTING: &str = "mod_download_notices";

const ARCHIVE_EXTENSIONS: &[&str] = &["zip", "7z", "rar", "jar", "mrpack"];
const PARTIAL_EXTENSIONS: &[&str] = &["crdownload", "part", "tmp", "download"];

#[derive(Debug, thiserror::Error)]
pub enum DownloadsError {
    #[error("{0}")]
    Settings(#[from] LauncherError),
    #[error("{0}")]
    Content(#[from] ContentError),
    #[error("cannot read the downloads folder '{folder}': {error}")]
    Folder { folder: String, error: String },
    #[error("the stored list of new downloads is damaged: {0}")]
    MalformedNotices(String),
    #[error("the stored list of ignored downloads is damaged: {0}")]
    MalformedIgnored(String),
    #[error("no new download has the hash {0}")]
    NotFound(String),
    #[error("the download '{0}' has changed since Agora saw it; scan again")]
    Changed(String),
    /// An archive of a format Agora reads that the reader *refused*: a name that leaves the
    /// archive, two entries with one name, a password, a damaged archive. Not the same thing as a
    /// file that is not an archive at all (that is ignored quietly), and never dropped silently: it
    /// carries the reader's reason, and the scan records it as a notice of its own.
    #[error("'{path}' was refused: {reason}")]
    Refused { path: String, reason: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<DownloadsError> for LauncherError {
    fn from(error: DownloadsError) -> Self {
        LauncherError::Generic {
            code: "ERR_DOWNLOADS".into(),
            message: error.to_string(),
        }
    }
}

/// One download Agora recognised, as it is kept between runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredDownload {
    pub path: String,
    pub file_name: String,
    pub size: u64,
    pub sha256: String,
    pub game_id: String,
    pub kind: String,
    pub reason: String,
    /// The Nexus mod id a matching file name suggests. A label only: it decides nothing.
    #[serde(default)]
    pub nexus_mod_id: Option<String>,
    /// The `manual_link` catalog entry this download's name matches, if any.
    #[serde(default)]
    pub catalog_item_id: Option<String>,
    #[serde(default)]
    pub catalog_item_name: Option<String>,
    pub found_at_unix_ms: i64,
}

/// One recognised download as the Library shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadRow {
    pub path: String,
    pub file_name: String,
    pub size: u64,
    pub sha256: String,
    pub game_id: String,
    pub kind: String,
    pub reason: String,
    pub nexus_mod_id: Option<String>,
    /// The `manual_link` catalog entry this download's name matches, if any. The Library names it
    /// in the offer ("Install SKSE"); it is never installed on its own.
    pub catalog_item_id: Option<String>,
    pub catalog_item_name: Option<String>,
    /// The store already holds these bytes, so the row is a note, not an offer.
    pub already_in_library: bool,
}

/// What adding a recognised download to the library did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AddDownloadOutcome {
    Added {
        item_id: String,
    },
    /// The archive has a FOMOD installer. The item is stored; the existing wizard asks the
    /// questions and installs the chosen variant.
    NeedsInstaller {
        item_id: String,
        title: String,
    },
}

/// A download classified by a game package, before it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedDownload {
    pub game_id: String,
    pub kind: String,
    pub reason: String,
    pub add: DownloadAdd,
    /// A `manual_link` catalog entry whose `asset` pattern matches this file's name.
    pub catalog_item: Option<CatalogDownloadMatch>,
}

/// The catalog entry a download's name matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogDownloadMatch {
    pub item_id: String,
    pub item_name: String,
    pub game_id: String,
}

/// One file a one-off scan (the CLI) would offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannedDownload {
    pub path: String,
    pub file_name: String,
    pub size: u64,
    pub sha256: String,
    pub game_id: String,
    pub kind: String,
    pub reason: String,
    pub nexus_mod_id: Option<String>,
    pub catalog_item_id: Option<String>,
    pub catalog_item_name: Option<String>,
    pub already_in_library: bool,
}

/// Whether the player has turned download watching on.
pub fn enabled(ctx: &Ctx) -> Result<bool, DownloadsError> {
    Ok(SettingsService::new(ctx.clone()).get_bool(NOTICE_DOWNLOADS_SETTING)?)
}

/// Whether a batch of new downloads may show a toast.
pub fn toast_enabled(ctx: &Ctx) -> Result<bool, DownloadsError> {
    Ok(SettingsService::new(ctx.clone()).get_bool_or(DOWNLOADS_TOAST_SETTING, true)?)
}

/// The folder to watch: the player's choice, else the platform Downloads folder.
pub fn folder(ctx: &Ctx) -> Result<PathBuf, DownloadsError> {
    let chosen = SettingsService::new(ctx.clone()).get_string(DOWNLOADS_FOLDER_SETTING)?;
    if let Some(chosen) = chosen.filter(|value| !value.trim().is_empty()) {
        return Ok(PathBuf::from(chosen));
    }
    default_folder().ok_or_else(|| DownloadsError::Folder {
        folder: "Downloads".into(),
        error: "this system does not report a Downloads folder; choose one in Settings".into(),
    })
}

/// The platform Downloads folder, when the system reports one.
pub fn default_folder() -> Option<PathBuf> {
    dirs::download_dir()
}

/// The files the watcher considers, with the folder it started from.
///
/// The baseline is taken when the watch starts, so files already in the folder are never offered.
/// A file is only offered after two polls see the same size, which leaves a browser still writing
/// it alone.
#[derive(Debug, Clone)]
pub struct WatchState {
    folder: PathBuf,
    /// Each file present when the watch started, with the content marker it had then. A file whose
    /// marker changes is new content, not part of the baseline.
    baseline: HashMap<String, (u64, u128)>,
    previous: HashMap<String, (u64, u128)>,
    published: HashSet<String>,
}

impl WatchState {
    /// Start watching the current folder. What is there now is the baseline, not an offer.
    pub fn start(ctx: &Ctx) -> Result<Self, DownloadsError> {
        let folder = folder(ctx)?;
        let baseline = read_folder(&folder)?
            .into_iter()
            .filter_map(|entry| entry.marker.map(|marker| (entry.name, marker)))
            .collect();
        Ok(Self {
            folder,
            baseline,
            previous: HashMap::new(),
            published: HashSet::new(),
        })
    }

    /// Poll once. Returns the notices this poll added. While the setting is off this does nothing.
    pub fn scan(&mut self, ctx: &Ctx) -> Result<Vec<StoredDownload>, DownloadsError> {
        if !enabled(ctx)? {
            return Ok(Vec::new());
        }

        let folder = folder(ctx)?;
        if folder != self.folder {
            *self = Self::start(ctx)?;
            return Ok(Vec::new());
        }

        let ignored = stored_ignored(ctx)?;
        let mut notices = stored_notices(ctx)?;
        let mut added = Vec::new();
        let mut notices_changed = false;

        for entry in read_folder(&self.folder)? {
            if !looks_like_archive(&entry.name) || is_partial(&entry.name) {
                continue;
            }
            let Some(marker) = entry.marker else {
                continue;
            };
            if self.baseline.get(&entry.name).copied() == Some(marker) {
                continue;
            }
            self.baseline.remove(&entry.name);
            if self.published.contains(&entry.name) {
                if self.previous.get(&entry.name) == Some(&marker) {
                    continue;
                }
                // The file changed after it was offered (a fresh download under the same name):
                // it is new content again, and its old notice is stale.
                self.published.remove(&entry.name);
                let before = notices.len();
                notices.retain(|notice| notice.path != entry.path);
                notices_changed |= notices.len() != before;
            }
            if self.previous.get(&entry.name) != Some(&marker) {
                self.previous.insert(entry.name.clone(), marker);
                continue;
            }

            self.published.insert(entry.name.clone());

            let path = PathBuf::from(&entry.path);
            let Ok(sha256) = crate::helpers::hash_file_sha256(&path) else {
                continue;
            };
            if ignored.contains(&sha256) {
                continue;
            }
            let nexus_mod_id = nexus_mod_id(&entry.name);
            let refused;
            let notice = match classify_path(ctx, &path) {
                Ok(Some(classified)) => {
                    refused = false;
                    StoredDownload {
                        path: entry.path,
                        file_name: entry.name,
                        size: marker.0,
                        sha256,
                        game_id: classified.game_id,
                        kind: classified.kind,
                        reason: classified.reason,
                        nexus_mod_id,
                        catalog_item_id: classified
                            .catalog_item
                            .as_ref()
                            .map(|item| item.item_id.clone()),
                        catalog_item_name: classified
                            .catalog_item
                            .as_ref()
                            .map(|item| item.item_name.clone()),
                        found_at_unix_ms: content_store::now_unix_ms(),
                    }
                }
                Ok(None) => continue,
                // An archive this reader refused is not a failure of the poll, and not something to
                // drop either: it is kept with the reader's reason so the player can see why Agora
                // will not use it. No game was identified, so the row names none.
                Err(DownloadsError::Refused { reason, .. }) => {
                    refused = true;
                    StoredDownload {
                        path: entry.path,
                        file_name: entry.name,
                        size: marker.0,
                        sha256,
                        game_id: String::new(),
                        kind: "refused".into(),
                        reason,
                        nexus_mod_id,
                        catalog_item_id: None,
                        catalog_item_name: None,
                        found_at_unix_ms: content_store::now_unix_ms(),
                    }
                }
                Err(error) => return Err(error),
            };
            // One file has one notice: replace any older row for the same path (including
            // duplicates left by a previous version).
            let before = notices.len();
            notices.retain(|stored| stored.path != notice.path);
            notices_changed |= notices.len() != before;
            notices.push(notice.clone());
            // A refusal is not a new mod: it is stored and listed, but it is not counted as one
            // waiting in the Library, and the batch toast is about those.
            if !refused {
                added.push(notice);
            } else {
                notices_changed = true;
            }
        }

        if !added.is_empty() || notices_changed {
            save_notices(ctx, &notices)?;
        }
        Ok(added)
    }
}

/// Classify one file by its contents against the games the player has enabled. Anything that is
/// not an archive Agora can read, or matches no enabled game, is `None` and is ignored quietly.
///
/// A file that *is* an archive of a format Agora reads and that the reader refuses is
/// [`DownloadsError::Refused`], with the reader's reason: silently dropping it would tell the player
/// nothing about a download Agora could not use.
pub fn classify_path(ctx: &Ctx, path: &Path) -> Result<Option<ClassifiedDownload>, DownloadsError> {
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let entries = match content_store::list_archive_entries(path) {
        Ok(entries) => entries,
        // Not an archive of a format Agora reads: not content, and never reported. A genuine I/O
        // failure on the folder is reported by `read_folder`.
        Err(ContentError::UnsupportedArchiveFormat) => return Ok(None),
        Err(error) => {
            return Err(DownloadsError::Refused {
                path: path.display().to_string(),
                reason: error.to_string(),
            })
        }
    };
    let enabled: HashSet<String> = game_support::list(ctx)
        .map_err(LauncherError::from)?
        .into_iter()
        .filter(|game| game.enabled)
        .map(|game| game.game_id)
        .collect();

    for game in ctx.games.games() {
        if !enabled.contains(game.id.as_str()) {
            continue;
        }
        let Some(package) = ctx.games.package_for(&game.id) else {
            continue;
        };
        if let Some(recognition) = package.recognize_download(&game.id, file_name, &entries) {
            let catalog_item = manual_link_match(ctx, game.id.as_str(), file_name);
            return Ok(Some(ClassifiedDownload {
                game_id: game.id.as_str().to_string(),
                kind: recognition.kind,
                reason: recognition.reason,
                add: recognition.add,
                catalog_item,
            }));
        }
    }

    // A manual_link entry names the file it expects by its `asset` pattern. That is a stronger
    // identification than the game's content layout, so a download no package recognises by its
    // contents is still offered when a catalog entry's pattern matches its name.
    for game in ctx.games.games() {
        if !enabled.contains(game.id.as_str()) {
            continue;
        }
        if let Some(catalog_item) = manual_link_match(ctx, game.id.as_str(), file_name) {
            return Ok(Some(ClassifiedDownload {
                game_id: game.id.as_str().to_string(),
                kind: "manual download".into(),
                reason: format!(
                    "Its name matches the catalog entry {}.",
                    catalog_item.item_name
                ),
                add: DownloadAdd::Archive,
                catalog_item: Some(catalog_item),
            }));
        }
    }
    Ok(None)
}

/// The `manual_link` catalog entry, for `game`, whose file-name pattern matches `file_name`.
/// A registry that is missing or unreadable simply matches nothing: the watcher must keep working
/// offline, and the file's contents still identify it.
fn manual_link_match(ctx: &Ctx, game: &str, file_name: &str) -> Option<CatalogDownloadMatch> {
    let entries = crate::registry::RegistryService::new(ctx.clone())
        .list_game_items(game)
        .ok()?;
    for entry in entries {
        let is_manual = entry
            .download_sources
            .iter()
            .any(|source| source.strategy == "manual_link");
        if !is_manual {
            continue;
        }
        // The same rule the install checks the player's chosen file by, so a name the browser
        // saved with spaces or underscores is recognised here too.
        let matches = entry.game_compatibility.iter().any(|compat| {
            compat.asset.as_deref().is_some_and(|asset| {
                crate::catalog_install::manual_file_name_matches(asset, file_name)
            })
        });
        if matches {
            return Some(CatalogDownloadMatch {
                item_id: entry.id,
                item_name: entry.name,
                game_id: game.to_string(),
            });
        }
    }
    None
}

/// A declarative game package's recognition, from its declared content layout. This is generic:
/// the layout's markers and data folder are the game's own, and nothing here names a game.
pub fn recognize_with_layout(
    entries: &[String],
    layout: &ContentLayout,
) -> Option<DownloadRecognition> {
    let entries: Vec<String> = entries
        .iter()
        .map(|entry| entry.replace('\\', "/"))
        .collect();
    let mut prefix: Vec<String> = Vec::new();

    for _ in 0..=8 {
        let mut folders = HashSet::new();
        let mut files = Vec::new();
        let mut top_level = Vec::new();
        let mut has_fomod = false;

        for entry in &entries {
            let parts: Vec<&str> = entry.split('/').filter(|part| !part.is_empty()).collect();
            if parts.len() <= prefix.len() {
                continue;
            }
            let matches_prefix = prefix
                .iter()
                .zip(parts.iter())
                .all(|(left, right)| left.eq_ignore_ascii_case(right));
            if !matches_prefix {
                continue;
            }
            let rest = &parts[prefix.len()..];
            if rest.len() == 1 {
                files.push(rest[0]);
            } else {
                folders.insert(rest[0]);
            }
            if rest.len() == 2
                && rest[0].eq_ignore_ascii_case("fomod")
                && rest[1].eq_ignore_ascii_case("ModuleConfig.xml")
            {
                has_fomod = true;
            }
            top_level.push(rest[0]);
        }

        if has_fomod {
            return Some(DownloadRecognition {
                kind: "FOMOD installer".into(),
                reason: "has fomod/ModuleConfig.xml".into(),
                add: DownloadAdd::Archive,
            });
        }

        let data_path = layout.data_path.as_str();
        let root_match = top_level.iter().find(|name| {
            (!data_path.is_empty() && name.eq_ignore_ascii_case(data_path))
                || layout
                    .root_markers
                    .iter()
                    .any(|marker| agora_game_api::glob_match(marker, name))
        });
        let data_match = top_level.iter().find(|name| {
            layout
                .data_markers
                .iter()
                .any(|marker| agora_game_api::glob_match(marker, name))
        });
        if let Some(name) = root_match.or(data_match) {
            return Some(DownloadRecognition {
                kind: "game content".into(),
                reason: format!("`{name}` matches the game's content layout"),
                add: DownloadAdd::Archive,
            });
        }

        if files.is_empty() && folders.len() == 1 {
            prefix.push(folders.into_iter().next().expect("one folder").to_string());
            continue;
        }
        return None;
    }
    None
}

/// The new downloads, with files that no longer exist pruned. Reads disk, never the network.
pub fn list(ctx: &Ctx) -> Result<Vec<DownloadRow>, DownloadsError> {
    let mut notices = stored_notices(ctx)?;
    let before = notices.len();
    notices.retain(|notice| Path::new(&notice.path).is_file());
    if notices.len() != before {
        save_notices(ctx, &notices)?;
    }
    let ignored = stored_ignored(ctx)?;

    let mut rows = Vec::new();
    for notice in notices {
        if ignored.contains(&notice.sha256) {
            continue;
        }
        let already_in_library = content_store::contains_hash(ctx, &notice.sha256)?;
        rows.push(DownloadRow {
            path: notice.path,
            file_name: notice.file_name,
            size: notice.size,
            sha256: notice.sha256,
            game_id: notice.game_id,
            kind: notice.kind,
            reason: notice.reason,
            nexus_mod_id: notice.nexus_mod_id,
            catalog_item_id: notice.catalog_item_id,
            catalog_item_name: notice.catalog_item_name,
            already_in_library,
        });
    }
    Ok(rows)
}

/// Forget a download by hash, now and on every future scan.
pub fn ignore(ctx: &Ctx, sha256: &str) -> Result<(), DownloadsError> {
    let sha256 = checked_hash(sha256)?;
    let mut ignored = stored_ignored(ctx)?;
    ignored.insert(sha256.clone());
    save_ignored(ctx, &ignored)?;

    let mut notices = stored_notices(ctx)?;
    notices.retain(|notice| notice.sha256 != sha256);
    save_notices(ctx, &notices)?;
    Ok(())
}

/// Store a recognised download through its game's own add path. The downloaded file is read and
/// never changed, moved or deleted.
pub fn add(ctx: &Ctx, sha256: &str) -> Result<AddDownloadOutcome, DownloadsError> {
    let sha256 = checked_hash(sha256)?;
    let mut notices = stored_notices(ctx)?;
    let notice = notices
        .iter()
        .find(|notice| notice.sha256 == sha256)
        .cloned()
        .ok_or_else(|| DownloadsError::NotFound(sha256.clone()))?;
    let path = PathBuf::from(&notice.path);
    if !path.is_file() {
        return Err(DownloadsError::NotFound(sha256));
    }
    let actual = crate::helpers::hash_file_sha256(&path)?;
    if actual != notice.sha256 {
        return Err(DownloadsError::Changed(notice.path));
    }
    let Some(classified) = classify_path(ctx, &path)? else {
        return Err(DownloadsError::Changed(notice.path));
    };

    // A file whose name matches a manual_link entry is stored as that catalog entry, so the
    // Library shows the entry and "updates unknown". The offer itself was never automatic.
    if let Some(catalog_id) = notice.catalog_item_id.as_deref() {
        let verified = crate::registry::RegistryService::new(ctx.clone())
            .get_game_item_for_install(catalog_id);
        if let Ok(Some(item)) = verified {
            let (item_id, _hash) = crate::catalog_install::import_manual_file(ctx, &item, &path)
                .map_err(DownloadsError::Settings)?;
            notices.retain(|stored| stored.sha256 != notice.sha256);
            save_notices(ctx, &notices)?;
            return Ok(AddDownloadOutcome::Added { item_id });
        }
    }

    let name = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string());
    let outcome = match &classified.add {
        DownloadAdd::File { folder } => content_store::add_file(
            ctx,
            &path,
            name.as_deref(),
            Some(&format!("{folder}/{}", notice.file_name)),
        )?,
        DownloadAdd::Archive => content_store::add_archive(ctx, &path, name.as_deref())?,
    };
    let item = outcome.item();
    let item_id = item.item_id.clone();
    content_store::record_watched_download_game(ctx, item, &classified.game_id)?;

    let result = match &classified.add {
        DownloadAdd::Archive => match crate::content_fomod::parse(ctx, &item_id) {
            Ok(installer) => AddDownloadOutcome::NeedsInstaller {
                item_id: item_id.clone(),
                title: installer.module_name,
            },
            Err(crate::content_fomod::FomodError::NoInstaller(_)) => {
                AddDownloadOutcome::Added { item_id }
            }
            // A folder that looks like a FOMOD but cannot be read is a real problem; do not claim
            // the add succeeded as a plain archive.
            Err(error) => {
                return Err(DownloadsError::Content(ContentError::Other(format!(
                    "the installer in {item_id} could not be read: {error}"
                ))))
            }
        },
        DownloadAdd::File { .. } => AddDownloadOutcome::Added { item_id },
    };

    notices.retain(|stored| stored.sha256 != notice.sha256);
    save_notices(ctx, &notices)?;
    Ok(result)
}

/// A one-off classification pass for the CLI: every recognised file in `folder`, whether or not
/// watching is on. Nothing is stored and nothing is changed.
pub fn scan_folder_now(ctx: &Ctx, folder: &Path) -> Result<Vec<ScannedDownload>, DownloadsError> {
    let ignored = stored_ignored(ctx)?;
    let mut rows = Vec::new();
    for entry in read_folder(folder)? {
        if !looks_like_archive(&entry.name) || is_partial(&entry.name) {
            continue;
        }
        let path = PathBuf::from(&entry.path);
        let Ok(sha256) = crate::helpers::hash_file_sha256(&path) else {
            continue;
        };
        if ignored.contains(&sha256) {
            continue;
        }
        let classified = match classify_path(ctx, &path) {
            Ok(Some(classified)) => classified,
            Ok(None) => continue,
            // The reader refused this archive: it is a row of its own, saying so, rather than a file
            // the scan pretends it never saw.
            Err(DownloadsError::Refused { reason, .. }) => {
                rows.push(ScannedDownload {
                    path: entry.path,
                    file_name: entry.name.clone(),
                    size: entry.marker.map(|marker| marker.0).unwrap_or_default(),
                    sha256,
                    game_id: String::new(),
                    kind: "refused".into(),
                    reason,
                    nexus_mod_id: nexus_mod_id(&entry.name),
                    catalog_item_id: None,
                    catalog_item_name: None,
                    already_in_library: false,
                });
                continue;
            }
            Err(error) => return Err(error),
        };
        let already_in_library = content_store::contains_hash(ctx, &sha256)?;
        rows.push(ScannedDownload {
            path: entry.path,
            file_name: entry.name.clone(),
            size: entry.marker.map(|marker| marker.0).unwrap_or_default(),
            sha256,
            game_id: classified.game_id,
            kind: classified.kind,
            reason: classified.reason,
            nexus_mod_id: nexus_mod_id(&entry.name),
            catalog_item_id: classified
                .catalog_item
                .as_ref()
                .map(|item| item.item_id.clone()),
            catalog_item_name: classified
                .catalog_item
                .as_ref()
                .map(|item| item.item_name.clone()),
            already_in_library,
        });
    }
    Ok(rows)
}

/// A file in the Downloads folder that is the one a `manual_link` entry names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundDownload {
    pub file_name: String,
    /// The file's path as the player's system spells it.
    pub path: String,
    pub size: u64,
}

/// A narrow look for one manual download: the player pressed "Open page" for one entry, so the
/// folder is asked for the newest file that entry names, until the dialog closes.
///
/// It reads the names and sizes in one folder and nothing else: no subfolder, and no file is
/// opened, moved or deleted. A file is only offered once two looks see the same size, so a browser
/// still writing it is left alone, and a partial download is skipped by its extension. The
/// "Notice mod downloads" setting does not have to be on: the player started this for one file.
#[derive(Debug, Clone)]
pub struct ManualDownloadLook {
    folder: PathBuf,
    /// The size each file that matched had at the previous look.
    sizes: HashMap<String, u64>,
}

impl ManualDownloadLook {
    /// Start in the folder chosen for "Notice mod downloads", or the platform Downloads folder.
    pub fn start(ctx: &Ctx) -> Result<Self, DownloadsError> {
        Ok(Self {
            folder: folder(ctx)?,
            sizes: HashMap::new(),
        })
    }

    /// Look in `folder` rather than the setting's.
    pub fn in_folder(folder: PathBuf) -> Self {
        Self {
            folder,
            sizes: HashMap::new(),
        }
    }

    /// The folder being looked in.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The newest file `asset` names that is not still being written, if there is one. An
    /// unreadable folder is an error, never "no file": the caller has to say it could not look.
    pub fn look(&mut self, asset: &str) -> Result<Option<FoundDownload>, DownloadsError> {
        let mut sizes = HashMap::new();
        let mut newest: Option<(u128, FoundDownload)> = None;
        for entry in read_folder(&self.folder)? {
            if is_partial(&entry.name)
                || !crate::catalog_install::manual_file_name_matches(asset, &entry.name)
            {
                continue;
            }
            // A file whose size cannot be read cannot be known to be complete.
            let Some((size, modified)) = entry.marker else {
                continue;
            };
            sizes.insert(entry.name.clone(), size);
            if self.sizes.get(&entry.name) != Some(&size) {
                // Still being written: not offered yet.
                continue;
            }
            let found = FoundDownload {
                file_name: entry.name,
                path: entry.path,
                size,
            };
            if newest.as_ref().is_none_or(|(at, _)| modified > *at) {
                newest = Some((modified, found));
            }
        }
        self.sizes = sizes;
        Ok(newest.map(|(_, found)| found))
    }
}

/// The Nexus mod id a download name suggests (`<name>-<modId>-<version>-<unixTimestamp>.<ext>`).
/// It is a label only and never decides what the file is.
pub fn nexus_mod_id(file_name: &str) -> Option<String> {
    let stem = Path::new(file_name).file_stem()?.to_str()?;
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() < 4 {
        return None;
    }
    if !parts.last()?.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // The rightmost numeric part before the timestamp is the mod id; the parts between it and the
    // timestamp are the version, which may itself contain dashes.
    let mod_index = (1..parts.len() - 2)
        .rev()
        .find(|&index| parts[index].bytes().all(|byte| byte.is_ascii_digit()))?;
    if parts[mod_index].is_empty() || parts[mod_index + 1..parts.len() - 1].is_empty() {
        return None;
    }
    if parts[..mod_index].join("-").is_empty() {
        return None;
    }
    Some(parts[mod_index].to_string())
}

// ---------------------------------------------------------------------------
// Folder reading and stored state
// ---------------------------------------------------------------------------

struct FolderEntry {
    name: String,
    path: String,
    marker: Option<(u64, u128)>,
}

fn read_folder(folder: &Path) -> Result<Vec<FolderEntry>, DownloadsError> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(DownloadsError::Folder {
                folder: folder.display().to_string(),
                error: error.to_string(),
            })
        }
    };
    let mut rows = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| DownloadsError::Folder {
            folder: folder.display().to_string(),
            error: error.to_string(),
        })?;
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // A symlink is not a download Agora created or should follow.
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let marker = std::fs::metadata(entry.path()).ok().map(|metadata| {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            (metadata.len(), modified)
        });
        rows.push(FolderEntry {
            name,
            path: entry.path().to_string_lossy().to_string(),
            marker,
        });
    }
    rows.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(rows)
}

fn looks_like_archive(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            ARCHIVE_EXTENSIONS
                .iter()
                .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
        .unwrap_or(false)
}

fn is_partial(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            PARTIAL_EXTENSIONS
                .iter()
                .any(|partial| extension.eq_ignore_ascii_case(partial))
        })
        .unwrap_or(false)
}

fn stored_notices(ctx: &Ctx) -> Result<Vec<StoredDownload>, DownloadsError> {
    let value = SettingsService::new(ctx.clone()).get(DOWNLOAD_NOTICES_SETTING)?;
    match value {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(value) => serde_json::from_value(value)
            .map_err(|error| DownloadsError::MalformedNotices(error.to_string())),
    }
}

fn save_notices(ctx: &Ctx, notices: &[StoredDownload]) -> Result<(), DownloadsError> {
    let value = serde_json::to_value(notices)
        .map_err(|error| DownloadsError::MalformedNotices(error.to_string()))?;
    SettingsService::new(ctx.clone()).set(DOWNLOAD_NOTICES_SETTING, &value)?;
    Ok(())
}

fn stored_ignored(ctx: &Ctx) -> Result<HashSet<String>, DownloadsError> {
    let value = SettingsService::new(ctx.clone()).get(IGNORED_DOWNLOADS_SETTING)?;
    match value {
        None | Some(serde_json::Value::Null) => Ok(HashSet::new()),
        Some(serde_json::Value::Array(values)) => values
            .into_iter()
            .map(|value| {
                value.as_str().map(str::to_string).ok_or_else(|| {
                    DownloadsError::MalformedIgnored("expected a list of SHA-256 strings".into())
                })
            })
            .collect(),
        Some(_) => Err(DownloadsError::MalformedIgnored(
            "expected a list of SHA-256 strings".into(),
        )),
    }
}

fn save_ignored(ctx: &Ctx, ignored: &HashSet<String>) -> Result<(), DownloadsError> {
    let mut values: Vec<&str> = ignored.iter().map(String::as_str).collect();
    values.sort_unstable();
    let value = serde_json::json!(values);
    SettingsService::new(ctx.clone()).set(IGNORED_DOWNLOADS_SETTING, &value)?;
    Ok(())
}

fn checked_hash(sha256: &str) -> Result<String, DownloadsError> {
    let sha256 = sha256.trim().to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(DownloadsError::NotFound(sha256));
    }
    Ok(sha256)
}

#[cfg(test)]
mod tests {
    #[test]
    fn watcher_does_not_republish_an_icon_replaced_and_collected_after_its_read() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_testing(dir.path().to_path_buf());
        ctx.test_seams
            .set_object_grace(Some(std::time::Duration::ZERO));
        let path = dir.path().join("mod.jar");
        std::fs::write(&path, b"a mod").unwrap();
        let id = content_store::add_file(&ctx, &path, None, None)
            .unwrap()
            .item()
            .item_id
            .clone();
        let image = |byte| [b"\x89PNG\r\n\x1a\n".as_slice(), &[byte; 16]].concat();
        assert!(crate::library::save_icon(&ctx, &id, &image(1)).unwrap());
        let watcher_read = content_store::get_item(&ctx, &id).unwrap();
        let a = watcher_read.icon_sha256.as_ref().unwrap();

        // Run the other writer and the sweep before the watcher publishes its earlier read.
        assert!(crate::library::save_icon(&ctx, &id, &image(2)).unwrap());
        let with_b = content_store::get_item(&ctx, &id).unwrap();
        let b = with_b.icon_sha256.unwrap();
        assert_ne!(a, &b);
        let report = content_store::collect::collect_with_ctx(&ctx, &Default::default());
        assert!(report.deleted.contains(a), "{}", report.summary());
        assert!(!ctx.paths.content_object_path(a).exists());

        content_store::record_watched_download_game(&ctx, &watcher_read, "minecraft").unwrap();
        let item = content_store::get_item(&ctx, &id).unwrap();
        assert_eq!(
            item.icon_sha256.as_deref(),
            Some(b.as_str()),
            "watcher republished collected icon A"
        );
        assert_eq!(item.game_id, with_b.game_id);
    }
    use super::*;

    #[test]
    fn nexus_label_reads_name_mod_id_version_and_timestamp() {
        assert_eq!(
            nexus_mod_id("JourneyMap-32274-5.9.7-1699999999.jar").as_deref(),
            Some("32274")
        );
        assert_eq!(
            nexus_mod_id("Some Mod-1234-1.0.0-beta-1700000000.zip").as_deref(),
            Some("1234")
        );
        assert_eq!(nexus_mod_id("my-mod.zip"), None);
        assert_eq!(nexus_mod_id("Alpha-42.7z"), None);
    }

    #[test]
    fn only_common_mod_extensions_are_looked_at() {
        for name in ["a.zip", "a.7Z", "a.rar", "a.jar", "a.mrpack"] {
            assert!(looks_like_archive(name), "{name}");
        }
        for name in ["a.txt", "a.exe", "a.zip.part", "a.zip.crdownload", "a"] {
            assert!(!looks_like_archive(name) || is_partial(name), "{name}");
        }
    }

    #[test]
    fn declarative_layout_recognises_fomod_and_markers() {
        let layout = ContentLayout {
            data_path: agora_game_api::RelPath::new("Data").unwrap(),
            data_markers: vec![
                "*.esp".into(),
                "*.esm".into(),
                "*.esl".into(),
                "*.bsa".into(),
                "meshes".into(),
                "textures".into(),
            ],
            root_markers: vec!["*.exe".into()],
            thunderstore_bepinex: false,
        };
        let fomod = recognize_with_layout(
            &["fomod/ModuleConfig.xml".into(), "meshes/x.nif".into()],
            &layout,
        )
        .expect("fomod");
        assert_eq!(fomod.kind, "FOMOD installer");
        assert_eq!(fomod.add, DownloadAdd::Archive);

        let modp = recognize_with_layout(&["Cool.esp".into(), "meshes/x.nif".into()], &layout)
            .expect("esp");
        assert_eq!(modp.kind, "game content");
        assert!(modp.reason.contains("Cool.esp"));

        let wrapped = recognize_with_layout(&["Cool/meshes/x.nif".into()], &layout)
            .expect("single wrapper folder is descended");
        assert_eq!(wrapped.kind, "game content");

        assert!(
            recognize_with_layout(&["readme.txt".into(), "photo.jpg".into()], &layout).is_none()
        );
    }
}
