use agora_game_api::VolumeInfo;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Default)]
pub struct VolumeDetector {
    // Only the Windows lookup caches.
    #[cfg_attr(not(windows), allow(dead_code))]
    cache: Mutex<HashMap<PathBuf, Option<VolumeInfo>>>,
}

impl VolumeDetector {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn get_volume_info(&self, path: &Path) -> Option<VolumeInfo> {
        #[cfg(windows)]
        {
            self.get_windows_volume_info(path)
        }
        #[cfg(unix)]
        {
            self.get_unix_volume_info(path)
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = path;
            None
        }
    }

    #[cfg(windows)]
    fn get_windows_volume_info(&self, path: &Path) -> Option<VolumeInfo> {
        use std::os::windows::ffi::OsStrExt;

        // 1. Get volume path name
        let volume_root = get_volume_mount_root(path)?;

        // Check cache
        if let Ok(guard) = self.cache.lock() {
            if let Some(cached) = guard.get(&volume_root) {
                return cached.clone();
            }
        }

        // 2. Query volume information
        let wide_volume_root: Vec<u16> = volume_root
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut serial_number: u32 = 0;
        let mut max_component_len: u32 = 0;
        let mut flags: u32 = 0;
        let mut fs_name_buf = [0u16; 260];

        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW(
                wide_volume_root.as_ptr(),
                std::ptr::null_mut(),
                0,
                &mut serial_number,
                &mut max_component_len,
                &mut flags,
                fs_name_buf.as_mut_ptr(),
                fs_name_buf.len() as u32,
            )
        };

        let result = if ok != 0 {
            let fs_name_len = fs_name_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(fs_name_buf.len());
            let fs_name = String::from_utf16_lossy(&fs_name_buf[..fs_name_len]);

            // FILE_SUPPORTS_HARD_LINKS = 0x0040_0000
            // FILE_SUPPORTS_BLOCK_REFCOUNTING = 0x0800_0000
            let supports_hardlinks = (flags & 0x0040_0000) != 0;
            let supports_file_clones = (flags & 0x0800_0000) != 0;

            Some(VolumeInfo {
                id: format!("{:08X}", serial_number),
                filesystem: fs_name,
                supports_hardlinks,
                supports_file_clones,
            })
        } else {
            None
        };

        if let Ok(mut guard) = self.cache.lock() {
            guard.insert(volume_root, result.clone());
        }

        result
    }

    #[cfg(unix)]
    fn get_unix_volume_info(&self, path: &Path) -> Option<VolumeInfo> {
        use std::os::unix::fs::MetadataExt;
        let (probe, metadata) = unix_volume_probe(path)?;
        let filesystem = unix_filesystem(probe)?;

        Some(VolumeInfo {
            id: format!("{:x}", metadata.dev()),
            filesystem: filesystem.to_string(),
            // Some drivers expose only a generic filesystem type (such as FUSE).
            // In that case the actual link operation has the final say.
            supports_hardlinks: !matches!(filesystem, "FAT" | "exFAT"),
            supports_file_clones: false,
        })
    }
}

/// An uncreated folder lives on the volume of its closest existing ancestor. Stop if
/// the path cannot be resolved, including when an ancestor is a dangling symlink.
#[cfg(unix)]
fn unix_volume_probe(path: &Path) -> Option<(&Path, std::fs::Metadata)> {
    use std::io::ErrorKind::NotFound;

    for ancestor in path.ancestors() {
        let probe = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        match std::fs::symlink_metadata(probe) {
            Ok(meta) if meta.is_symlink() => return Some((probe, std::fs::metadata(probe).ok()?)),
            Ok(meta) => return Some((probe, meta)),
            Err(error) if error.kind() == NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

#[cfg(unix)]
pub(crate) fn unix_device_id(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    unix_volume_probe(path).map(|(_, metadata)| metadata.dev())
}

#[cfg(target_os = "linux")]
fn unix_filesystem(path: &Path) -> Option<&'static str> {
    use nix::sys::statfs::{statfs, FsType, MSDOS_SUPER_MAGIC};

    // EXFAT_SUPER_MAGIC from Linux's UAPI header linux/magic.h.
    const EXFAT_SUPER_MAGIC: FsType = FsType(0x2011_bab0);
    Some(match statfs(path).ok()?.filesystem_type() {
        MSDOS_SUPER_MAGIC => "FAT",
        EXFAT_SUPER_MAGIC => "exFAT",
        _ => "unknown",
    })
}

#[cfg(target_os = "macos")]
fn unix_filesystem(path: &Path) -> Option<&'static str> {
    use nix::sys::statfs::statfs;

    Some(match statfs(path).ok()?.filesystem_type_name() {
        "msdos" => "FAT",
        "exfat" => "exFAT",
        _ => "unknown",
    })
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn unix_filesystem(_path: &Path) -> Option<&'static str> {
    Some("unknown")
}

/// Walk a resolved Unix path to its filesystem boundary without relying on a mount table.
#[cfg(any(unix, test))]
pub(crate) fn unix_mount_root(
    path: &Path,
    device: u64,
    device_id: impl Fn(&Path) -> Option<u64>,
) -> Option<&Path> {
    let mut root = path;
    for parent in path
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
    {
        if device_id(parent)? != device {
            break;
        }
        root = parent;
    }
    Some(root)
}

/// Query the volume mount root for a path.
pub fn get_volume_mount_root(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let wide_path: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let mut volume_path_buf = [0u16; 512];
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW(
                wide_path.as_ptr(),
                volume_path_buf.as_mut_ptr(),
                volume_path_buf.len() as u32,
            )
        };
        if ok == 0 {
            return None;
        }

        let volume_path_len = volume_path_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(volume_path_buf.len());
        Some(PathBuf::from(std::ffi::OsString::from_wide(
            &volume_path_buf[..volume_path_len],
        )))
    }
    #[cfg(unix)]
    {
        let (probe, _) = unix_volume_probe(path)?;
        let resolved = resolved(probe)?;
        unix_mount_root(&resolved, unix_device_id(&resolved)?, unix_device_id)
            .map(Path::to_path_buf)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        None
    }
}

/// `path` with its symlinks resolved, so device ids and mount roots are read from the real folder.
/// `None` when it cannot be resolved; callers treat that as "cannot tell which drive", never as a
/// match.
pub(crate) fn resolved(path: &Path) -> Option<PathBuf> {
    let Ok(resolved) = path.canonicalize() else {
        return None;
    };
    Some(resolved)
}
