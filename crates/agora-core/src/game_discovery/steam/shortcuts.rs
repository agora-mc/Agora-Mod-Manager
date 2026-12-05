//! Read-only Steam non-Steam shortcut discovery.

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use agora_game_api::path::{
    absolute_host_path, compare_folder, resolve_destination, same_target, PathRelation,
};

use super::proton::SteamLaunchStatus;
use super::vdf_binary::{parse_shortcut_kv, BinaryKvValue};

pub(crate) struct Shortcut {
    pub app_id: u32,
    pub steam_root: PathBuf,
    pub status: SteamLaunchStatus,
}

pub(crate) fn game_id(app_id: u32) -> u64 {
    // Steamworks CGameID puts the shortcut ID in the upper 32 bits and type 2 in bits 24–31.
    // https://github.com/ValveSoftware/steam-for-linux/issues/9463
    (u64::from(app_id) << 32) | 0x0200_0000
}

pub(crate) fn find(
    roots: &[PathBuf],
    install: &Path,
    executables: &[PathBuf],
) -> Result<Option<Shortcut>, String> {
    let mut seen = Vec::<PathBuf>::new();
    let mut accounts = Vec::new();
    let mut matches = Vec::new();
    for root in roots {
        // Native Steam's ~/.steam/steam is commonly a symlink to ~/.local/share/Steam.
        if seen
            .iter()
            .any(|prior| compare_folder(prior, root) == PathRelation::Same)
        {
            continue;
        }
        seen.push(root.clone());
        let dirs = account_config_dirs(root)
            .map_err(|error| format!("{}: {error}", root.join("userdata").display()))?;
        for dir in dirs {
            let file = dir.join("shortcuts.vdf");
            accounts.push(dir);
            for entry in
                read_shortcuts(&file).map_err(|error| format!("{}: {error}", file.display()))?
            {
                if entry.matches(install, executables) {
                    matches.push((root, file.clone(), entry));
                }
            }
        }
    }
    if matches.is_empty() {
        return Ok(None);
    }
    if matches.len() > 1 || accounts.len() > 1 {
        let matching = matches
            .iter()
            .map(|(_, file, entry)| {
                format!(
                    "'{}' (appid {}, {})",
                    entry.name,
                    entry.app_id,
                    file.display()
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let accounts = accounts
            .iter()
            .map(|dir| dir.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Steam shortcut selection is ambiguous. Steam account config folders: {accounts}. Matching shortcuts: {matching}."
        ));
    }
    let (steam_root, file, entry) = matches.remove(0);
    Ok(Some(Shortcut {
        app_id: entry.app_id,
        steam_root: steam_root.clone(),
        status: SteamLaunchStatus::new(
            entry.app_id.to_string(),
            entry.launch_options,
            vec![file],
            Vec::new(),
        ),
    }))
}

struct Entry {
    app_id: u32,
    name: String,
    exe: String,
    start_dir: String,
    launch_options: Option<String>,
}

fn account_config_dirs(steam_root: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(steam_root.join("userdata")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.parse::<u32>().is_ok_and(|id| id != 0))
        {
            dirs.push(entry.path().join("config"));
        }
    }
    dirs.sort();
    Ok(dirs)
}

impl Entry {
    fn matches(&self, install: &Path, executables: &[PathBuf]) -> bool {
        let Some(start) = absolute_host_path(unquoted_path(&self.start_dir)) else {
            return false;
        };
        let exe = unquoted_path(&self.exe);
        if exe.as_os_str().is_empty() {
            return false;
        }
        let target = start.join(exe);
        executables.iter().any(|declared| {
            (compare_folder(start, install) == PathRelation::Same
                || declared
                    .parent()
                    .is_some_and(|parent| compare_folder(start, parent) == PathRelation::Same))
                && same_executable(&target, declared)
        })
    }
}

pub(crate) fn unquoted_path(value: &str) -> &Path {
    let value = value.trim();
    Path::new(
        value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(value),
    )
}

pub(crate) fn same_executable(left: &Path, right: &Path) -> bool {
    left.is_file()
        && right.is_file()
        && matches!((resolve_destination(left), resolve_destination(right)),
            (Ok(left), Ok(right)) if same_target(&left, &right))
}

fn read_shortcuts(path: &Path) -> Result<Vec<Entry>, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("shortcut file exceeds 16 MiB".into());
    }
    let root = parse_shortcut_kv(&bytes).map_err(|error| error.to_string())?;
    let [(_, BinaryKvValue::Object(shortcuts))] = root.as_slice() else {
        return Err("expected one shortcuts object".into());
    };
    if !root[0].0.eq_ignore_ascii_case("shortcuts") {
        return Err("expected one shortcuts object".into());
    }
    shortcuts
        .iter()
        .map(|(index, item)| {
            parse_entry(item).map_err(|error| format!("shortcut {index}: {error}"))
        })
        .collect()
}

fn parse_entry(item: &BinaryKvValue) -> Result<Entry, String> {
    let BinaryKvValue::Object(fields) = item else {
        return Err("expected a shortcut object".into());
    };
    let field = |key: &str| {
        let mut values = fields
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(key));
        let value = values.next().map(|(_, value)| value);
        if values.next().is_some() {
            return Err(format!("repeated {key} field"));
        }
        Ok(value)
    };
    let string = |key: &str| match field(key)? {
        Some(BinaryKvValue::String(value)) => Ok(Some(value.clone())),
        None => Ok(None),
        _ => Err(format!("{key} is not a string")),
    };
    let app_id = match field("appid")? {
        Some(BinaryKvValue::Int32(id)) if *id < 0 => *id as u32,
        _ => return Err("expected an appid with its high bit set".into()),
    };
    Ok(Entry {
        app_id,
        name: string("AppName")?.unwrap_or_default(),
        exe: string("Exe")?.ok_or("missing Exe")?,
        start_dir: string("StartDir")?.ok_or("missing StartDir")?,
        launch_options: string("LaunchOptions")?,
    })
}
