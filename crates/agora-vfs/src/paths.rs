use crate::config::RuntimeConfig;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::sync::{Mutex, OnceLock};
#[cfg(windows)]
use windows_sys::Win32::Foundation::HANDLE;

#[cfg(windows)]
use crate::handles;
#[cfg(windows)]
use crate::nt::{unicode, ObjectAttributes};
#[cfg(windows)]
use crate::util::lock_recover;

/// Which folder a path was opened through: the mount, or one of the configured aliases (by its
/// index in `aliases`). An alias shows exactly the view of the mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(windows, derive(serde::Serialize, serde::Deserialize))]
pub enum Via {
    Mount,
    Alias(usize),
}

/// A path inside the view: the mount-relative path, and the folder it was reached through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub rel: String,
    pub via: Via,
    /// The folder's name as the caller spelled it, for example `C:\Users\RUNNER~1\...\install` when
    /// the open came through an 8.3 form. The names a handle reports keep this spelling, as Windows
    /// keeps the one it was opened with.
    pub form: String,
}

/// One folder the view is shown at (the mount, or an alias).
#[derive(Debug, Clone)]
#[cfg_attr(windows, derive(serde::Serialize, serde::Deserialize))]
pub struct Prefix {
    pub via: Via,
    /// The folder as configured: normalized, original case, no trailing backslash.
    pub original: String,
    /// Every NT name that names this folder, without its leading `\??\`, matched case-insensitively.
    /// The drive form (`D:\...`) comes first. The DLL adds the volume GUID, device and 8.3 forms at
    /// start-up (`add_system_forms`); the configuration alone gives only the drive form.
    pub forms: Vec<String>,
    /// `\Device\HarddiskVolumeN` of the folder's volume, when known.
    pub device: Option<String>,
}

impl Prefix {
    pub fn new(via: Via, original: String) -> Self {
        Self {
            via,
            forms: vec![original.clone()],
            original,
            device: None,
        }
    }

    /// The folder's path below its drive: `\Games\Skyrim`, or `""` for a drive root. `None` for a
    /// folder without a drive letter, which has no volume-relative names.
    pub fn tail(&self) -> Option<&str> {
        let b = self.original.as_bytes();
        if b.len() >= 2 && b[1] == b':' {
            Some(&self.original[2..])
        } else {
            None
        }
    }
}

/// `name` is `form`, or a path inside it; the rest, without its leading and trailing backslash.
fn strip_form(name: &str, form: &str) -> Option<String> {
    if name.len() < form.len() || !name.is_char_boundary(form.len()) {
        return None;
    }
    let (head, tail) = name.split_at(form.len());
    if agora_game_api::fold_path_case(head) != agora_game_api::fold_path_case(form) {
        return None;
    }
    if tail.is_empty() {
        return Some(String::new());
    }
    tail.strip_prefix('\\')
        .map(|t| t.trim_end_matches('\\').to_string())
}

/// The path inside the view that an absolute NT name (or a Win32 name without `\\?\`) names, and
/// the folder it came through. Every form of every prefix is tried; the longest match wins.
pub fn locate(nt_name: &str, cfg: &RuntimeConfig) -> Option<Located> {
    let name = nt_name.strip_prefix("\\??\\").unwrap_or(nt_name);
    let mut best: Option<(usize, Located)> = None;
    for prefix in &cfg.prefixes {
        for form in &prefix.forms {
            if best.as_ref().is_some_and(|(len, _)| *len >= form.len()) {
                continue;
            }
            if let Some(rel) = strip_form(name, form) {
                best = Some((
                    form.len(),
                    Located {
                        rel,
                        via: prefix.via,
                        // The caller's own spelling of the folder, not the configuration's.
                        form: name[..form.len()].to_string(),
                    },
                ));
            }
        }
    }
    best.map(|(_, located)| located)
}

/// The path relative to the mount, for an absolute NT name inside the mount or an alias.
pub fn rel_of(nt_name: &str, cfg: &RuntimeConfig) -> Option<String> {
    locate(nt_name, cfg).map(|l| l.rel)
}

/// The volume-relative part of a prefix form: `\Games\Skyrim` for `D:\Games\Skyrim`, and for the
/// `Volume{GUID}`, `\Device\HarddiskVolumeN` and `GLOBALROOT\Device\HarddiskVolumeN` forms of the
/// same folder. `None` for a folder whose volume cannot be named (`Prefix::tail`).
fn form_tail<'a>(form: &'a str, prefix: &Prefix) -> Option<&'a str> {
    /// The rest of `form` after `head`, comparing the head case-insensitively.
    fn after<'a>(form: &'a str, head: &str) -> Option<&'a str> {
        if form.len() < head.len() || !form.is_char_boundary(head.len()) {
            return None;
        }
        let (found, rest) = form.split_at(head.len());
        (agora_game_api::fold_path_case(found) == agora_game_api::fold_path_case(head))
            .then_some(rest)
    }
    let b = form.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        return Some(&form[2..]);
    }
    let below = |rest: &'a str| (rest.is_empty() || rest.starts_with('\\')).then_some(rest);
    if let Some(device) = prefix.device.as_deref() {
        if let Some(tail) = after(form, device).and_then(below) {
            return Some(tail);
        }
        if let Some(tail) = after(form, &format!("GLOBALROOT{device}")).and_then(below) {
            return Some(tail);
        }
    }
    // `Volume{GUID}\Games\Skyrim`: the volume GUID form.
    after(form, "Volume{")
        .and_then(|rest| rest.find('}').map(|end| &rest[end + 1..]))
        .and_then(below)
}

/// The name a handle opened through `form` at `rel` reports, relative to its volume: what
/// `FileNameInformation` returns, for example `\Games\Skyrim\Data\mod.esp`. `form` is the prefix as
/// the caller spelled it, so the answer keeps that spelling — Windows reports the name the handle
/// was opened with, 8.3 components and all.
pub fn opened_view_path(via: Via, form: &str, rel: &str, cfg: &RuntimeConfig) -> Option<String> {
    let tail = form_tail(form, cfg.prefix(via))?;
    Some(match (tail.is_empty(), rel.is_empty()) {
        (true, true) => "\\".to_string(),
        (false, true) => tail.to_string(),
        (true, false) => format!("\\{rel}"),
        (false, false) => format!("{tail}\\{rel}"),
    })
}

/// The name a handle opened through the folder as configured reports, relative to its volume: what
/// `FileNameInformation` returns when the caller spelled the folder the way the configuration does.
pub fn view_path(via: Via, rel: &str, cfg: &RuntimeConfig) -> Option<String> {
    opened_view_path(via, &cfg.prefix(via).original.clone(), rel, cfg)
}

/// The name a handle opened through `via` at `rel` reports for the normalized name classes
/// (`FileNormalizedNameInformation`, which `GetFinalPathNameByHandle` also asks for): the folder as
/// Windows names it, then every component below it in its long form. Windows normalizes this answer,
/// so a file opened through an 8.3 name — a runner's `TEMP` is one — is reported the way the
/// filesystem spells it, not the way the caller opened it. `None` when the long form cannot be
/// worked out, which leaves the caller with the name it already has.
#[cfg(windows)]
pub fn normalized_view_path(
    via: Via,
    rel: &str,
    lower: bool,
    cfg: &RuntimeConfig,
) -> Option<String> {
    let folder = long_form(&cfg.prefix(via).original)?;
    let b = folder.as_bytes();
    if b.len() < 2 || b[1] != b':' {
        return None;
    }
    let tail = &folder[2..];
    let rel = normalize_rel(rel)?;
    let long_rel = if rel.is_empty() {
        String::new()
    } else {
        long_view_rel(&rel, lower, cfg)?
    };
    Some(match (tail.is_empty(), rel.is_empty()) {
        (true, true) => "\\".to_string(),
        (false, true) => tail.to_string(),
        (true, false) => format!("\\{long_rel}"),
        (false, false) => format!("{tail}\\{long_rel}"),
    })
}

/// `rel` spelled the way the layer that holds it does: the long form of the file the handle really
/// holds, less the components of the layer it sits in. A long name changes a component's spelling,
/// never how many components there are, so the file's own components are the last ones.
#[cfg(windows)]
fn long_view_rel(rel: &str, lower: bool, cfg: &RuntimeConfig) -> Option<String> {
    let backing = if lower {
        in_any_lower(rel, &cfg.lowers)?
    } else {
        cfg.upper.join(rel)
    };
    let long = long_form(backing.to_str()?)?;
    let count = rel.split('\\').count();
    let parts: Vec<&str> = long.split('\\').collect();
    if parts.len() <= count {
        return None;
    }
    Some(parts[parts.len() - count..].join("\\"))
}

/// The name a handle opened through `via` at `rel` reports with its device, what
/// `ObjectNameInformation` returns: `\Device\HarddiskVolumeN\Games\Skyrim\Data\mod.esp`, in the
/// spelling the caller opened it with.
pub fn device_path(via: Via, form: &str, rel: &str, cfg: &RuntimeConfig) -> Option<String> {
    let device = cfg.prefix(via).device.clone()?;
    let view = opened_view_path(via, form, rel, cfg)?;
    Some(if view == "\\" {
        device
    } else {
        format!("{device}{view}")
    })
}

/// Where a process start of a path inside the view really runs from: the mount folder for the
/// folder itself, else the upper or lower file that wins. `None` when the path is not in the view
/// at all (a file that is in no layer, or whited out), which the caller refuses.
pub enum Start {
    Real(PathBuf),
    NotInView,
}

pub fn start_path(located: &Located, cfg: &RuntimeConfig) -> Start {
    if located.rel.is_empty() {
        return Start::Real(PathBuf::from(&cfg.mount_original));
    }
    match resolve(&located.rel, cfg) {
        Resolved::Upper(p) | Resolved::Lower(p) => Start::Real(p),
        Resolved::WhitedOut | Resolved::Missing => Start::NotInView,
    }
}

/// The rel with `.` components dropped and `..` resolved. `None` when it would leave the view
/// (a `..` above the root, or a leading separator that would make `Path::join` replace the upper),
/// contains an alternate data stream (`:`), or names a Windows device. Every rel that becomes a
/// path on disk must pass this first.
pub fn normalize_rel(rel: &str) -> Option<String> {
    if rel.is_empty() {
        return Some(String::new());
    }
    if rel.contains(':') || rel.starts_with(['\\', '/']) {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in rel.split(['\\', '/']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ if is_device_name(part) => return None,
            _ => parts.push(part),
        }
    }
    Some(parts.join("\\"))
}

/// A Win32 device name (`CON`, `NUL`, `COM1`, ...) in any case and with or without an extension:
/// such a name opens the device, not a file in the upper layer.
fn is_device_name(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part).trim_end_matches(' ');
    matches!(
        agora_game_api::fold_path_case(stem).as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
            | "conin$"
            | "conout$"
    )
}

/// `<upper>\.agvfs-wh\<rel>.wh`, a marker file. The suffix keeps the marker for a folder distinct
/// from the folder that holds the markers of its children.
pub fn whiteout_path(rel: &str, upper: &Path) -> PathBuf {
    let mut p = upper.join(".agvfs-wh").join(rel).into_os_string();
    p.push(".wh");
    PathBuf::from(p)
}

pub fn whited_out(rel: &str, upper: &Path) -> bool {
    whiteout_path(rel, upper).is_file()
}

/// Return whether this call created the marker, so a failed operation can undo its own change.
pub fn add_whiteout(rel: &str, upper: &Path) -> std::io::Result<bool> {
    if rel.is_empty() || normalize_rel(rel).is_none() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let p = whiteout_path(rel, upper);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&p)
    {
        Ok(_) => Ok(true),
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && std::fs::symlink_metadata(&p)?.file_type().is_file() =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

pub fn clear_whiteout(rel: &str, upper: &Path) {
    let _ = std::fs::remove_file(whiteout_path(rel, upper));
}

pub fn in_any_lower(rel: &str, lowers: &[PathBuf]) -> Option<PathBuf> {
    lowers.iter().map(|l| l.join(rel)).find(|p| p.exists())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    Upper(PathBuf),
    Lower(PathBuf),
    WhitedOut,
    Missing,
}

pub fn resolve(rel: &str, cfg: &RuntimeConfig) -> Resolved {
    let Some(rel) = normalize_rel(rel) else {
        return Resolved::Missing;
    };
    if rel.is_empty() {
        return Resolved::Missing; // the mount folder itself: the real one
    }
    if whited_out_tree(&rel, &cfg.upper) {
        return Resolved::WhitedOut;
    }
    let upper = cfg.upper.join(&rel);
    if upper.exists() {
        return Resolved::Upper(upper);
    }
    match in_any_lower(&rel, &cfg.lowers) {
        Some(p) => Resolved::Lower(p),
        None => Resolved::Missing,
    }
}

/// `rel`, or a folder above it, has a whiteout marker: deleting a folder hides everything below it,
/// as it would on a real disk.
fn whited_out_tree(rel: &str, upper: &Path) -> bool {
    if whited_out(rel, upper) {
        return true;
    }
    let mut end = 0;
    while let Some(sep) = rel[end..].find('\\') {
        if whited_out(&rel[..end + sep], upper) {
            return true;
        }
        end += sep + 1;
    }
    false
}

/// `rel` must already be normalized (see [`normalize_rel`]).
pub fn upper_for_write(rel: &str, upper_root: &Path) -> PathBuf {
    let p = upper_root.join(rel);
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    p
}

/// Record a whiteout if removing an upper entry would expose a lower entry.
pub fn whiteout_lower(rel: &str, cfg: &RuntimeConfig) -> std::io::Result<bool> {
    for layer in &cfg.lowers {
        if layer.join(rel).try_exists()? {
            return add_whiteout(rel, &cfg.upper);
        }
    }
    Ok(false)
}

#[cfg(windows)]
static ROOTS: OnceLock<Mutex<HashMap<usize, Option<Located>>>> = OnceLock::new();

#[cfg(windows)]
pub fn roots() -> &'static Mutex<HashMap<usize, Option<Located>>> {
    ROOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The view path of a directory handle, if it is inside the view. Win32 sends every relative path
/// as a name relative to the current-directory handle, which the process opened before our hooks
/// existed, so untracked handles are asked for their path.
#[cfg(windows)]
pub unsafe fn rel_of_handle(
    handle: HANDLE,
    cfg: &RuntimeConfig,
) -> Result<Option<Located>, Unresolved> {
    if let Some(t) = lock_recover(handles()).get(&(handle as usize)) {
        return Ok(Some(Located {
            rel: t.rel.clone(),
            via: t.via,
            form: t.form.clone(),
        }));
    }
    if let Some(cached) = lock_recover(roots()).get(&(handle as usize)) {
        return Ok(cached.clone());
    }
    // A name can be longer than MAX_PATH; grow the buffer to the length Windows asks for. A path
    // beyond what NT can name means the handle is not a plain file handle, which the caller may
    // not pass a write through.
    const MAX_NAME_UNITS: usize = 32_768;
    let mut buf = vec![0u16; 1024];
    let n = loop {
        let n = windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW(
            handle,
            buf.as_mut_ptr(),
            buf.len() as u32,
            0,
        ) as usize;
        if n == 0 {
            break 0;
        }
        if n < buf.len() {
            break n;
        }
        if n + 1 > MAX_NAME_UNITS {
            return Err(Unresolved);
        }
        buf.resize(n + 1, 0);
    };
    if n == 0 {
        return Err(Unresolved);
    }
    let path = String::from_utf16_lossy(&buf[..n]);
    let located = locate(path.strip_prefix(r"\\?\").unwrap_or(&path), cfg);
    lock_recover(roots()).insert(handle as usize, located.clone());
    Ok(located)
}

/// A handle's path could not be read, so a name relative to it cannot be mapped to the view.
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
pub struct Unresolved;

#[cfg(windows)]
pub unsafe fn rel_of_attrs(
    oa: *const ObjectAttributes,
    cfg: &RuntimeConfig,
) -> Result<Option<Located>, Unresolved> {
    if oa.is_null() {
        return Ok(None);
    }
    let Some(name) = unicode((*oa).object_name) else {
        return Ok(None);
    };
    if (*oa).root_directory.is_null() || name.starts_with('\\') {
        return Ok(locate(&name, cfg));
    }
    locate_relative((*oa).root_directory, &name, cfg)
}

#[cfg(windows)]
pub unsafe fn locate_relative(
    handle: HANDLE,
    name: &str,
    cfg: &RuntimeConfig,
) -> Result<Option<Located>, Unresolved> {
    let Some(root) = rel_of_handle(handle, cfg)? else {
        return Ok(None);
    };
    let name = name.trim_end_matches('\\');
    let rel = match (root.rel.is_empty(), name.is_empty()) {
        (_, true) => root.rel,
        (true, false) => name.to_string(),
        (false, false) => format!("{}\\{name}", root.rel),
    };
    // A name relative to a folder keeps the spelling the folder was opened with.
    Ok(Some(Located {
        rel,
        via: root.via,
        form: root.form,
    }))
}

/// Work out the NT names of the mount and of each alias that the DLL recognises: every form that
/// names the same folder (`add_system_forms`, at the DLL's start). A folder without a drive letter
/// keeps the forms it has.
#[cfg(windows)]
pub fn add_system_forms(cfg: &mut RuntimeConfig) {
    for prefix in &mut cfg.prefixes {
        let Some(tail) = prefix.tail().map(str::to_string) else {
            continue;
        };
        let drive = prefix.original[..2].to_string();
        let mut heads: Vec<String> = vec![drive.clone()];
        if let Some(guid) = unsafe { volume_guid(&format!("{drive}\\")) } {
            heads.push(guid);
        }
        if let Some(device) = unsafe { dos_device(&drive) } {
            heads.push(format!("GLOBALROOT{device}"));
            heads.push(device.clone());
            prefix.device = Some(device);
        }
        let mut tails = vec![tail];
        // A configured path can itself be an 8.3 name (TEMP on a CI runner is, for example), and
        // Windows names a handle's path in its long form. Both forms must match.
        if let Some(long) = unsafe { long_path(&prefix.original) } {
            let differs = agora_game_api::fold_path_case(&long)
                != agora_game_api::fold_path_case(&prefix.original);
            if differs && long.len() >= 2 && long.as_bytes()[1] == b':' {
                tails.push(long[2..].to_string());
            }
        }
        if let Some(short) = unsafe { short_path(&prefix.original) } {
            let differs = agora_game_api::fold_path_case(&short)
                != agora_game_api::fold_path_case(&prefix.original);
            if differs && short.len() >= 2 && short.as_bytes()[1] == b':' {
                tails.push(short[2..].to_string());
            }
        }
        let mut forms: Vec<String> = Vec::new();
        for head in &heads {
            for tail in &tails {
                let form = format!("{head}{tail}");
                if !forms.iter().any(|f| {
                    agora_game_api::fold_path_case(f) == agora_game_api::fold_path_case(&form)
                }) {
                    forms.push(form);
                }
            }
        }
        prefix.forms = forms;
    }
}

/// `Volume{GUID}` for the volume of `root` (`D:\`), from GetVolumeNameForVolumeMountPointW.
#[cfg(windows)]
unsafe fn volume_guid(root: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeNameForVolumeMountPointW;
    let wide: Vec<u16> = root.encode_utf16().chain(Some(0)).collect();
    let mut buf = [0u16; 128];
    if GetVolumeNameForVolumeMountPointW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) == 0 {
        return None;
    }
    let s = wide_str(&buf);
    Some(s.strip_prefix(r"\\?\")?.trim_end_matches('\\').to_string())
}

/// `\Device\HarddiskVolumeN` for a drive letter (`D:`), from QueryDosDeviceW.
#[cfg(windows)]
unsafe fn dos_device(drive: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
    let wide: Vec<u16> = drive.encode_utf16().chain(Some(0)).collect();
    let mut buf = vec![0u16; 1024];
    let n = QueryDosDeviceW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32);
    if n == 0 {
        return None;
    }
    // The answer is a list of NUL-terminated names; the first is the volume's device.
    let first = wide_str(&buf);
    first.starts_with(r"\Device\").then_some(first)
}

/// How many long forms are remembered. A run asks about a few hundred files; past that the map stops
/// growing, so a process that names very many files does not grow it without bound.
#[cfg(windows)]
const LONG_FORM_CACHE_MAX: usize = 4096;

#[cfg(windows)]
static LONG_FORMS: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();

#[cfg(windows)]
fn long_forms() -> &'static Mutex<HashMap<String, Option<String>>> {
    LONG_FORMS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The long form of `path` from [`long_path`], remembered: the name queries ask about the same
/// folders and files again and again, and a name query must not walk a path each time.
#[cfg(windows)]
fn long_form(path: &str) -> Option<String> {
    if let Some(cached) = lock_recover(long_forms()).get(path) {
        return cached.clone();
    }
    let long = unsafe { long_path(path) };
    let mut cache = lock_recover(long_forms());
    if cache.len() < LONG_FORM_CACHE_MAX {
        cache.insert(path.to_string(), long.clone());
    }
    long
}

/// The long form of a path, from GetLongPathNameW. `None` when it has none (or does not exist).
#[cfg(windows)]
unsafe fn long_path(path: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut buf = vec![0u16; 1024];
    let n = GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32);
    if n == 0 || n as usize >= buf.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..n as usize]))
}

/// The 8.3 form of a path, from GetShortPathNameW. `None` when it has none.
#[cfg(windows)]
unsafe fn short_path(path: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut buf = vec![0u16; 1024];
    let n = GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32);
    if n == 0 || n as usize >= buf.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..n as usize]))
}

#[cfg(windows)]
fn wide_str(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VfsConfig;

    /// The mount and one alias, with the forms the DLL adds at start-up, written out by hand.
    fn config() -> RuntimeConfig {
        let json = r#"{
            "version": 2,
            "mount": "D:\\Games\\Skyrim",
            "upper": "C:\\Instances\\upper",
            "lowers": ["D:\\Games\\Skyrim", "D:\\Bases\\base"],
            "dll": "C:\\Agora\\agora_vfs.dll",
            "aliases": ["E:\\Steam\\Skyrim Special Edition"]
        }"#;
        let mut cfg = VfsConfig::from_json_str(json).unwrap();
        cfg.prefixes[0].forms.extend([
            r"Volume{1111}\Games\Skyrim".to_string(),
            r"\Device\HarddiskVolume3\Games\Skyrim".to_string(),
            r"GLOBALROOT\Device\HarddiskVolume3\Games\Skyrim".to_string(),
            r"D:\GAMES~1\SKYRIM~1".to_string(),
        ]);
        cfg.prefixes[1].device = Some(r"\Device\HarddiskVolume4".to_string());
        cfg.prefixes[1].forms = vec![
            r"E:\Steam\Skyrim Special Edition".to_string(),
            r"Volume{2222}\Steam\Skyrim Special Edition".to_string(),
            r"\Device\HarddiskVolume4\Steam\Skyrim Special Edition".to_string(),
            r"GLOBALROOT\Device\HarddiskVolume4\Steam\Skyrim Special Edition".to_string(),
            r"E:\STEAM~1\SKYRIM~1".to_string(),
        ];
        cfg
    }

    #[test]
    fn an_alias_resolves_to_the_same_rel_as_the_mount_in_every_form() {
        let cfg = config();
        let alias = Via::Alias(0);
        // Every form, and the spelling of the folder each name reports: the caller's own.
        let forms = [
            (
                r"\??\E:\Steam\Skyrim Special Edition\Data\mod.esp",
                r"E:\Steam\Skyrim Special Edition",
            ),
            (
                r"\??\Volume{2222}\Steam\Skyrim Special Edition\Data\mod.esp",
                r"Volume{2222}\Steam\Skyrim Special Edition",
            ),
            (
                r"\Device\HarddiskVolume4\Steam\Skyrim Special Edition\Data\mod.esp",
                r"\Device\HarddiskVolume4\Steam\Skyrim Special Edition",
            ),
            (
                r"\??\GLOBALROOT\Device\HarddiskVolume4\Steam\Skyrim Special Edition\Data\mod.esp",
                r"GLOBALROOT\Device\HarddiskVolume4\Steam\Skyrim Special Edition",
            ),
            (
                r"\??\E:\STEAM~1\SKYRIM~1\Data\mod.esp",
                r"E:\STEAM~1\SKYRIM~1",
            ),
        ];
        for (name, form) in forms {
            assert_eq!(
                locate(name, &cfg),
                Some(Located {
                    rel: r"Data\mod.esp".to_string(),
                    via: alias,
                    form: form.to_string(),
                }),
                "{name}"
            );
        }
        // Matching ignores case; the rel and the form keep the spelling the caller used.
        assert_eq!(
            locate(r"e:\steam\skyrim special edition\data\MOD.esp", &cfg),
            Some(Located {
                rel: r"data\MOD.esp".to_string(),
                via: alias,
                form: r"e:\steam\skyrim special edition".to_string(),
            })
        );
        // Every form of the mount gives the mount.
        let mount_forms = [
            (r"\??\D:\Games\Skyrim\Data\mod.esp", r"D:\Games\Skyrim"),
            (
                r"\??\Volume{1111}\Games\Skyrim\Data\mod.esp",
                r"Volume{1111}\Games\Skyrim",
            ),
            (
                r"\Device\HarddiskVolume3\Games\Skyrim\Data\mod.esp",
                r"\Device\HarddiskVolume3\Games\Skyrim",
            ),
            (
                r"\??\GLOBALROOT\Device\HarddiskVolume3\Games\Skyrim\Data\mod.esp",
                r"GLOBALROOT\Device\HarddiskVolume3\Games\Skyrim",
            ),
            (
                r"\??\D:\GAMES~1\SKYRIM~1\Data\mod.esp",
                r"D:\GAMES~1\SKYRIM~1",
            ),
        ];
        for (name, form) in mount_forms {
            assert_eq!(
                locate(name, &cfg),
                Some(Located {
                    rel: r"Data\mod.esp".to_string(),
                    via: Via::Mount,
                    form: form.to_string(),
                }),
                "{name}"
            );
        }
    }

    #[test]
    fn a_name_that_only_starts_like_a_form_is_not_in_the_view() {
        let cfg = config();
        assert_eq!(rel_of(r"\??\D:\Games\SkyrimPrefix\x", &cfg), None);
        assert_eq!(
            rel_of(r"\??\E:\Steam\Skyrim Special Edition2\x", &cfg),
            None
        );
        assert_eq!(rel_of(r"\??\Volume{1111}\Games\Skyrimx", &cfg), None);
        assert_eq!(rel_of(r"\Device\HarddiskVolume4\Other\x", &cfg), None);
    }

    #[test]
    fn the_root_of_an_alias_is_the_empty_rel() {
        let cfg = config();
        assert_eq!(
            locate(r"\??\E:\Steam\Skyrim Special Edition", &cfg),
            Some(Located {
                rel: String::new(),
                via: Via::Alias(0),
                form: r"E:\Steam\Skyrim Special Edition".to_string(),
            })
        );
    }

    #[test]
    fn view_and_device_names_start_with_the_folder_the_handle_came_through() {
        let cfg = config();
        let alias = cfg.prefix(Via::Alias(0)).original.clone();
        assert_eq!(
            opened_view_path(Via::Alias(0), &alias, r"Data\mod.esp", &cfg).as_deref(),
            Some(r"\Steam\Skyrim Special Edition\Data\mod.esp")
        );
        assert_eq!(
            device_path(Via::Alias(0), &alias, r"Data\mod.esp", &cfg).as_deref(),
            Some(r"\Device\HarddiskVolume4\Steam\Skyrim Special Edition\Data\mod.esp")
        );
        assert_eq!(
            view_path(Via::Mount, "", &cfg).as_deref(),
            Some(r"\Games\Skyrim")
        );
        // The names keep the spelling the caller opened with, 8.3 components and all, whichever
        // form of the folder the name used.
        assert_eq!(
            opened_view_path(Via::Alias(0), r"E:\STEAM~1\SKYRIM~1", r"Data\mod.esp", &cfg)
                .as_deref(),
            Some(r"\STEAM~1\SKYRIM~1\Data\mod.esp")
        );
        assert_eq!(
            device_path(
                Via::Alias(0),
                r"\Device\HarddiskVolume4\STEAM~1\SKYRIM~1",
                r"Data\mod.esp",
                &cfg
            )
            .as_deref(),
            Some(r"\Device\HarddiskVolume4\STEAM~1\SKYRIM~1\Data\mod.esp")
        );
        assert_eq!(
            opened_view_path(Via::Alias(0), r"Volume{2222}\STEAM~1\SKYRIM~1", "", &cfg).as_deref(),
            Some(r"\STEAM~1\SKYRIM~1")
        );
        // A drive root has no tail: its view is the volume root.
        let mut root = config();
        root.prefixes[0].original = "D:".to_string();
        assert_eq!(view_path(Via::Mount, "", &root).as_deref(), Some("\\"));
        assert_eq!(view_path(Via::Mount, "x", &root).as_deref(), Some("\\x"));
    }

    #[test]
    fn a_device_is_needed_for_the_device_name() {
        let cfg = VfsConfig::from_json_str(
            r#"{"version": 2, "mount": "D:\\G", "upper": "C:\\u", "dll": "C:\\d.dll",
                "aliases": ["E:\\S"]}"#,
        )
        .unwrap();
        assert_eq!(device_path(Via::Mount, "D:\\G", "", &cfg), None);
        assert_eq!(
            view_path(Via::Alias(0), "x", &cfg).as_deref(),
            Some(r"\S\x")
        );
    }

    /// Windows normalizes `FileNormalizedNameInformation`, and with it what
    /// `GetFinalPathNameByHandle` answers for its normalized flags: every component is named in its
    /// long form, whichever spelling the caller opened. `FileNameInformation` (and the name inside
    /// `FileAllInformation`) keeps the spelling it was opened with. A runner's `TEMP` is an 8.3 name,
    /// so the two answers differ there, and the VFS must answer each the way the real file does.
    #[test]
    fn the_normalized_name_of_a_short_folder_is_its_long_name() {
        let root = tempfile::Builder::new()
            .prefix("agora-vfs-normalized-a-long-folder-name-")
            .tempdir()
            .unwrap();
        let upper = root.path().join("upper");
        let lower = root.path().join("lower");
        for dir in [upper.join("Data"), lower.join("Data")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(upper.join("Data").join("mod.esp"), b"UPPER").unwrap();
        std::fs::write(lower.join("Data").join("mod.esp"), b"LOWER").unwrap();
        let long = match unsafe { long_path(&root.path().to_string_lossy()) } {
            Some(long) => long,
            None => {
                eprintln!("skipped: this volume gave no long form for the temp folder");
                return;
            }
        };
        let short = unsafe { short_path(&long) }.expect("this path has a form");
        if agora_game_api::fold_path_case(&short) == agora_game_api::fold_path_case(&long) {
            eprintln!("skipped: this volume has no 8.3 form for {long}");
            return;
        }
        let json = serde_json::json!({
            "version": 1,
            "mount": short,
            "upper": upper,
            "lowers": [lower],
            "dll": "C:\\d.dll",
        });
        let cfg = VfsConfig::from_json_str(&json.to_string()).unwrap();
        // The folder as the caller opened it, which is what FileNameInformation reports.
        assert_eq!(
            view_path(Via::Mount, r"Data\mod.esp", &cfg).as_deref(),
            Some(format!(r"{}\Data\mod.esp", &short[2..]).as_str())
        );
        // The normalized classes: the folder and the file as the filesystem spells them.
        let want = format!(r"{}\Data\mod.esp", &long[2..]);
        assert_eq!(
            normalized_view_path(Via::Mount, r"Data\mod.esp", false, &cfg).as_deref(),
            Some(want.as_str()),
            "the upper file's normalized name"
        );
        assert_eq!(
            normalized_view_path(Via::Mount, r"Data\mod.esp", true, &cfg).as_deref(),
            Some(want.as_str()),
            "the lower file's normalized name"
        );
        // The folder itself has no file below it to name.
        assert_eq!(
            normalized_view_path(Via::Mount, "", false, &cfg).as_deref(),
            Some(&long[2..])
        );
        // A name the view cannot spell is not guessed at: the caller keeps the name it has.
        assert_eq!(
            normalized_view_path(Via::Mount, r"..\Data\mod.esp", false, &cfg),
            None
        );
    }

    /// A runner's `TEMP` can be the 8.3 form of the folder (`C:\Users\RUNNER~1\...`), while a
    /// handle reports its long path. The configuration's forms must cover both, or relative names
    /// (which go through the current-directory handle) are not located at all.
    #[test]
    fn a_short_configured_path_also_matches_its_long_form() {
        let root = std::env::temp_dir().join(format!(
            "agora-vfs-long-form-{}-a-long-name",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let long = root.to_string_lossy().to_string();
        let short = unsafe { short_path(&long) }.expect("this path has a form");
        let Some(short_long) = (unsafe { long_path(&short) }) else {
            eprintln!("skipped: this volume gave no long form for {short}");
            let _ = std::fs::remove_dir_all(&root);
            return;
        };
        if agora_game_api::fold_path_case(&short) == agora_game_api::fold_path_case(&short_long) {
            eprintln!("skipped: this volume has no 8.3 form for {long}");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let json = serde_json::json!({
            "version": 1,
            "mount": short,
            "upper": std::env::temp_dir().join(format!("agora-vfs-form-upper-{}", std::process::id())),
            "lowers": [],
            "dll": "C:\\d.dll",
        });
        let mut cfg = VfsConfig::from_json_str(&json.to_string()).unwrap();
        add_system_forms(&mut cfg);
        assert_eq!(
            rel_of(&format!(r"{short_long}\Data\mod.esp"), &cfg),
            Some(r"Data\mod.esp".to_string())
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
