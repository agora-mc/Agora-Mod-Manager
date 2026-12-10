//! User files: the game's own files (configs, saves) that Agora backs up and can restore
//! when a deployment changes them. Owned by the `user_files` slice. A thin adapter over
//! `agora_core::game_user_files`, the service `agora games user-files` calls.

use agora_core::game_user_files::{self, RestoreReport, SessionStatus};
use serde::Serialize;

use super::error::{GamesError, CORE_FAILED, TASK_FAILED, USER_FILES_CONFLICT};

/// The game id is not one Agora supports.
const BAD_GAME: &str = "bad_game";
/// No file-swap session exists for the game and store the request named.
const NO_SESSION: &str = "no_session";

/// The file-swap sessions in progress, or recoverable, for one game (or every game).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserFilesStatus {
    pub sessions: Vec<SessionDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDto {
    pub game_id: String,
    pub store: String,
    pub instance_id: String,
    /// The game is running on the swapped files, so a restore is refused.
    pub running: bool,
    pub files: Vec<SessionFileDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFileDto {
    pub real_path: String,
    /// The game's own file is currently replaced by Agora's copy.
    pub swapped: bool,
}

/// The result of putting a session's files back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreDto {
    pub game_id: String,
    pub store: String,
    pub instance_id: String,
    pub files: Vec<RestoredFileDto>,
    /// What the restore left in place on purpose rather than deleting, one line each.
    pub kept: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoredFileDto {
    pub real_path: String,
    /// The file differed from what Agora last wrote, so its contents were not the same as before.
    pub changed: bool,
    pub original_sha256: Option<String>,
    pub final_sha256: Option<String>,
}

/// The sessions for one game (`game_id`), or for every game when none is given.
#[tauri::command]
pub async fn games_user_files_status(
    app: tauri::AppHandle,
    game_id: Option<String>,
) -> Result<UserFilesStatus, GamesError> {
    tokio::task::spawn_blocking(move || -> Result<UserFilesStatus, GamesError> {
        let ctx = crate::core_context(&app)?;
        let statuses = match game_id {
            None => game_user_files::list_statuses(&ctx, None).map_err(core_failed)?,
            Some(id) => {
                let wanted = id.trim().to_string();
                let game = ctx
                    .games
                    .games()
                    .find(|game| game.id.as_str() == wanted)
                    .ok_or_else(|| unsupported_game(&wanted))?;
                game_user_files::list_statuses(&ctx, Some(&game.id)).map_err(core_failed)?
            }
        };
        Ok(UserFilesStatus {
            sessions: statuses
                .into_iter()
                .map(|(game, store, status)| session_dto(game.as_str(), store.as_str(), status))
                .collect(),
        })
    })
    .await
    .map_err(|_| {
        GamesError::new(
            TASK_FAILED,
            "Reading the user-file sessions did not finish.",
        )
    })?
}

/// Put one session's files back from Agora's backup. Refused while the game runs on them.
/// `force` is the explicit override for a both-changed conflict: the conflict copy is still
/// written first, then the files are put back. Automatic startup recovery never forces.
#[tauri::command]
pub async fn games_user_files_restore(
    app: tauri::AppHandle,
    game_id: String,
    store: String,
    force: Option<bool>,
) -> Result<RestoreDto, GamesError> {
    tokio::task::spawn_blocking(move || -> Result<RestoreDto, GamesError> {
        let ctx = crate::core_context(&app)?;
        restore_session(&ctx, &game_id, &store, force.unwrap_or(false))
    })
    .await
    .map_err(|_| GamesError::new(TASK_FAILED, "Restoring the user files did not finish."))?
}

/// The restore behind [`games_user_files_restore`], through the entry point
/// `agora games user-files restore` uses: the game from the registry, the store a valid store id,
/// and the session journal read by the restore itself. Listing the sessions first would refuse a
/// journal from an older Agora before it reached the forced restore, its documented way out.
fn restore_session(
    ctx: &agora_core::ctx::CoreContext,
    game_id: &str,
    store: &str,
    force: bool,
) -> Result<RestoreDto, GamesError> {
    let wanted_game = game_id.trim().to_string();
    let wanted_store = store.trim().to_string();
    let game = ctx
        .games
        .games()
        .find(|game| game.id.as_str() == wanted_game)
        .ok_or_else(|| unsupported_game(&wanted_game))?;
    let store_id = agora_game_api::StoreId::new(&wanted_store)
        .map_err(|_| no_session(&wanted_game, &wanted_store))?;
    let report = if force {
        game_user_files::restore_forced(ctx, game, &store_id)
    } else {
        game_user_files::restore(ctx, game, &store_id)
    };
    match report {
        Ok(report) => Ok(restore_dto(report)),
        Err(game_user_files::UserFilesError::NoSession { .. }) => {
            Err(no_session(&wanted_game, &wanted_store))
        }
        Err(error) => Err(restore_failed(error)),
    }
}

fn no_session(game: &str, store: &str) -> GamesError {
    GamesError::new(
        NO_SESSION,
        format!(
            "There is no user-file session for {game} in {store}, so there is nothing to restore."
        ),
    )
}

fn unsupported_game(game_id: &str) -> GamesError {
    GamesError::new(
        BAD_GAME,
        format!("Agora does not support a game called '{game_id}'."),
    )
}

fn session_dto(game: &str, store: &str, status: SessionStatus) -> SessionDto {
    SessionDto {
        game_id: game.to_string(),
        store: store.to_string(),
        instance_id: status.instance,
        running: status.running,
        files: status
            .files
            .into_iter()
            .map(|file| SessionFileDto {
                real_path: file.real_path.to_string_lossy().into_owned(),
                swapped: file.swapped,
            })
            .collect(),
    }
}

fn restore_dto(report: RestoreReport) -> RestoreDto {
    RestoreDto {
        game_id: report.game.as_str().to_string(),
        store: report.store.as_str().to_string(),
        instance_id: report.instance_id,
        files: report
            .files
            .into_iter()
            .map(|file| RestoredFileDto {
                real_path: file.real_path.to_string_lossy().into_owned(),
                changed: file.changed,
                original_sha256: file.original_sha256,
                final_sha256: file.final_sha256,
            })
            .collect(),
        kept: report.kept,
    }
}

fn core_failed(error: impl std::fmt::Display) -> GamesError {
    GamesError::new(CORE_FAILED, error.to_string())
}

/// The both-changed conflict gets a code of its own: it is the one core refusal the UI may offer
/// an explicit override for. Every other failure stays a plain core failure.
fn restore_failed(error: game_user_files::UserFilesError) -> GamesError {
    if matches!(error, game_user_files::UserFilesError::Conflict(_)) {
        GamesError::new(USER_FILES_CONFLICT, error.to_string())
            .with_core_code(game_user_files::ERR_USER_FILES_CONFLICT)
    } else {
        core_failed(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_core_conflict_keeps_a_code_the_frontend_can_branch_on() {
        let error = game_user_files::UserFilesError::Conflict("both changed since the swap".into());
        let games = restore_failed(error);
        assert_eq!(games.code, USER_FILES_CONFLICT);
        assert_eq!(
            games.core_code.as_deref(),
            Some(game_user_files::ERR_USER_FILES_CONFLICT)
        );
    }

    /// A session as the journal stores it, read through the same serde shape.
    fn status_from_journal(running: bool) -> SessionStatus {
        serde_json::from_value(serde_json::json!({
            "instance": "inst-9",
            "running": running,
            "files": [{
                "real_path": "C:/Users/me/Documents/My Games/Skyrim.ini",
                "instance_path": "Skyrim.ini",
                "instance_copy_path": "C:/copy/Skyrim.ini",
                "existed": true,
                "written_sha256": "00",
                "swapped": true
            }]
        }))
        .expect("the journal's session shape reads back")
    }

    #[test]
    fn a_session_reports_its_files_and_whether_the_game_runs() {
        let dto = session_dto("skyrim-se", "steam", status_from_journal(true));
        assert_eq!(dto.game_id, "skyrim-se");
        assert_eq!(dto.store, "steam");
        assert_eq!(dto.instance_id, "inst-9");
        assert!(dto.running);
        assert_eq!(dto.files.len(), 1);
        assert!(dto.files[0].swapped);
        assert!(dto.files[0].real_path.ends_with("Skyrim.ini"));
    }

    /// I4: a session journal from before the envelope is refused by the plain listing, but the
    /// forced restore is its documented way out, and the desktop must reach it.
    #[test]
    fn a_forced_restore_reaches_a_journal_from_an_older_agora() {
        let root = std::env::temp_dir().join(format!(
            "agora-desktop-user-files-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let mut builder = agora_core::game_registry::GameRegistry::builder();
        builder
            .add(
                agora_core::game_registry::PackageSource::Compiled {
                    crate_name: "agora-game-creation".to_string(),
                },
                agora_game_creation::game_package(),
            )
            .expect("the Creation Engine package registers");
        let ctx = agora_core::ctx::CoreContext::for_testing(root.clone())
            .with_games(std::sync::Arc::new(builder.build()));
        let path = ctx.paths.user_files_journal_path("skyrim-se", "steam");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let legacy = serde_json::json!({
            "game": "skyrim-se",
            "store": "steam",
            "instance_id": "inst-9",
            "created_at": "2026-11-29T00:00:00Z",
            "running_from": root.join("game"),
            "processes": [],
            "files": [],
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
        assert!(
            game_user_files::list_statuses(&ctx, None).is_err(),
            "the listing refuses the legacy journal"
        );

        let restored = restore_session(&ctx, "skyrim-se", "steam", true);

        let dto = restored.expect("the forced restore read the legacy journal");
        assert_eq!(dto.instance_id, "inst-9");
        assert!(!path.exists(), "the session is settled");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_session_that_is_not_running_says_so() {
        let dto = session_dto("skyrim-se", "gog", status_from_journal(false));
        assert!(!dto.running);
    }
}
