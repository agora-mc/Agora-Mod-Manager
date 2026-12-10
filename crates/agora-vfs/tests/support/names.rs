//! Name queries on an open handle, shared by the probe (`src/bin/probe/alias.rs`, run under the VFS)
//! and the real-DLL test (`tests/alias.rs`, run unhooked as the reference). The same code on both
//! sides makes the results comparable byte for byte.

// Included by both the probe and the test, and each uses only part of it.
#![allow(dead_code)]

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    FileNameInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

/// The `GetFinalPathNameByHandleW` flags the test compares: DOS and volume GUID (normalized),
/// NT device, and the opened name in DOS and NT form.
pub const GFPN_FLAGS: &[u32] = &[0x0, 0x1, 0x2, 0x8, 0xA];

/// The buffer lengths every name query is tried with, from zero past every boundary measured.
pub const LENGTHS: std::ops::RangeInclusive<u32> = 0..=260;

/// The lengths the by-name queries are tried with: the boundaries the name block changes at. Each
/// call opens the file, so this sweep is not every length.
pub const BY_NAME_LENGTHS: &[u32] = &[
    0, 4, 7, 8, 9, 95, 96, 99, 100, 101, 103, 104, 105, 133, 134, 199, 200, 260,
];

const BUF: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gfpn {
    pub flags: u32,
    pub path: String,
    pub error: u32,
}

/// One query with a buffer of `len` bytes. `status` is the NTSTATUS (or 0), `info` the IO status
/// Information, the ReturnLength, or whether the call succeeded, and `error` the Win32 error.
/// `bytes` is the buffer after the call, normalised (see `queries`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub kind: String,
    pub len: u32,
    pub status: u32,
    pub info: u64,
    pub error: u32,
    pub bytes: String,
}

/// Everything the test compares for one handle, and for its name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Parity {
    pub gfpn: Vec<Gfpn>,
    pub queries: Vec<Query>,
    /// `NtQueryInformationByName` on the same file, asked by its path: empty when the caller did not
    /// ask (a handle alone cannot name its file).
    #[serde(default)]
    pub by_name: Vec<Query>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// The UNICODE_STRING layout NtQueryObject writes (pointer-sized, as in the kernel's structure).
#[repr(C)]
pub struct Unicode {
    pub length: u16,
    pub maximum_length: u16,
    pub buffer: *mut u16,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: HANDLE,
    object_name: *mut Unicode,
    attributes: u32,
    security_descriptor: *mut c_void,
    security_qos: *mut c_void,
}

type NtCreateFile = unsafe extern "system" fn(
    *mut HANDLE,
    u32,
    *const ObjectAttributes,
    *mut [usize; 2],
    *const i64,
    u32,
    u32,
    u32,
    u32,
    *mut c_void,
    u32,
) -> i32;

/// A file or folder opened by NT name (`\??\...`, `\Device\...`, or relative to `root`), through
/// ntdll's NtCreateFile, so the name reaches the hooks exactly as the game's own would. Closed on drop.
pub struct NtOpen(HANDLE);

impl NtOpen {
    pub fn file(root: Option<HANDLE>, name: &str, directory: bool) -> Result<NtOpen, i32> {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        let mut uni = Unicode {
            length: (wide.len() * 2) as u16,
            maximum_length: (wide.len() * 2) as u16,
            buffer: wide.as_mut_ptr(),
        };
        let oa = ObjectAttributes {
            length: std::mem::size_of::<ObjectAttributes>() as u32,
            root_directory: root.unwrap_or(std::ptr::null_mut()),
            object_name: &mut uni,
            attributes: 0x40, // OBJ_CASE_INSENSITIVE
            security_descriptor: std::ptr::null_mut(),
            security_qos: std::ptr::null_mut(),
        };
        let mut handle: HANDLE = std::ptr::null_mut();
        let mut iosb = [0usize; 2];
        let create: NtCreateFile = unsafe { ntdll("NtCreateFile") };
        let options = 0x20 | if directory { 0x1 } else { 0x40 }; // synchronous; directory or not
        let status = unsafe {
            create(
                &mut handle,
                0x8000_0000 | 0x0010_0000, // GENERIC_READ | SYNCHRONIZE
                &oa,
                &mut iosb,
                std::ptr::null(),
                0,
                7, // share read, write, delete
                1, // FILE_OPEN
                options,
                std::ptr::null_mut(),
                0,
            )
        };
        if status < 0 {
            Err(status)
        } else {
            Ok(NtOpen(handle))
        }
    }

    pub fn handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for NtOpen {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

pub type QueryInformationFile =
    unsafe extern "system" fn(HANDLE, *mut [usize; 2], *mut c_void, u32, u32) -> i32;
type QueryInformationByName = unsafe extern "system" fn(
    *const ObjectAttributes,
    *mut [usize; 2],
    *mut c_void,
    u32,
    u32,
) -> i32;
pub type QueryObject = unsafe extern "system" fn(HANDLE, u32, *mut c_void, u32, *mut u32) -> i32;

pub unsafe fn ntdll<T: Copy>(name: &str) -> T {
    let module: Vec<u16> = "ntdll.dll".encode_utf16().chain(Some(0)).collect();
    let symbol = std::ffi::CString::new(name).unwrap();
    let f = GetProcAddress(
        GetModuleHandleW(module.as_ptr()),
        symbol.as_ptr() as *const u8,
    )
    .unwrap_or_else(|| panic!("ntdll has no {name}"));
    std::mem::transmute_copy(&f)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// GetFinalPathNameByHandleW for each flag in `GFPN_FLAGS`.
pub unsafe fn gfpn(handle: HANDLE) -> Vec<Gfpn> {
    GFPN_FLAGS
        .iter()
        .map(|&flags| {
            let mut buf = vec![0u16; 2048];
            let n = GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, flags);
            let (path, error) = if n == 0 || n as usize >= buf.len() {
                (
                    String::new(),
                    windows_sys::Win32::Foundation::GetLastError(),
                )
            } else {
                (String::from_utf16_lossy(&buf[..n as usize]), 0)
            };
            Gfpn { flags, path, error }
        })
        .collect()
}

/// Name queries on `handle` for every length in `LENGTHS`:
/// - NtQueryInformationFile FileNameInformation (9), FileNormalizedNameInformation (48) and
///   FileAllInformation (18); the fixed part of class 18 is the real file's and is zeroed, so only
///   the name part is compared;
/// - NtQueryObject ObjectNameInformation (1); the Buffer pointer is written as an offset from the
///   buffer, since the two sides allocate at different addresses;
/// - GetFileInformationByHandleEx FileNameInfo.
pub unsafe fn queries(handle: HANDLE) -> Vec<Query> {
    let qif: QueryInformationFile = ntdll("NtQueryInformationFile");
    let qo: QueryObject = ntdll("NtQueryObject");
    let header_size = std::mem::size_of::<Unicode>();
    let ptr_at = std::mem::offset_of!(Unicode, buffer);
    let mut out = Vec::new();
    for len in LENGTHS {
        for (kind, class) in [("nq9", 9u32), ("nq48", 48), ("nq18", 18)] {
            let mut buf = vec![0xAAu8; BUF];
            let mut iosb = [0usize; 2];
            let status = qif(
                handle,
                &mut iosb,
                buf.as_mut_ptr() as *mut c_void,
                len,
                class,
            );
            if class == 18 {
                let fixed = (len as usize).min(96);
                buf[..fixed].fill(0);
            }
            out.push(Query {
                kind: kind.to_string(),
                len,
                status: status as u32,
                info: iosb[1] as u64,
                error: 0,
                bytes: hex(&buf[..len as usize]),
            });
        }

        let mut buf = vec![0xAAu8; BUF];
        let base = buf.as_ptr() as usize;
        let mut ret = 0xDEAD_BEEFu32;
        let status = qo(handle, 1, buf.as_mut_ptr() as *mut c_void, len, &mut ret);
        if len as usize >= header_size {
            let slot = ptr_at..ptr_at + std::mem::size_of::<usize>();
            let pointer = usize::from_le_bytes(buf[slot.clone()].try_into().unwrap());
            if pointer >= base && pointer < base + BUF {
                buf[slot].copy_from_slice(&(pointer - base).to_le_bytes());
            }
        }
        out.push(Query {
            kind: "obj1".to_string(),
            len,
            status: status as u32,
            info: ret as u64,
            error: 0,
            bytes: hex(&buf[..len as usize]),
        });

        let mut buf = vec![0xAAu8; BUF];
        let ok = GetFileInformationByHandleEx(
            handle,
            FileNameInfo,
            buf.as_mut_ptr() as *mut c_void,
            len,
        );
        let error = if ok == 0 {
            windows_sys::Win32::Foundation::GetLastError()
        } else {
            0
        };
        out.push(Query {
            kind: "gfie".to_string(),
            len,
            status: 0,
            info: ok as u64,
            error,
            bytes: hex(&buf[..len as usize]),
        });
    }
    out
}

/// Both halves of the comparison for one handle.
pub unsafe fn parity(handle: HANDLE) -> Parity {
    Parity {
        gfpn: gfpn(handle),
        queries: queries(handle),
        by_name: Vec::new(),
    }
}

/// `NtQueryInformationByName` on `path`, for the name classes and two attribute classes, at the
/// lengths in [`BY_NAME_LENGTHS`]: the answer a caller gets for a name it has not opened.
///
/// Measured on Windows 11 24H2: the kernel refuses every one of these classes by name — the name
/// classes (9, 48 and 18) and the attribute classes (4, 34) alike answer `STATUS_INVALID_PARAMETER`
/// from 8 bytes up and `STATUS_INFO_LENGTH_MISMATCH` below, on a real file and through the VFS. No
/// by-name answer is a path, so what this pins is that the hooks leave these answers alone (a hook
/// that started naming the layer's file here would differ).
pub unsafe fn by_name(path: &str) -> Vec<Query> {
    let by_name: QueryInformationByName = ntdll("NtQueryInformationByName");
    // An NT name: the Win32 drive form has to be given as `\??\C:\...`, as every NT open in these
    // tests does.
    let nt_name = if path.starts_with('\\') {
        path.to_string()
    } else {
        format!(r"\??\{path}")
    };
    let wide: Vec<u16> = nt_name.encode_utf16().collect();
    let mut out = Vec::new();
    for &len in BY_NAME_LENGTHS {
        for (kind, class) in [
            ("bn9", 9u32),
            ("bn48", 48),
            ("bn18", 18),
            ("bn4", 4),
            ("bn34", 34),
        ] {
            let mut name = wide.clone();
            let mut uni = Unicode {
                length: (name.len() * 2) as u16,
                maximum_length: (name.len() * 2) as u16,
                buffer: name.as_mut_ptr(),
            };
            let oa = ObjectAttributes {
                length: std::mem::size_of::<ObjectAttributes>() as u32,
                root_directory: std::ptr::null_mut(),
                object_name: &mut uni,
                attributes: 0x40, // OBJ_CASE_INSENSITIVE
                security_descriptor: std::ptr::null_mut(),
                security_qos: std::ptr::null_mut(),
            };
            let mut buf = vec![0xAAu8; BUF];
            let mut iosb = [0usize; 2];
            let status = by_name(&oa, &mut iosb, buf.as_mut_ptr() as *mut c_void, len, class);
            if class == 18 {
                let fixed = (len as usize).min(96);
                buf[..fixed].fill(0);
            }
            out.push(Query {
                kind: kind.to_string(),
                len,
                status: status as u32,
                info: iosb[1] as u64,
                error: 0,
                bytes: hex(&buf[..len as usize]),
            });
        }
    }
    out
}

/// A wide, NUL-terminated copy of `s`.
pub fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(Some(0))
        .collect()
}

/// The long form of a path, from GetLongPathNameW.
pub fn long_form(path: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    let wide = wide(path);
    let mut buf = vec![0u16; 1024];
    let n = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    (n > 0 && (n as usize) < buf.len()).then(|| String::from_utf16_lossy(&buf[..n as usize]))
}

/// The 8.3 form of a path, from GetShortPathNameW, when the volume gives a different one.
pub fn short_form(long: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let wide = wide(long);
    let mut buf = vec![0u16; 1024];
    let n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 || n as usize >= buf.len() {
        return None;
    }
    let short = String::from_utf16_lossy(&buf[..n as usize]);
    (short != long).then_some(short)
}
