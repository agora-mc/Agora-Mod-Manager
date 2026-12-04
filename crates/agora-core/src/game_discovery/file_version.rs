use std::path::Path;

/// Read a Windows executable or DLL's file version from its `VS_FIXEDFILEINFO` resource.
///
/// Keep the native Windows result, which can differ from the on-disk version for system files.
#[cfg(windows)]
pub fn read_file_version(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
    };

    let wide_path: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut dummy: u32 = 0;
    let size = unsafe { GetFileVersionInfoSizeW(wide_path.as_ptr(), &mut dummy) };
    if size == 0 || size > 16 * 1024 * 1024 {
        return None;
    }

    let mut buffer = vec![0u8; size as usize];
    let ok =
        unsafe { GetFileVersionInfoW(wide_path.as_ptr(), 0, size, buffer.as_mut_ptr() as *mut _) };
    if ok == 0 {
        return None;
    }

    let sub_block: Vec<u16> = "\\\0".encode_utf16().collect();
    let mut lp_buffer: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut len: u32 = 0;

    let ok = unsafe {
        VerQueryValueW(
            buffer.as_ptr() as *const _,
            sub_block.as_ptr(),
            &mut lp_buffer,
            &mut len,
        )
    };
    if ok == 0 || lp_buffer.is_null() || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>() {
        return None;
    }

    // The pointer is into `buffer`, which a byte vector does not align.
    let info = unsafe { std::ptr::read_unaligned(lp_buffer as *const VS_FIXEDFILEINFO) };
    if info.dwSignature != 0xFEEF_04BD {
        return None;
    }
    let major = (info.dwFileVersionMS >> 16) & 0xffff;
    let minor = info.dwFileVersionMS & 0xffff;
    let build = (info.dwFileVersionLS >> 16) & 0xffff;
    let revision = info.dwFileVersionLS & 0xffff;

    Some(format!("{major}.{minor}.{build}.{revision}"))
}

/// Read a Windows executable or DLL's file version directly from its PE resource directory.
#[cfg(not(windows))]
pub fn read_file_version(path: &Path) -> Option<String> {
    read_file_version_from_pe(path)
}

#[cfg(any(not(windows), test))]
pub(crate) fn read_file_version_from_pe(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let [major, minor, build, revision] = crate::pe_version::read_open_file_version(file).ok()?;
    Some(format!("{major}.{minor}.{build}.{revision}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::pe_version::fixture::{synthetic_pe, FIXED_INFO_OFFSET, VERSION_BLOB_OFFSET};

    #[test]
    fn read_file_version_from_pe_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game.exe");
        for magic in [0x10b, 0x20b] {
            std::fs::write(&path, synthetic_pe(magic, [1, 6, 1170, 0])).unwrap();
            assert_eq!(
                read_file_version_from_pe(&path).as_deref(),
                Some("1.6.1170.0")
            );
        }
    }

    #[test]
    fn read_file_version_rejects_malformed_resources() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game.exe");
        let valid = synthetic_pe(0x20b, [1, 6, 1170, 0]);
        let mut wrong_signature = valid.clone();
        wrong_signature[FIXED_INFO_OFFSET] = 0;
        let mut huge_pe_offset = valid.clone();
        huge_pe_offset[0x3c..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut huge_resource_offset = valid.clone();
        huge_resource_offset[0x214..0x218].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut wrong_key = valid.clone();
        wrong_key[VERSION_BLOB_OFFSET + 6] = b'X';
        let mut short_root = valid.clone();
        short_root[VERSION_BLOB_OFFSET..VERSION_BLOB_OFFSET + 2]
            .copy_from_slice(&56u16.to_le_bytes());
        for (name, bytes) in [
            ("truncated", &valid[..FIXED_INFO_OFFSET + 16]),
            ("wrong signature", wrong_signature.as_slice()),
            ("huge PE offset", huge_pe_offset.as_slice()),
            ("huge resource offset", huge_resource_offset.as_slice()),
            ("wrong key", wrong_key.as_slice()),
            ("short root length", short_root.as_slice()),
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(read_file_version_from_pe(&path), None, "{name}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn read_file_version_compares_pe_and_windows_on_system_binaries() {
        for path in [
            Path::new(r"C:\Windows\System32\kernel32.dll"),
            Path::new(r"C:\Windows\System32\notepad.exe"),
        ] {
            if path.exists() {
                let native = read_file_version(path).expect("Windows API version");
                let portable = read_file_version_from_pe(path).expect("on-disk PE version");
                println!(
                    "{}: Windows API {native}, PE resource {portable}",
                    path.display()
                );
                // Windows can report 6.2 for system files whose real major/minor is 10.0.
                match (native.strip_prefix("6.2."), portable.strip_prefix("10.0.")) {
                    (Some(native_build), Some(pe_build)) => assert_eq!(native_build, pe_build),
                    _ => assert_eq!(native, portable, "{path:?}"),
                }
            }
        }
    }
}
