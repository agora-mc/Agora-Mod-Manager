//! How long a deployed file's full path is, for a game that cannot open a long one (S1).
//!
//! The Creation Engine games pass a plain `char` buffer to the Win32 file calls, so a file whose
//! full path reaches Windows' `MAX_PATH` cannot be opened: Skyrim SE died in `strcpy_s` while it
//! scanned `Data\Meshes`, four launches out of four, on a deployment whose folder name ran to 47
//! characters of instance id.
//!
//! The deployment folder's name is now short ([`crate::game_deploy::deployment_leaf`]), which takes
//! up to 31 characters off every deployed path. That is not always enough: the data folder can be
//! deep, and the game's own files are what they are. So a game that says it cannot address long
//! paths ([`agora_game_api::GameDefinition::long_path_aware`] is false) is measured before it
//! launches, and the measurement is a launch check the user may pass with "launch anyway".
//!
//! The result is also kept in the instance folder, so the crash answer after a failed run can say
//! what the launch check found: a crash in `Data\Meshes` is length before it is mods. A folder a
//! launch could not rename is named as the reason when it is, so the advice is to free the folder
//! rather than to move a data folder that may already be as short as it can be.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The longest full path, in UTF-16 code units, that a game which cannot address long paths can
/// open. Windows' `MAX_PATH` is 260 including the terminating null, so 259 characters of path.
/// UTF-16 is what Windows counts, which is why an emoji in a file name costs two.
pub const MAX_FILE_PATH: usize = 259;

/// The file inside an instance folder that keeps what the last launch's check found.
pub const RECORD_FILE: &str = "deployed-paths.json";

/// The code of the launch check's finding, so an adapter can tell this refusal from a warning
/// without matching on the message.
pub const DIAGNOSTIC_CODE: &str = "DEPLOYED_PATH_TOO_LONG";

/// The deployed files whose full path the game cannot open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverLongPaths {
    /// How many deployed files are over the limit.
    pub files_over: usize,
    /// The longest of them, as the full path the game is given.
    pub longest: String,
    /// How long that path is, in UTF-16 code units.
    pub longest_length: usize,
    /// The deployment folder could not be renamed, so it kept its old, longer name and every path
    /// here is that much longer than it would be. The repair is the folder, not the data root.
    #[serde(default)]
    pub folder_kept_its_old_name: bool,
}

impl OverLongPaths {
    /// What is wrong and what to do about it, in words a player reads. The path is named because
    /// it is the one thing that makes the problem obvious; the repair is Agora's own data folder,
    /// which the player chooses. When the deployment folder could not be renamed, though, moving
    /// the data folder would be the wrong advice: closing what holds the folder fixes the paths.
    pub fn message(&self) -> String {
        let files = if self.files_over == 1 {
            "1 deployed file has a path".to_string()
        } else {
            format!("{} deployed files have paths", self.files_over)
        };
        format!(
            "{files} longer than this game can open ({MAX_FILE_PATH} characters). The longest is \
             '{}' at {} characters. {}",
            self.longest,
            self.longest_length,
            self.advice()
        )
    }

    /// What to do about the paths being long, in one sentence. A folder that could not be renamed
    /// is what makes them long, so it is what the player is told to free up.
    pub fn advice(&self) -> &'static str {
        if self.folder_kept_its_old_name {
            "The game's folder could not be renamed to a shorter name, which is what makes these \
             paths long. Close anything using the game's folder and launch again: Agora shortens \
             it then."
        } else {
            "Move Agora's data folder somewhere shorter, such as a folder directly on a drive, \
             then launch again."
        }
    }

    /// The same finding as a launch check: an error, so the launch stops unless the player
    /// chooses to launch anyway.
    pub fn diagnostic(&self) -> agora_game_api::Diagnostic {
        agora_game_api::Diagnostic {
            code: DIAGNOSTIC_CODE.to_string(),
            message: self.message(),
            severity: agora_game_api::DiagnosticSeverity::Error,
            repairs: vec![self.advice().to_string()],
        }
    }
}

/// Measure one deployment: `game_folder` is the folder the game runs from, and `paths` are the
/// files it will see, relative to that folder. `None` when every one fits, which is the ordinary
/// answer.
pub fn over_long_paths<'a>(
    game_folder: &Path,
    paths: impl IntoIterator<Item = &'a str>,
) -> Option<OverLongPaths> {
    let mut files_over = 0usize;
    let mut longest: Option<(String, usize)> = None;
    for path in paths {
        let full = game_folder.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let full = full.display().to_string();
        let length = full.encode_utf16().count();
        if length > MAX_FILE_PATH {
            files_over += 1;
            if longest.as_ref().is_none_or(|(_, seen)| length > *seen) {
                longest = Some((full, length));
            }
        }
    }
    let (longest, longest_length) = longest?;
    Some(OverLongPaths {
        files_over,
        longest,
        longest_length,
        // Whether the folder could be renamed is the deploy's to know, not a measurement's.
        folder_kept_its_old_name: false,
    })
}

/// Keep what the last launch's check found, so a crash answer can quote it. Written on every
/// launch of such a game, with `None` when every path fits: a stale finding would accuse the
/// current deployment, which may be a different one.
pub fn write_record(instance_dir: &Path, finding: Option<&OverLongPaths>) -> std::io::Result<()> {
    let path = record_path(instance_dir);
    let clean = OverLongPaths {
        files_over: 0,
        longest: String::new(),
        longest_length: 0,
        folder_kept_its_old_name: false,
    };
    let bytes = serde_json::to_vec_pretty(finding.unwrap_or(&clean))?;
    std::fs::write(path, bytes)
}

/// What the last launch's check found. `None` when every path fitted, or when no check has run for
/// this instance.
pub fn read_record(instance_dir: &Path) -> std::io::Result<Option<OverLongPaths>> {
    let bytes = match std::fs::read(record_path(instance_dir)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let finding: OverLongPaths = serde_json::from_slice(&bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok((finding.files_over > 0).then_some(finding))
}

fn record_path(instance_dir: &Path) -> PathBuf {
    instance_dir.join(RECORD_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full path of exactly `length` characters, under `root`.
    fn path_of_length(root: &Path, length: usize) -> String {
        let prefix = root.display().to_string();
        let separator = std::path::MAIN_SEPARATOR;
        let room = length - prefix.len() - 1;
        format!("{prefix}{separator}{}", "a".repeat(room))
    }

    #[test]
    fn a_path_at_the_limit_fits_and_one_past_it_does_not() {
        let root = std::env::temp_dir().join("agora-deployed-paths");
        let fits = path_of_length(&root, MAX_FILE_PATH);
        let past = path_of_length(&root, MAX_FILE_PATH + 1);
        assert_eq!(fits.encode_utf16().count(), MAX_FILE_PATH);
        assert!(over_long_paths(&root, [fits.as_str()]).is_none());
        let found = over_long_paths(&root, [fits.as_str(), past.as_str()]).expect("over the limit");
        assert_eq!(found.files_over, 1);
        assert_eq!(found.longest_length, MAX_FILE_PATH + 1);
        assert!(found.longest.ends_with(&"a".repeat(10)));
    }

    #[test]
    fn the_longest_path_is_the_one_named_and_counted() {
        let root = std::env::temp_dir().join("agora-deployed-paths");
        let shorter = path_of_length(&root, MAX_FILE_PATH + 2);
        let longer = path_of_length(&root, MAX_FILE_PATH + 40);
        let found =
            over_long_paths(&root, [shorter.as_str(), longer.as_str()]).expect("over the limit");
        assert_eq!(found.files_over, 2);
        assert_eq!(found.longest, longer);
        assert!(found.message().contains("2 deployed files"));
        assert!(found.message().contains("Move Agora's data folder"));
    }

    #[test]
    fn a_folder_that_could_not_be_renamed_changes_the_advice_to_freeing_it() {
        let root = std::env::temp_dir().join("agora-deployed-paths");
        let past = path_of_length(&root, MAX_FILE_PATH + 1);
        let mut found = over_long_paths(&root, [past.as_str()]).expect("over the limit");
        // The ordinary case: the data folder is what the player can shorten.
        assert!(found.message().contains("Move Agora's data folder"));
        assert!(found.diagnostic().repairs[0].contains("Move Agora's data folder"));
        // A folder a launch could not rename is why these paths are long, and the data folder the
        // player uses may be as short as it can be: free the folder instead.
        found.folder_kept_its_old_name = true;
        assert!(found
            .message()
            .contains("Close anything using the game's folder"));
        assert!(!found.message().contains("Move Agora's data folder"));
        assert!(found
            .advice()
            .contains("Close anything using the game's folder"));
    }

    #[test]
    fn a_record_of_a_clean_check_reads_as_none_and_of_a_bad_one_as_the_finding() {
        let dir = std::env::temp_dir().join(format!(
            "agora-deployed-path-record-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("instance folder");
        assert_eq!(read_record(&dir).expect("no record yet"), None);
        write_record(&dir, None).expect("write");
        assert_eq!(read_record(&dir).expect("clean"), None);
        let finding = OverLongPaths {
            files_over: 3,
            longest: "C:/deep/one.nif".to_string(),
            longest_length: 262,
            folder_kept_its_old_name: true,
        };
        write_record(&dir, Some(&finding)).expect("write");
        assert_eq!(read_record(&dir).expect("bad"), Some(finding));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
