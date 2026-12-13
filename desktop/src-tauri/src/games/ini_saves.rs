//! INI and saves (MASTER_SPEC §26.7): an instance's per-user INI files and its save choice. Owned by
//! the `plugins` slice (the "INI & saves" tab).
//!
//! Each command is an adapter over `agora_core::game_ini` and `game_saves`: the same functions
//! `agora games instance ini|saves` calls, so the desktop and the CLI cannot disagree about a key's
//! value or which save folder the game uses. A core error reaches the user as its message.

use agora_core::game_ini::{self, IniFile, IniRead, IniSource};
use agora_core::game_instance::SavesChoice;
use agora_core::game_mod_ini::{self, ModIni, ModIniRead, ModIniSource};
use agora_core::game_saves::{self, SaveFolder, SavesStatus, SettingChange};
use agora_core::save_backup::{self, SaveBackup, SaveRestore};
use serde::Serialize;

use super::error::{GamesError, SAVES_FOLDER_IN_USE, SESSION_RUNNING};
use super::plugins::{core_failed, game_definition, run_blocking};

/// The request cannot be done as asked: a save choice that is neither `own` nor `shared`. It is
/// not a core code, so it is named here rather than added to `error.rs`.
const INVALID_REQUEST: &str = "invalid_request";

/// The game definition keeps no per-user files for this instance's store. Retrying the read cannot
/// change that, so the page says so instead of offering "Try again" (L8).
const NO_PER_USER_FILES: &str = agora_core::error_code::ErrorCode::IniNoPerUserFiles.as_str();

/// The refusal a page may offer to override: the game's own session is running for this instance's
/// game and store, so a change to its files can be overwritten when the game saves or exits.
///
/// The one refusal a retry cannot change — the store keeps no per-user files — gets its own code,
/// so the page can say why instead of offering "Try again" (L8).
fn session_running(error: game_ini::IniError) -> GamesError {
    match error {
        error @ game_ini::IniError::SessionRunning { .. } => {
            GamesError::new(SESSION_RUNNING, error.to_string())
        }
        error @ game_ini::IniError::NoPerUserFilesForStore { .. } => {
            GamesError::new(NO_PER_USER_FILES, error.to_string())
        }
        other => core_failed(other),
    }
}

/// [`session_running`] for the save choice, which reports the same refusal inside its own error.
fn save_choice_failed(error: game_saves::SavesError) -> GamesError {
    match &error {
        game_saves::SavesError::Ini(game_ini::IniError::SessionRunning { .. }) => {
            GamesError::new(SESSION_RUNNING, error.to_string())
        }
        _ => core_failed(error),
    }
}

/// [`session_running`] for a mod's INI file, which reports the same refusal as a lock error carrying
/// core's `ERR_INSTANCE_RUNNING`.
fn mod_ini_failed(error: game_mod_ini::ModIniError) -> GamesError {
    let running = matches!(
        &error,
        game_mod_ini::ModIniError::Lock(inner) if inner.code() == "ERR_INSTANCE_RUNNING"
    );
    if running {
        return GamesError::new(SESSION_RUNNING, error.to_string());
    }
    core_failed(error)
}

// ---------------------------------------------------------------------------
// INI files
// ---------------------------------------------------------------------------

/// One per-user file the game keeps for the instance's store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IniFileRow {
    /// The file's name inside the instance, as the game names it (for example `Skyrim.ini`).
    pub instance_path: String,
    /// Whether the instance has its own copy of the file yet. A copy is made on the first edit.
    pub copy_exists: bool,
    /// Where the game keeps its own file for this store.
    pub game_file: String,
    pub game_file_exists: bool,
}

/// One key of an INI file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IniEntryRow {
    pub section: String,
    pub key: String,
    pub value: String,
}

/// A file as the instance sees it: its keys, and where they came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IniContents {
    pub instance_path: String,
    /// `copy` (the instance's own file), `game_file` (the game's file, as the instance has no copy
    /// yet) or `nothing` (neither exists, so the file reads as empty).
    pub source: String,
    pub entries: Vec<IniEntryRow>,
}

/// The instance's INI files, and the file the request named, if one was named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IniView {
    pub files: Vec<IniFileRow>,
    /// Set when the request named a file. Reading never creates the instance's copy.
    pub contents: Option<IniContents>,
}

/// A key set or removed, with the file as it is after the change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IniChange {
    /// Whether the file actually changed. False when the key already had that value.
    pub changed: bool,
    pub view: IniView,
}

fn ini_source_name(source: IniSource) -> &'static str {
    match source {
        IniSource::Copy => "copy",
        IniSource::GameFile => "game_file",
        IniSource::Nothing => "nothing",
    }
}

fn ini_file_row(file: &IniFile) -> IniFileRow {
    IniFileRow {
        instance_path: file.instance_path.clone(),
        copy_exists: file.copy_exists,
        game_file: file.game_file.display().to_string(),
        game_file_exists: file.game_file_exists,
    }
}

fn ini_contents(read: IniRead) -> IniContents {
    IniContents {
        instance_path: read.instance_path,
        source: ini_source_name(read.source).to_string(),
        entries: read
            .document
            .entries()
            .into_iter()
            .map(|entry| IniEntryRow {
                section: entry.section,
                key: entry.key,
                value: entry.value,
            })
            .collect(),
    }
}

/// The INI files an instance's store has, and the named file's keys when a file is named. An
/// empty `file` is refused by core as a bad path, not read as "no file".
#[tauri::command]
pub async fn games_ini_get(
    app: tauri::AppHandle,
    instance_id: String,
    file: Option<String>,
) -> Result<IniView, GamesError> {
    run_blocking(app, "Reading the INI files", move |ctx| {
        game_definition!(&ctx, &instance_id, definition);
        let files = game_ini::list_files(&ctx, &instance_id, definition).map_err(core_failed)?;
        let contents = match file {
            None => None,
            Some(name) => {
                let read =
                    game_ini::read(&ctx, &instance_id, definition, &name).map_err(core_failed)?;
                Some(ini_contents(read))
            }
        };
        Ok(IniView {
            files: files.iter().map(ini_file_row).collect(),
            contents,
        })
    })
    .await
}

/// Set a key in one of the instance's INI files, or remove it when `value` is `None` (the CLI's
/// `--unset`). Refused while the game is running, unless `while_running` is the user's answer.
/// Returns the file as it is after the change.
#[tauri::command]
pub async fn games_ini_set(
    app: tauri::AppHandle,
    instance_id: String,
    file: String,
    section: String,
    key: String,
    value: Option<String>,
    while_running: Option<bool>,
) -> Result<IniChange, GamesError> {
    let while_running = while_running.unwrap_or(false);
    run_blocking(app, "Changing the INI file", move |ctx| {
        game_definition!(&ctx, &instance_id, definition);
        let changed = match &value {
            Some(value) => game_ini::set_value_while_running(
                &ctx,
                &instance_id,
                definition,
                &file,
                &section,
                &key,
                value,
                while_running,
            ),
            None => game_ini::unset_value_while_running(
                &ctx,
                &instance_id,
                definition,
                &file,
                &section,
                &key,
                while_running,
            ),
        }
        .map_err(session_running)?;
        let files = game_ini::list_files(&ctx, &instance_id, definition).map_err(core_failed)?;
        let read = game_ini::read(&ctx, &instance_id, definition, &file).map_err(core_failed)?;
        Ok(IniChange {
            changed,
            view: IniView {
                files: files.iter().map(ini_file_row).collect(),
                contents: Some(ini_contents(read)),
            },
        })
    })
    .await
}

// ---------------------------------------------------------------------------
// INI files that mods ship
// ---------------------------------------------------------------------------

/// An INI file a mod ships, as this instance sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModIniRow {
    /// The path inside the game folder, with forward slashes.
    pub path: String,
    /// The content item's id. Empty for an override that no mod ships any more.
    pub mod_id: String,
    /// The mod's name. Empty for an override that no mod ships any more.
    pub mod_name: String,
    /// Whether the instance has its own copy in `overrides/`.
    pub overridden: bool,
    /// A later enabled mod that ships the same path, when one explains the file.
    pub shadowed_by: Option<String>,
    /// The game wrote this file since the override or mod file, so the game's copy is what runs.
    pub game_changed: bool,
    /// False when the mod is turned off, or no mod ships the file any more.
    pub mod_enabled: bool,
}

fn mod_ini_row(row: &ModIni) -> ModIniRow {
    ModIniRow {
        path: row.path.clone(),
        mod_id: row.mod_id.clone(),
        mod_name: row.mod_name.clone(),
        overridden: row.overridden,
        shadowed_by: row.shadowed_by.clone(),
        game_changed: row.game_changed,
        mod_enabled: row.mod_enabled,
    }
}

fn mod_ini_source_name(source: ModIniSource) -> &'static str {
    match source {
        ModIniSource::Writable => "writable",
        ModIniSource::Override => "override",
        ModIniSource::Mod => "mod",
    }
}

fn mod_ini_contents(read: ModIniRead) -> IniContents {
    IniContents {
        instance_path: read.path,
        source: mod_ini_source_name(read.source).to_string(),
        entries: read
            .document
            .entries()
            .into_iter()
            .map(|entry| IniEntryRow {
                section: entry.section,
                key: entry.key,
                value: entry.value,
            })
            .collect(),
    }
}

fn mod_ini_rows(rows: Vec<ModIni>) -> Vec<ModIniRow> {
    rows.iter().map(mod_ini_row).collect()
}

/// The INI files the instance's enabled mods ship, with any instance overrides listed too.
#[tauri::command]
pub async fn games_mod_inis_list(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<Vec<ModIniRow>, GamesError> {
    run_blocking(app, "Reading the mod INI files", move |ctx| {
        let rows = game_mod_ini::list_mod_inis(&ctx, &instance_id).map_err(core_failed)?;
        Ok(mod_ini_rows(rows))
    })
    .await
}

/// One mod INI file's keys: the instance's copy when it has one, otherwise the mod's file.
#[tauri::command]
pub async fn games_mod_ini_get(
    app: tauri::AppHandle,
    instance_id: String,
    path: String,
) -> Result<IniContents, GamesError> {
    run_blocking(app, "Reading the mod INI file", move |ctx| {
        let read = game_mod_ini::read_mod_ini(&ctx, &instance_id, &path).map_err(core_failed)?;
        Ok(mod_ini_contents(read))
    })
    .await
}

/// Set a key in the instance's copy of a mod's INI file, or remove it when `value` is `None`. The
/// stored mod is never changed.
#[tauri::command]
pub async fn games_mod_ini_set(
    app: tauri::AppHandle,
    instance_id: String,
    path: String,
    section: String,
    key: String,
    value: Option<String>,
    while_running: Option<bool>,
) -> Result<IniContents, GamesError> {
    let while_running = while_running.unwrap_or(false);
    run_blocking(app, "Saving the mod INI file", move |ctx| {
        match &value {
            Some(value) => game_mod_ini::set_mod_ini_value_while_running(
                &ctx,
                &instance_id,
                &path,
                &section,
                &key,
                value,
                while_running,
            ),
            None => game_mod_ini::unset_mod_ini_value_while_running(
                &ctx,
                &instance_id,
                &path,
                &section,
                &key,
                while_running,
            ),
        }
        .map_err(mod_ini_failed)?;
        let read = game_mod_ini::read_mod_ini(&ctx, &instance_id, &path).map_err(core_failed)?;
        Ok(mod_ini_contents(read))
    })
    .await
}

/// Remove the instance's copy of a mod's INI file, so the mod's own file is used again.
#[tauri::command]
pub async fn games_mod_ini_reset(
    app: tauri::AppHandle,
    instance_id: String,
    path: String,
    while_running: Option<bool>,
) -> Result<Vec<ModIniRow>, GamesError> {
    let while_running = while_running.unwrap_or(false);
    run_blocking(app, "Resetting the mod INI file", move |ctx| {
        game_mod_ini::reset_mod_ini_while_running(&ctx, &instance_id, &path, while_running)
            .map_err(core_failed)?;
        let rows = game_mod_ini::list_mod_inis(&ctx, &instance_id).map_err(core_failed)?;
        Ok(mod_ini_rows(rows))
    })
    .await
}

/// Adopt the game's version of a mod INI: copy the game's writable copy into the override.
#[tauri::command]
pub async fn games_mod_ini_keep_game_version(
    app: tauri::AppHandle,
    instance_id: String,
    path: String,
    while_running: Option<bool>,
) -> Result<Vec<ModIniRow>, GamesError> {
    let while_running = while_running.unwrap_or(false);
    run_blocking(app, "Keeping the game's mod INI version", move |ctx| {
        game_mod_ini::keep_game_version_while_running(&ctx, &instance_id, &path, while_running)
            .map_err(core_failed)?;
        let rows = game_mod_ini::list_mod_inis(&ctx, &instance_id).map_err(core_failed)?;
        Ok(mod_ini_rows(rows))
    })
    .await
}

/// Go back to the instance's own version: move the game's writable copy aside.
#[tauri::command]
pub async fn games_mod_ini_restore_mine(
    app: tauri::AppHandle,
    instance_id: String,
    path: String,
    while_running: Option<bool>,
) -> Result<Vec<ModIniRow>, GamesError> {
    let while_running = while_running.unwrap_or(false);
    run_blocking(app, "Restoring your mod INI version", move |ctx| {
        game_mod_ini::restore_mine_while_running(&ctx, &instance_id, &path, while_running)
            .map_err(core_failed)?;
        let rows = game_mod_ini::list_mod_inis(&ctx, &instance_id).map_err(core_failed)?;
        Ok(mod_ini_rows(rows))
    })
    .await
}

// ---------------------------------------------------------------------------
// Saves
// ---------------------------------------------------------------------------

/// One save folder: its path, how many saves it holds and the newest one's time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveFolderRow {
    pub path: String,
    /// False when the folder has not been made yet. That is not an error: the game makes it.
    pub exists: bool,
    pub saves: Option<usize>,
    /// The newest save's modification time, RFC 3339 in UTC.
    pub newest: Option<String>,
}

/// The instance's save choice, its two folders, and the game's setting that points at one of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavesView {
    pub instance_id: String,
    /// `own` (the instance's own saves) or `shared` (the game's shared save folder).
    pub choice: String,
    /// The folder the game reads and writes for this instance.
    pub in_use: SaveFolderRow,
    /// The other folder. Its saves stay where they are when the choice changes.
    pub other: Option<SaveFolderRow>,
    /// The per-user file that holds the game's save setting, and `section/key` of the setting.
    pub setting_file: String,
    pub setting: String,
    /// The setting's value as the instance sees it. `None` when the key is not set.
    pub setting_value: Option<String>,
    pub setting_source: String,
}

/// What a change of the save choice did to the game's setting, in words the UI can show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingChangeRow {
    /// `set`, `unchanged`, `restored`, `removed`, `left_alone` or `nothing_recorded`.
    pub action: String,
    /// The value the setting holds now, when it holds one.
    pub value: Option<String>,
}

/// A change of the save choice, with the saves view as it is after the change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavesChange {
    /// The choice before the change: `own` or `shared`.
    pub previous: String,
    pub setting: SettingChangeRow,
    pub saves: SavesView,
}

fn save_folder_row(folder: &SaveFolder) -> SaveFolderRow {
    SaveFolderRow {
        path: folder.path.display().to_string(),
        exists: folder.exists,
        saves: folder.saves,
        newest: folder.newest.clone(),
    }
}

fn saves_view(status: &SavesStatus) -> SavesView {
    SavesView {
        instance_id: status.instance_id.clone(),
        choice: status.choice.as_str().to_string(),
        in_use: save_folder_row(&status.in_use),
        other: status.other.as_ref().map(save_folder_row),
        setting_file: status.setting_file.clone(),
        setting: status.setting.clone(),
        setting_value: status.setting_value.clone(),
        setting_source: ini_source_name(status.setting_source).to_string(),
    }
}

fn setting_change_row(change: &SettingChange) -> SettingChangeRow {
    let (action, value) = match change {
        SettingChange::NoSetting => ("no_setting", None),
        SettingChange::Set { value } => ("set", Some(value.clone())),
        SettingChange::Unchanged => ("unchanged", None),
        SettingChange::Restored { value } => ("restored", Some(value.clone())),
        SettingChange::Removed => ("removed", None),
        SettingChange::LeftAlone { now } => ("left_alone", now.clone()),
        SettingChange::NothingRecorded => ("nothing_recorded", None),
    };
    SettingChangeRow {
        action: action.to_string(),
        value,
    }
}

/// A save choice from the request. Only the two names the CLI accepts; anything else is refused
/// before core is asked, so no folder is touched for a choice Agora does not know.
fn parse_choice(choice: &str) -> Result<SavesChoice, GamesError> {
    match choice {
        "own" => Ok(SavesChoice::Own),
        "shared" => Ok(SavesChoice::Shared),
        other => Err(GamesError::new(
            INVALID_REQUEST,
            format!("'{other}' is not a save choice: use own or shared."),
        )),
    }
}

/// The instance's save choice, its folders, and the game's save setting as the instance sees it.
#[tauri::command]
pub async fn games_saves_get(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<SavesView, GamesError> {
    run_blocking(app, "Reading the save choice", move |ctx| {
        game_definition!(&ctx, &instance_id, definition);
        let status = game_saves::status(&ctx, &instance_id, definition).map_err(core_failed)?;
        Ok(saves_view(&status))
    })
    .await
}

/// Make the instance's save choice `own` or `shared`. Never moves, copies or deletes a save. Refused
/// while the game is running.
#[tauri::command]
pub async fn games_saves_set(
    app: tauri::AppHandle,
    instance_id: String,
    choice: String,
    while_running: Option<bool>,
) -> Result<SavesChange, GamesError> {
    let wanted = parse_choice(&choice)?;
    let while_running = while_running.unwrap_or(false);
    run_blocking(app, "Changing the save choice", move |ctx| {
        game_definition!(&ctx, &instance_id, definition);
        let change = game_saves::set_choice_while_running(
            &ctx,
            &instance_id,
            definition,
            wanted,
            while_running,
        )
        .map_err(save_choice_failed)?;
        let status = game_saves::status(&ctx, &instance_id, definition).map_err(core_failed)?;
        Ok(SavesChange {
            previous: change.previous.as_str().to_string(),
            setting: setting_change_row(&change.setting),
            saves: saves_view(&status),
        })
    })
    .await
}

// ---------------------------------------------------------------------------
// Save backups taken before a crash test
// ---------------------------------------------------------------------------

/// One Agora-owned backup of an instance's save folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveBackupRow {
    pub id: String,
    /// RFC 3339 in UTC.
    pub created_at: String,
    /// The folder the files were copied from.
    pub source: String,
    pub file_count: usize,
    pub bytes: u64,
}

/// What a restore put back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveRestoreRow {
    pub backup_id: String,
    /// The save folder the files went back into.
    pub folder: String,
    /// Files written, including ones already identical.
    pub restored: usize,
    /// Current files kept beside their backed-up copies, as `.before-restore`.
    pub kept_current: Vec<String>,
}

fn save_backup_row(backup: &SaveBackup) -> SaveBackupRow {
    SaveBackupRow {
        id: backup.id.clone(),
        created_at: backup.created_at.clone(),
        source: backup.source.display().to_string(),
        file_count: backup.file_count,
        bytes: backup.bytes,
    }
}

/// Copy the instance's save folder into an Agora-owned backup before a crash test, and report how
/// large the copy was. The folder comes from the game's declared save location, never a guess.
///
/// The backup is also recorded for the session in the database, so the answer screen still offers
/// Restore after the user's settings are cleared.
#[tauri::command]
pub async fn games_saves_backup(
    app: tauri::AppHandle,
    instance_id: String,
    session_id: String,
) -> Result<SaveBackupRow, GamesError> {
    run_blocking(app, "Backing up the saves", move |ctx| {
        game_definition!(&ctx, &instance_id, definition);
        let backup = save_backup::backup(&ctx, &instance_id, definition).map_err(core_failed)?;
        let conn = ctx.db().map_err(core_failed)?;
        save_backup::set_session_backup(&conn, &instance_id, &session_id, &backup.id)
            .map_err(core_failed)?;
        Ok(save_backup_row(&backup))
    })
    .await
}

/// The backup recorded for one session's test, or `None` when there is none.
#[tauri::command]
pub async fn games_saves_backup_for_session(
    app: tauri::AppHandle,
    instance_id: String,
    session_id: String,
) -> Result<Option<String>, GamesError> {
    run_blocking(app, "Reading the save backup", move |ctx| {
        let conn = ctx.db().map_err(core_failed)?;
        save_backup::session_backup(&conn, &instance_id, &session_id).map_err(core_failed)
    })
    .await
}

/// Every finished save backup for an instance, newest first.
#[tauri::command]
pub async fn games_saves_backups(
    app: tauri::AppHandle,
    instance_id: String,
) -> Result<Vec<SaveBackupRow>, GamesError> {
    run_blocking(app, "Reading the save backups", move |ctx| {
        let backups = save_backup::list(&ctx, &instance_id).map_err(core_failed)?;
        Ok(backups.iter().map(save_backup_row).collect())
    })
    .await
}

/// Put a save backup back. Never deletes: a current file of the same name is kept beside its
/// backed-up copy, and saves made after the backup are left alone.
///
/// `while_running` is the user's explicit answer to a refusal: this instance's game, or another
/// instance's that saves into the same folder, is running. Without it a live game refuses.
#[tauri::command]
pub async fn games_saves_restore(
    app: tauri::AppHandle,
    instance_id: String,
    backup_id: String,
    while_running: Option<bool>,
) -> Result<SaveRestoreRow, GamesError> {
    let while_running = while_running.unwrap_or(false);
    run_blocking(app, "Restoring the saves", move |ctx| {
        game_definition!(&ctx, &instance_id, definition);
        let restore = match save_backup::restore_while_running(
            &ctx,
            &instance_id,
            definition,
            &backup_id,
            while_running,
        ) {
            Ok(restore) => restore,
            // The one refusal the page may override: it asks, then calls again with the answer.
            Err(error @ save_backup::SaveBackupError::SaveFolderInUse { .. }) => {
                return Err(GamesError::new(SAVES_FOLDER_IN_USE, error.to_string()))
            }
            Err(error) => return Err(core_failed(error)),
        };
        Ok(save_restore_row(&restore))
    })
    .await
}

fn save_restore_row(restore: &SaveRestore) -> SaveRestoreRow {
    SaveRestoreRow {
        backup_id: restore.backup_id.clone(),
        folder: restore.folder.display().to_string(),
        restored: restore.restored,
        kept_current: restore.kept_current.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::games::error::CORE_FAILED;
    use agora_core::game_ini::IniDocument;

    fn folder(exists: bool, saves: usize) -> SaveFolder {
        SaveFolder {
            path: std::path::PathBuf::from(
                "C:/Users/player/Documents/My Games/Skyrim Special Edition/Saves",
            ),
            exists,
            saves: Some(saves),
            newest: None,
        }
    }

    #[test]
    fn only_own_and_shared_are_save_choices() {
        assert_eq!(parse_choice("own").unwrap(), SavesChoice::Own);
        assert_eq!(parse_choice("shared").unwrap(), SavesChoice::Shared);
    }

    /// A page can only offer the retry if the running game's refusal is its own code, and only that
    /// refusal: every other failure must stay a plain core failure.
    #[test]
    fn a_running_game_refusal_carries_the_code_the_page_overrides() {
        let running = game_ini::IniError::SessionRunning {
            game: "skyrim-se".into(),
            store: "steam".into(),
            instance: "playing".into(),
        };
        let error = session_running(running);
        assert_eq!(error.code, SESSION_RUNNING);
        assert!(error.message.contains("playing"), "{}", error.message);

        let other = session_running(game_ini::IniError::Invalid("not a key".into()));
        assert_eq!(other.code, CORE_FAILED);
        assert_eq!(other.core_code, None);

        let choice = save_choice_failed(game_saves::SavesError::Ini(
            game_ini::IniError::SessionRunning {
                game: "skyrim-se".into(),
                store: "steam".into(),
                instance: "playing".into(),
            },
        ));
        assert_eq!(choice.code, SESSION_RUNNING);
        let not_running = save_choice_failed(game_saves::SavesError::NotFound("gone".into()));
        assert_eq!(not_running.code, CORE_FAILED);

        let mod_ini = mod_ini_failed(game_mod_ini::ModIniError::Lock(
            agora_core::error::LauncherError::Generic {
                code: "ERR_INSTANCE_RUNNING".into(),
                message: "The game is running in 'inst-1'".into(),
            },
        ));
        assert_eq!(mod_ini.code, SESSION_RUNNING);
        let mod_ini_other = mod_ini_failed(game_mod_ini::ModIniError::Other("nope".into()));
        assert_eq!(mod_ini_other.code, CORE_FAILED);
    }

    #[test]
    fn a_choice_that_is_not_exactly_own_or_shared_is_refused_with_its_code() {
        // Hostile input: empty, padded, wrong case, a plural, a path, and a near miss. None of
        // them may fall through to a folder.
        for bad in [
            "",
            " own",
            "own ",
            "Own",
            "SHARED",
            "both",
            "own/shared",
            "..",
            "sh\u{0}ared",
        ] {
            let error = parse_choice(bad).expect_err(bad);
            assert_eq!(error.code, INVALID_REQUEST, "for {bad:?}");
            assert!(error.message.contains("use own or shared"), "for {bad:?}");
            assert_eq!(error.core_code, None);
        }
    }

    #[test]
    fn every_core_setting_action_has_a_named_row() {
        let cases = [
            (SettingChange::NoSetting, "no_setting", None),
            (SettingChange::Set { value: "a".into() }, "set", Some("a")),
            (SettingChange::Unchanged, "unchanged", None),
            (
                SettingChange::Restored { value: "b".into() },
                "restored",
                Some("b"),
            ),
            (SettingChange::Removed, "removed", None),
            (
                SettingChange::LeftAlone {
                    now: Some("c".into()),
                },
                "left_alone",
                Some("c"),
            ),
            (SettingChange::LeftAlone { now: None }, "left_alone", None),
            (SettingChange::NothingRecorded, "nothing_recorded", None),
        ];
        for (change, action, value) in cases {
            let row = setting_change_row(&change);
            assert_eq!(row.action, action);
            assert_eq!(row.value.as_deref(), value);
        }
    }

    #[test]
    fn a_missing_save_folder_reads_as_not_made_yet_not_as_an_error() {
        let row = save_folder_row(&folder(false, 0));
        assert!(!row.exists);
        assert_eq!(row.saves, Some(0));
        assert!(row.path.ends_with("Saves"));
    }

    #[test]
    fn each_ini_source_has_its_own_name() {
        assert_eq!(ini_source_name(IniSource::Copy), "copy");
        assert_eq!(ini_source_name(IniSource::GameFile), "game_file");
        assert_eq!(ini_source_name(IniSource::Nothing), "nothing");
    }

    #[test]
    fn ini_contents_keep_every_key_in_file_order() {
        let read = IniRead {
            instance_path: "Skyrim.ini".to_string(),
            source: IniSource::GameFile,
            document: IniDocument::parse(
                b"[General]\r\nsLanguage=ENGLISH\r\n[Display]\nfGamma=1.0\n",
            ),
        };
        let contents = ini_contents(read);
        assert_eq!(contents.source, "game_file");
        let keys: Vec<(&str, &str, &str)> = contents
            .entries
            .iter()
            .map(|e| (e.section.as_str(), e.key.as_str(), e.value.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("General", "sLanguage", "ENGLISH"),
                ("Display", "fGamma", "1.0")
            ]
        );
    }

    #[test]
    fn the_saves_view_serialises_with_the_names_the_frontend_reads() {
        let view = SavesView {
            instance_id: "abc".to_string(),
            choice: "own".to_string(),
            in_use: save_folder_row(&folder(true, 2)),
            other: Some(save_folder_row(&folder(false, 0))),
            setting_file: "Skyrim.ini".to_string(),
            setting: "General/sSaveFolder".to_string(),
            setting_value: None,
            setting_source: "nothing".to_string(),
        };
        let json = serde_json::to_value(&view).expect("serialises");
        assert_eq!(json["instanceId"], "abc");
        assert_eq!(json["inUse"]["exists"], true);
        assert!(
            json["settingValue"].is_null(),
            "an unset key is null, not an empty string"
        );
        assert!(json.get("instance_id").is_none());
    }

    #[test]
    fn a_mod_ini_row_uses_the_names_the_frontend_reads() {
        let row = ModIni {
            path: "SKSE/Plugins/tweak.ini".into(),
            mod_id: "item-a".into(),
            mod_name: "Mod A".into(),
            overridden: true,
            shadowed_by: None,
            game_changed: false,
            mod_enabled: true,
        };
        let json = serde_json::to_value(mod_ini_row(&row)).expect("serialises");
        assert_eq!(json["path"], "SKSE/Plugins/tweak.ini");
        assert_eq!(json["modName"], "Mod A");
        assert_eq!(json["overridden"], true);
        assert!(json["shadowedBy"].is_null());
        assert_eq!(json["modEnabled"], true);
        assert!(json.get("mod_name").is_none());
        assert_eq!(mod_ini_source_name(ModIniSource::Override), "override");
        assert_eq!(mod_ini_source_name(ModIniSource::Mod), "mod");
    }
}
