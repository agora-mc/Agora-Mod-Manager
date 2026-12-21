//! `agora installer-path add|remove <folder>`: the Windows installer's entry for
//! Agora on the user's PATH (MASTER_SPEC §28.4).
//!
//! The NSIS installer runs this when someone ticks "Also install the
//! command-line tool", and to take the entry out again, because editing PATH
//! inside NSIS is where installers go wrong: NSIS strings stop at 1024
//! characters, so reading a long PATH and writing it back cuts it short, and
//! its registry writes turn a `REG_EXPAND_SZ` value into `REG_SZ`, freezing
//! every `%VAR%` in it. Here the value is read and written whole, keeps its
//! registry type, and only the one entry changes. Hidden from `--help`: it is
//! for the installer, not for people.

use std::path::{Path, PathBuf};

#[derive(clap::Subcommand)]
pub(crate) enum InstallerPathCmd {
    /// Put a folder on the user's PATH, unless it is already there.
    Add { folder: PathBuf },
    /// Take a folder off the user's PATH, if it is there.
    Remove { folder: PathBuf },
}

/// Runs the command and says what it did. `false` is a failure, exit code 1.
pub(crate) fn run(command: &InstallerPathCmd) -> bool {
    let (folder, add) = match command {
        InstallerPathCmd::Add { folder } => (folder, true),
        InstallerPathCmd::Remove { folder } => (folder, false),
    };
    let folder = match checked_folder(folder, add) {
        Ok(folder) => folder,
        Err(message) => {
            eprintln!("{message}");
            return false;
        }
    };
    change_user_path(&folder, add)
}

/// The folder as PATH will hold it, refused when PATH could not hold it as one
/// entry: a relative folder would change meaning with the working directory,
/// and a `;` or `"` would split or quote the entries around it.
fn checked_folder(folder: &Path, must_exist: bool) -> Result<String, String> {
    let text = folder.to_string_lossy().into_owned();
    if text.trim().is_empty() || agora_game_api::path::absolute_host_path(folder).is_none() {
        return Err(format!("{text} is not a full folder path."));
    }
    if text.contains([';', '"']) {
        return Err(format!("{text} cannot go on PATH: it contains ; or \"."));
    }
    if must_exist && !folder.is_dir() {
        return Err(format!("{text} is not a folder."));
    }
    Ok(text)
}

/// The same entry of the PATH variable, matched the way Windows matches
/// folders there: ignoring case, surrounding quotes and spaces, and a trailing
/// slash. It compares PATH text, which is Windows syntax on every host, so it
/// is not the host-dependent folder comparison in `agora_game_api::path`.
// PATH text is only edited on Windows; the tests run everywhere.
#[cfg(any(windows, test))]
fn same_path_entry(entry: &str, folder: &str) -> bool {
    fn normal(value: &str) -> String {
        value
            .trim()
            .trim_matches('"')
            .trim()
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    }
    let entry = normal(entry);
    !entry.is_empty() && entry == normal(folder)
}

/// `path` with `folder` added at the end, or `None` when it is already there.
#[cfg(any(windows, test))]
fn with_folder(path: &str, folder: &str) -> Option<String> {
    if path.split(';').any(|entry| same_path_entry(entry, folder)) {
        return None;
    }
    let kept = path.trim_end_matches(';');
    Some(if kept.trim().is_empty() {
        folder.to_owned()
    } else {
        format!("{kept};{folder}")
    })
}

/// `path` without any entry for `folder`, or `None` when it has none. Every
/// other entry, empty ones included, stays exactly as written.
#[cfg(any(windows, test))]
fn without_folder(path: &str, folder: &str) -> Option<String> {
    let entries: Vec<&str> = path.split(';').collect();
    let kept: Vec<&str> = entries
        .iter()
        .copied()
        .filter(|entry| !same_path_entry(entry, folder))
        .collect();
    (kept.len() != entries.len()).then(|| kept.join(";"))
}

#[cfg(not(windows))]
fn change_user_path(_folder: &str, _add: bool) -> bool {
    eprintln!("Only Agora's Windows installer puts it on PATH.");
    false
}

#[cfg(windows)]
fn change_user_path(folder: &str, add: bool) -> bool {
    let changed =
        user_environment::open().and_then(|key| user_environment::change(&key, folder, add));
    match (changed, add) {
        (Ok(true), true) => {
            user_environment::announce();
            println!("Added {folder} to your PATH. Terminals opened from now on can run agora.");
            true
        }
        (Ok(false), true) => {
            println!("{folder} is already on your PATH.");
            true
        }
        (Ok(true), false) => {
            user_environment::announce();
            println!("Removed {folder} from your PATH.");
            true
        }
        (Ok(false), false) => {
            println!("{folder} was not on your PATH.");
            true
        }
        (Err(error), _) => {
            eprintln!("Agora could not change your PATH: {error}");
            false
        }
    }
}

/// The user's environment in the registry, `HKCU\Environment`, where the
/// per-user PATH lives. A per-user entry needs no administrator, and Agora
/// installs per user.
#[cfg(windows)]
mod user_environment {
    use std::io;

    use winreg::enums::{RegType, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
    use winreg::{RegKey, RegValue};

    const PATH: &str = "Path";

    pub(super) fn open() -> io::Result<RegKey> {
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey_with_flags("Environment", KEY_READ | KEY_WRITE)?;
        Ok(key)
    }

    fn invalid(message: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
    }

    /// The user PATH and its registry type, or `None` when there is none yet.
    /// Anything that is not text is refused rather than rewritten.
    pub(super) fn read(key: &RegKey) -> io::Result<Option<(String, RegType)>> {
        let value = match key.get_raw_value(PATH) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !matches!(value.vtype, RegType::REG_SZ | RegType::REG_EXPAND_SZ)
            || value.bytes.len() % 2 != 0
        {
            return Err(invalid(
                "your PATH is not stored as text, so Agora leaves it alone",
            ));
        }
        let mut units: Vec<u16> = value
            .bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        while units.last() == Some(&0) {
            units.pop();
        }
        let text = String::from_utf16(&units)
            .map_err(|_| invalid("your PATH is not valid text, so Agora leaves it alone"))?;
        Ok(Some((text, value.vtype)))
    }

    /// Writes the whole value back with its type. An empty PATH is removed
    /// rather than left as an empty string.
    pub(super) fn write(key: &RegKey, text: &str, vtype: RegType) -> io::Result<()> {
        if text.trim().is_empty() {
            return match key.delete_value(PATH) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        let bytes = text
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        key.set_raw_value(PATH, &RegValue { bytes, vtype })
    }

    /// Adds or removes `folder`; `true` when PATH changed. A PATH made here is
    /// `REG_EXPAND_SZ`, as Windows makes it.
    pub(super) fn change(key: &RegKey, folder: &str, add: bool) -> io::Result<bool> {
        let current = read(key)?;
        let (text, vtype) = current
            .as_ref()
            .map(|(text, vtype)| (text.as_str(), vtype.clone()))
            .unwrap_or(("", RegType::REG_EXPAND_SZ));
        let next = if add {
            super::with_folder(text, folder)
        } else {
            super::without_folder(text, folder)
        };
        match next {
            Some(next) => write(key, &next, vtype).map(|()| true),
            None => Ok(false),
        }
    }

    /// Tells running programs, Explorer above all, that the environment
    /// changed, so a terminal started from them sees the new PATH without
    /// signing out first. Best-effort: a program that does not answer within
    /// five seconds is skipped.
    pub(super) fn announce() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
        };
        let area: Vec<u16> = "Environment"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut result = 0usize;
        // SAFETY: `area` is a NUL-terminated UTF-16 string that outlives the
        // call, and `result` is a valid place for the reply.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                area.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                5000,
                &mut result,
            );
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A throwaway key under `HKCU\Software` stands in for
        /// `HKCU\Environment`, so the tests never touch the real PATH.
        struct Scratch {
            name: String,
            key: RegKey,
        }

        impl Scratch {
            fn new() -> Self {
                let name = format!(
                    r"Software\AgoraInstallerPathTest-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                );
                let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
                    .create_subkey_with_flags(&name, KEY_READ | KEY_WRITE)
                    .unwrap();
                Scratch { name, key }
            }

            fn set(&self, text: &str, vtype: RegType) {
                write(&self.key, text, vtype).unwrap();
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(&self.name);
            }
        }

        #[test]
        fn keeps_an_expandable_path_expandable_and_unexpanded() {
            let scratch = Scratch::new();
            let original = r"%USERPROFILE%\bin;C:\Tools";
            scratch.set(original, RegType::REG_EXPAND_SZ);

            assert!(change(&scratch.key, r"C:\Agora", true).unwrap());
            let (text, vtype) = read(&scratch.key).unwrap().unwrap();
            assert_eq!(text, r"%USERPROFILE%\bin;C:\Tools;C:\Agora");
            assert_eq!(vtype, RegType::REG_EXPAND_SZ);

            assert!(change(&scratch.key, r"C:\Agora", false).unwrap());
            assert_eq!(
                read(&scratch.key).unwrap().unwrap(),
                (original.to_owned(), RegType::REG_EXPAND_SZ)
            );
        }

        #[test]
        fn keeps_a_plain_path_plain() {
            let scratch = Scratch::new();
            scratch.set(r"C:\Tools", RegType::REG_SZ);

            change(&scratch.key, r"C:\Agora", true).unwrap();
            assert_eq!(read(&scratch.key).unwrap().unwrap().1, RegType::REG_SZ);
        }

        #[test]
        fn writes_a_long_path_back_whole() {
            let scratch = Scratch::new();
            let original = (0..400)
                .map(|n| format!(r"C:\Very\Long\Folder{n}"))
                .collect::<Vec<_>>()
                .join(";");
            assert!(original.len() > 8192);
            scratch.set(&original, RegType::REG_EXPAND_SZ);

            change(&scratch.key, r"C:\Agora", true).unwrap();
            assert_eq!(
                read(&scratch.key).unwrap().unwrap().0,
                format!(r"{original};C:\Agora")
            );
            change(&scratch.key, r"C:\Agora", false).unwrap();
            assert_eq!(read(&scratch.key).unwrap().unwrap().0, original);
        }

        #[test]
        fn makes_a_missing_path_and_removes_it_when_it_empties() {
            let scratch = Scratch::new();

            assert!(change(&scratch.key, r"C:\Agora", true).unwrap());
            assert_eq!(
                read(&scratch.key).unwrap().unwrap(),
                (r"C:\Agora".to_owned(), RegType::REG_EXPAND_SZ)
            );
            assert!(
                !change(&scratch.key, r"c:\agora\", true).unwrap(),
                "already there"
            );

            assert!(change(&scratch.key, r"C:\Agora", false).unwrap());
            assert!(read(&scratch.key).unwrap().is_none());
            assert!(
                !change(&scratch.key, r"C:\Agora", false).unwrap(),
                "nothing to remove"
            );
        }

        #[test]
        fn leaves_a_path_that_is_not_text_alone() {
            let scratch = Scratch::new();
            scratch.key.set_value(PATH, &7u32).unwrap();

            assert!(change(&scratch.key, r"C:\Agora", true).is_err());
            let value: u32 = scratch.key.get_value(PATH).unwrap();
            assert_eq!(value, 7);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_at_the_end_without_doubling_a_separator() {
        assert_eq!(
            with_folder(r"C:\A;C:\B", r"C:\Agora").as_deref(),
            Some(r"C:\A;C:\B;C:\Agora")
        );
        assert_eq!(
            with_folder(r"C:\A;", r"C:\Agora").as_deref(),
            Some(r"C:\A;C:\Agora")
        );
        assert_eq!(with_folder("", r"C:\Agora").as_deref(), Some(r"C:\Agora"));
        assert_eq!(with_folder(";;", r"C:\Agora").as_deref(), Some(r"C:\Agora"));
    }

    #[test]
    fn does_not_add_a_folder_that_is_already_there_in_any_spelling() {
        for path in [
            r"C:\Agora",
            r"c:\agora\",
            r#"C:\A;"C:\Agora";C:\B"#,
            r"C:\A; C:\AGORA ;C:\B",
        ] {
            assert_eq!(with_folder(path, r"C:\Agora"), None, "{path}");
        }
    }

    #[test]
    fn removes_every_copy_and_keeps_everything_else_as_written() {
        assert_eq!(
            without_folder(
                r"%USERPROFILE%\bin;C:\Agora;;C:\Tools;c:\agora\",
                r"C:\Agora"
            )
            .as_deref(),
            Some(r"%USERPROFILE%\bin;;C:\Tools")
        );
        assert_eq!(
            without_folder(r"C:\Agora", r"C:\Agora").as_deref(),
            Some("")
        );
        assert_eq!(without_folder(r"C:\A;C:\B", r"C:\Agora"), None);
    }

    #[test]
    fn a_similar_folder_is_not_the_same_folder() {
        assert_eq!(
            without_folder(r"C:\Agora Mod Manager;C:\Agora2", r"C:\Agora"),
            None
        );
        assert!(!same_path_entry("", ""));
    }

    #[test]
    fn refuses_a_folder_path_cannot_hold() {
        assert!(checked_folder(Path::new("relative"), false).is_err());
        assert!(checked_folder(Path::new(""), false).is_err());
        let base = std::env::temp_dir();
        assert!(checked_folder(&base.join("a;b"), false).is_err());
        assert!(checked_folder(&base.join("a\"b"), false).is_err());
        assert!(checked_folder(&base.join("agora-no-such-folder-for-this-test"), true).is_err());
        assert_eq!(
            checked_folder(&base, true),
            Ok(base.to_string_lossy().into_owned())
        );
    }
}
