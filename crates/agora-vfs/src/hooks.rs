use std::collections::HashSet;
use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use retour::GenericDetour;
use windows_sys::Win32::Foundation::{
    CloseHandle, SetLastError, BOOL, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, FILE_RENAME_INFO};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::cfg;
use crate::config::RuntimeConfig;
use crate::handles;
use crate::listing::*;
use crate::nt::*;
use crate::paths::*;
use crate::reverse::{
    fill_name_block, fill_object_name, FILE_ALL_MIN_LEN, FILE_ALL_NAME_AT, FILE_NAME_MIN_LEN,
};
use crate::util::{catch_hook_panic, guarded, is_inside, lock_recover, log};
use crate::Tracked;

/// Win32 error codes a refused process start reports.
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_ACCESS_DENIED: u32 = 5;

type NtQueryInformationFileFn =
    unsafe extern "system" fn(HANDLE, *mut c_void, *mut c_void, u32, u32) -> NTSTATUS;
type NtQueryObjectFn =
    unsafe extern "system" fn(HANDLE, u32, *mut c_void, u32, *mut u32) -> NTSTATUS;
type NtDeleteFileFn = unsafe extern "system" fn(*mut ObjectAttributes) -> NTSTATUS;

type NtCreateFileFn = unsafe extern "system" fn(
    *mut HANDLE,
    u32,
    *mut ObjectAttributes,
    *mut c_void,
    *mut i64,
    u32,
    u32,
    u32,
    u32,
    *mut c_void,
    u32,
) -> NTSTATUS;
type NtOpenFileFn = unsafe extern "system" fn(
    *mut HANDLE,
    u32,
    *mut ObjectAttributes,
    *mut c_void,
    u32,
    u32,
) -> NTSTATUS;
type NtSetInformationFileFn =
    unsafe extern "system" fn(HANDLE, *mut c_void, *mut c_void, u32, u32) -> NTSTATUS;
type NtQueryAttributesFileFn =
    unsafe extern "system" fn(*mut ObjectAttributes, *mut c_void) -> NTSTATUS;
type NtCloseFn = unsafe extern "system" fn(HANDLE) -> NTSTATUS;
type NtQueryInformationByNameFn = unsafe extern "system" fn(
    *mut ObjectAttributes,
    *mut c_void,
    *mut c_void,
    u32,
    u32,
) -> NTSTATUS;
type CreateProcessInternalWFn = unsafe extern "system" fn(
    HANDLE,
    *const u16,
    *mut u16,
    *const c_void,
    *const c_void,
    BOOL,
    u32,
    *const c_void,
    *const u16,
    *const c_void,
    *mut PROCESS_INFORMATION,
    *mut HANDLE,
) -> BOOL;
pub type NtQueryDirectoryFileFn = unsafe extern "system" fn(
    HANDLE,
    HANDLE,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    u32,
    u32,
    u8,
    *mut UnicodeString,
    u8,
) -> NTSTATUS;
pub type NtQueryDirectoryFileExFn = unsafe extern "system" fn(
    HANDLE,
    HANDLE,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    *mut c_void,
    u32,
    u32,
    u32,
    *mut UnicodeString,
) -> NTSTATUS;

pub struct Hooks {
    pub create: GenericDetour<NtCreateFileFn>,
    pub open: GenericDetour<NtOpenFileFn>,
    pub set_info: GenericDetour<NtSetInformationFileFn>,
    pub query_attr: GenericDetour<NtQueryAttributesFileFn>,
    pub query_full_attr: GenericDetour<NtQueryAttributesFileFn>,
    pub close: GenericDetour<NtCloseFn>,
    pub delete: GenericDetour<NtDeleteFileFn>,
    pub create_process: GenericDetour<CreateProcessInternalWFn>,
    pub query_dir: GenericDetour<NtQueryDirectoryFileFn>,
    pub query_dir_ex: GenericDetour<NtQueryDirectoryFileExFn>,
    pub query_by_name: GenericDetour<NtQueryInformationByNameFn>,
    pub query_info: GenericDetour<NtQueryInformationFileFn>,
    pub query_object: GenericDetour<NtQueryObjectFn>,
}
unsafe impl Sync for Hooks {}
unsafe impl Send for Hooks {}

static HOOKS: OnceLock<Hooks> = OnceLock::new();
pub fn hooks() -> &'static Hooks {
    HOOKS.get().expect("agora-vfs hooks")
}

/// A heap-held OBJECT_ATTRIBUTES naming `path`, kept alive for the duration of the call.
pub struct Redirect {
    pub _wide: Vec<u16>,
    pub _name: Box<UnicodeString>,
    pub attrs: Box<ObjectAttributes>,
}

pub unsafe fn redirect(original: *const ObjectAttributes, path: &Path) -> Redirect {
    let mut wide: Vec<u16> = "\\??\\"
        .encode_utf16()
        .chain(path.as_os_str().encode_wide())
        .collect();
    let len = (wide.len() * 2) as u16;
    let mut name = Box::new(UnicodeString {
        length: len,
        maximum_length: len,
        buffer: wide.as_mut_ptr(),
    });
    let attrs = Box::new(ObjectAttributes {
        length: std::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: std::ptr::null_mut(),
        object_name: &mut *name,
        attributes: (*original).attributes,
        security_descriptor: (*original).security_descriptor,
        security_quality_of_service: (*original).security_quality_of_service,
    });
    Redirect {
        _wide: wide,
        _name: name,
        attrs,
    }
}

pub enum Plan {
    Passthrough,
    Fail(NTSTATUS),
    Open {
        path: PathBuf,
        access: u32,
        disposition: u32,
        options: u32,
        track: Tracked,
    },
}

/// `path:stream`, for an NTFS alternate data stream.
fn with_stream(path: PathBuf, stream: Option<&str>) -> PathBuf {
    match stream {
        Some(s) => {
            let mut os = path.into_os_string();
            os.push(":");
            os.push(s);
            PathBuf::from(os)
        }
        None => path,
    }
}

/// Splits a rel into a normalized base path and its alternate data stream, if any. A `:` is only a
/// stream separator in the final component; anywhere else, or an empty base, is not a plain path.
fn split_stream(rel: &str) -> Option<(String, Option<&str>)> {
    let Some(colon) = rel.find(':') else {
        return normalize_rel(rel).map(|base| (base, None));
    };
    let (base, rest) = rel.split_at(colon);
    let stream = &rest[1..];
    if base.is_empty() || stream.is_empty() || stream.contains(['\\', '/']) {
        return None;
    }
    normalize_rel(base).map(|base| (base, Some(stream)))
}

pub fn plan_open(
    Located { rel, via, form }: Located,
    mut access: u32,
    disposition: u32,
    options: u32,
    cfg: &RuntimeConfig,
) -> Plan {
    let (base, stream) = match split_stream(&rel) {
        Some(parts) => parts,
        None => {
            log(format!("refused a name outside the view: {rel:?}"));
            return Plan::Fail(STATUS_OBJECT_PATH_INVALID);
        }
    };
    let rel = match stream {
        Some(s) => format!("{base}:{s}"),
        None => base.clone(),
    };
    let wants_write = access & WRITE_RIGHTS != 0;
    let truncates = matches!(
        disposition,
        FILE_SUPERSEDE | FILE_OVERWRITE | FILE_OVERWRITE_IF
    );
    let creates = matches!(
        disposition,
        FILE_CREATE | FILE_OPEN_IF | FILE_OVERWRITE_IF | FILE_SUPERSEDE
    );
    let delete_on_close = options & FILE_DELETE_ON_CLOSE != 0;
    let upper_track = |rel: &str, dir: bool| Tracked {
        rel: rel.to_string(),
        via,
        form: form.clone(),
        lower: false,
        delete_on_close: false,
        dir,
    };
    match resolve(&base, cfg) {
        Resolved::Missing if base.is_empty() => {
            // The mount folder itself: open the real one, list it merged. It is a lower-layer
            // folder, so the handle must not carry rights to delete or change it: set_info only
            // intercepts handles tracked as lower, and a rename or delete through this one would
            // reach the real folder.
            access = (access & !(WRITE_RIGHTS | DELETE_ACCESS | MAXIMUM_ALLOWED))
                | GENERIC_READ
                | GENERIC_EXECUTE
                | SYNCHRONIZE;
            let path = PathBuf::from(&cfg.mount_original);
            Plan::Open {
                path,
                access,
                disposition,
                options,
                track: upper_track(&rel, true),
            }
        }
        Resolved::Upper(path) => {
            let dir = path.is_dir();
            Plan::Open {
                path: with_stream(path, stream),
                access,
                disposition,
                options,
                track: upper_track(&rel, dir),
            }
        }
        Resolved::Lower(lower) => {
            if lower.is_dir() {
                if stream.is_some() && (wants_write || truncates) {
                    // A folder cannot be copied up, so writing its stream would change the lower.
                    return Plan::Fail(STATUS_ACCESS_DENIED);
                }
                if disposition == FILE_CREATE && stream.is_none() {
                    return Plan::Fail(STATUS_OBJECT_NAME_COLLISION);
                }
                // Directories are only ever read from a lower layer.
                let access = (access & !(WRITE_RIGHTS | DELETE_ACCESS | MAXIMUM_ALLOWED))
                    | GENERIC_READ
                    | SYNCHRONIZE;
                let track = Tracked {
                    rel,
                    via,
                    form,
                    lower: true,
                    delete_on_close,
                    dir: true,
                };
                return Plan::Open {
                    path: with_stream(lower, stream),
                    access,
                    disposition: FILE_OPEN,
                    options: options & !FILE_DELETE_ON_CLOSE,
                    track,
                };
            }
            if disposition == FILE_CREATE && stream.is_none() {
                return Plan::Fail(STATUS_OBJECT_NAME_COLLISION);
            }
            if wants_write || truncates {
                // Copy up. A whole-file rewrite needs no copy of the old bytes, but a stream write
                // always does: the file's data must survive while the stream is written beside it.
                let upper = upper_for_write(&base, &cfg.upper);
                if !truncates || stream.is_some() {
                    if let Err(e) = copy_up(&lower, &upper, |from, to| {
                        std::fs::copy(from, to).map(|_| ())
                    }) {
                        log(format!("copy-up {rel} failed: {e}"));
                        return Plan::Fail(STATUS_ACCESS_DENIED);
                    }
                    log(format!(
                        "copy-up {rel} ({} bytes)",
                        std::fs::metadata(&upper).map(|m| m.len()).unwrap_or(0)
                    ));
                } else {
                    log(format!("redirect rewrite {rel}"));
                }
                let disposition = if disposition == FILE_CREATE {
                    // Whether this stream already exists in the lower file is not visible here, so
                    // let the upper copy take it either way.
                    FILE_OPEN_IF
                } else if disposition == FILE_OVERWRITE {
                    FILE_OVERWRITE_IF
                } else {
                    disposition
                };
                let track = Tracked {
                    rel,
                    via,
                    form,
                    lower: false,
                    delete_on_close,
                    dir: false,
                };
                return Plan::Open {
                    path: with_stream(upper, stream),
                    access,
                    disposition,
                    options,
                    track,
                };
            }
            // Read-only use of a lower file: never with delete rights, never deleted on close.
            let mut access = access & !DELETE_ACCESS;
            if access & MAXIMUM_ALLOWED != 0 {
                access = (access & !MAXIMUM_ALLOWED) | GENERIC_READ | SYNCHRONIZE;
            }
            let track = Tracked {
                rel,
                via,
                form,
                lower: true,
                delete_on_close,
                dir: false,
            };
            Plan::Open {
                path: with_stream(lower, stream),
                access,
                disposition: FILE_OPEN,
                options: options & !FILE_DELETE_ON_CLOSE,
                track,
            }
        }
        Resolved::WhitedOut | Resolved::Missing => {
            if !creates {
                return Plan::Fail(STATUS_OBJECT_NAME_NOT_FOUND);
            }
            let path = with_stream(upper_for_write(&base, &cfg.upper), stream);
            Plan::Open {
                path,
                access,
                disposition,
                options,
                track: upper_track(&rel, options & FILE_DIRECTORY_FILE != 0),
            }
        }
    }
}

pub(crate) fn copy_up(
    lower: &Path,
    upper: &Path,
    copy: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    static NEXT_COPY: AtomicU64 = AtomicU64::new(0);
    let dir = upper.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let temp = loop {
        let id = NEXT_COPY.fetch_add(1, Ordering::Relaxed);
        let temp = dir.join(format!(".agvfs-copy-{}-{id}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(_) => break temp,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let outcome = copy(lower, &temp).and_then(|()| {
        let from: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<u16> = upper.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: both paths are nul-terminated. Flags 0 never replace another writer's copy.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS) if upper.is_file() => Ok(false),
            _ => Err(error),
        }
    });
    if matches!(outcome, Ok(true)) {
        return Ok(());
    }
    // CopyFile preserves the source's read-only attribute. Only the staging file is changed here.
    if let Ok(metadata) = std::fs::metadata(&temp) {
        let mut permissions = metadata.permissions();
        if permissions.readonly() {
            #[allow(clippy::permissions_set_readonly_false)] // Windows file attribute.
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(&temp, permissions);
        }
    }
    let cleanup = std::fs::remove_file(temp);
    outcome.and(cleanup)
}

static OPENED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// With `verbose=true`, log each file the game opens through the mount, once.
fn note_open(t: &Tracked, path: &Path, cfg: &RuntimeConfig) {
    if !cfg.verbose || t.dir {
        return;
    }
    let first = lock_recover(OPENED.get_or_init(|| Mutex::new(HashSet::new())))
        .insert(agora_game_api::fold_path_case(&t.rel));
    if first {
        guarded(|| log(format!("opened {} -> {}", t.rel, path.display())));
    }
}

fn track(handle: HANDLE, t: Tracked) {
    lock_recover(handles()).insert(handle as usize, t);
}

fn record_whiteout(t: &Tracked, c: &RuntimeConfig) -> Result<bool, NTSTATUS> {
    let result = if t.lower {
        add_whiteout(&t.rel, &c.upper)
    } else {
        whiteout_lower(&t.rel, c)
    };
    result.map_err(|error| {
        log(format!("whiteout {} failed: {error}", t.rel));
        STATUS_ACCESS_DENIED
    })
}

fn stage_delete_on_close(t: &Tracked, options: u32, c: &RuntimeConfig) -> Result<bool, NTSTATUS> {
    if options & FILE_DELETE_ON_CLOSE != 0 {
        guarded(|| record_whiteout(t, c)).unwrap_or(Err(STATUS_ACCESS_DENIED))
    } else {
        Ok(false)
    }
}

fn undo_whiteout(created: bool, t: &Tracked, c: &RuntimeConfig) {
    if created {
        guarded(|| clear_whiteout(&t.rel, &c.upper));
    }
}

// ---------------------------------------------------------------- Hook Implementations

unsafe extern "system" fn nt_create_file(
    handle: *mut HANDLE,
    access: u32,
    oa: *mut ObjectAttributes,
    iosb: *mut c_void,
    alloc: *mut i64,
    attrs: u32,
    share: u32,
    disposition: u32,
    options: u32,
    ea: *mut c_void,
    ea_len: u32,
) -> NTSTATUS {
    catch_hook_panic("NtCreateFile", || {
        let original = |h, a, o, d, op| {
            hooks()
                .create
                .call(h, a, o, iosb, alloc, attrs, share, d, op, ea, ea_len)
        };
        let c = cfg();
        // FILE_OPEN_BY_FILE_ID: the "name" is a binary file id, usually relative to a handle on
        // the whole volume, so it cannot be resolved against the layers. A write or delete by id
        // could reach a lower file, so it is refused wherever it points (the §26.5 rule: degrade
        // by refusing, never by passing a write through); a read by id passes through unchanged.
        if options & FILE_OPEN_BY_FILE_ID != 0 {
            if (access & WRITE_RIGHTS != 0) || (access & DELETE_ACCESS != 0) {
                guarded(|| log("FILE_OPEN_BY_FILE_ID with write or delete rights refused"));
                return STATUS_ACCESS_DENIED;
            }
            return original(handle, access, oa, disposition, options);
        }

        let plan = guarded(|| match rel_of_attrs(oa, c) {
            Ok(Some(loc)) => plan_open(loc, access, disposition, options, c),
            Ok(None) => Plan::Passthrough,
            Err(Unresolved) if (access & (WRITE_RIGHTS | DELETE_ACCESS)) == 0 => Plan::Passthrough,
            Err(Unresolved) => {
                // The name is relative to a handle whose path could not be read (for example a
                // path longer than NT can name). A read may pass; a write must not.
                Plan::Fail(STATUS_ACCESS_DENIED)
            }
        });
        if let Some(Plan::Fail(status)) = &plan {
            let name = guarded(|| unicode((*oa).object_name)).flatten();
            guarded(|| log(format!("NtCreateFile {name:?} refused {status:#x}")));
        }
        match plan {
            None | Some(Plan::Passthrough) => original(handle, access, oa, disposition, options),
            Some(Plan::Fail(status)) => status,
            Some(Plan::Open {
                path,
                access,
                disposition,
                options,
                track: t,
            }) => {
                let marker = match stage_delete_on_close(&t, options, c) {
                    Ok(created) => created,
                    Err(status) => return status,
                };
                let r = redirect(oa, &path);
                let status = original(
                    handle,
                    access,
                    &*r.attrs as *const _ as *mut _,
                    disposition,
                    options,
                );
                if status < 0 {
                    undo_whiteout(marker, &t, c);
                    guarded(|| {
                        log(format!(
                            "NtCreateFile {} -> {} failed {status:#x}",
                            t.rel,
                            path.display()
                        ))
                    });
                }
                if status >= 0 {
                    if !t.lower
                        && options & FILE_DELETE_ON_CLOSE == 0
                        && status == STATUS_SUCCESS
                        && !iosb.is_null()
                        && (*iosb.cast::<IO_STATUS_BLOCK>()).Information == FILE_CREATED
                    {
                        guarded(|| {
                            if let Some((base, None)) = split_stream(&t.rel) {
                                clear_whiteout(&base, &c.upper);
                            }
                        });
                    }
                    note_open(&t, &path, c);
                    track(*handle, t);
                }
                status
            }
        }
    })
}

unsafe extern "system" fn nt_open_file(
    handle: *mut HANDLE,
    access: u32,
    oa: *mut ObjectAttributes,
    iosb: *mut c_void,
    share: u32,
    options: u32,
) -> NTSTATUS {
    catch_hook_panic("NtOpenFile", || {
        let c = cfg();
        // FILE_OPEN_BY_FILE_ID: see the NtCreateFile hook.
        if options & FILE_OPEN_BY_FILE_ID != 0 {
            if (access & WRITE_RIGHTS != 0) || (access & DELETE_ACCESS != 0) {
                guarded(|| log("FILE_OPEN_BY_FILE_ID with write or delete rights refused"));
                return STATUS_ACCESS_DENIED;
            }
            return hooks().open.call(handle, access, oa, iosb, share, options);
        }

        let plan = guarded(|| match rel_of_attrs(oa, c) {
            Ok(Some(loc)) => plan_open(loc, access, FILE_OPEN, options, c),
            Ok(None) => Plan::Passthrough,
            Err(Unresolved) if (access & (WRITE_RIGHTS | DELETE_ACCESS)) == 0 => Plan::Passthrough,
            Err(Unresolved) => Plan::Fail(STATUS_ACCESS_DENIED),
        });
        if let Some(Plan::Fail(status)) = &plan {
            let name = guarded(|| unicode((*oa).object_name)).flatten();
            guarded(|| log(format!("NtOpenFile {name:?} refused {status:#x}")));
        }
        match plan {
            None | Some(Plan::Passthrough) => {
                hooks().open.call(handle, access, oa, iosb, share, options)
            }
            Some(Plan::Fail(status)) => status,
            Some(Plan::Open {
                path,
                access,
                options,
                track: t,
                ..
            }) => {
                let marker = match stage_delete_on_close(&t, options, c) {
                    Ok(created) => created,
                    Err(status) => return status,
                };
                let r = redirect(oa, &path);
                let status = hooks().open.call(
                    handle,
                    access,
                    &*r.attrs as *const _ as *mut _,
                    iosb,
                    share,
                    options,
                );
                if status < 0 {
                    undo_whiteout(marker, &t, c);
                    guarded(|| {
                        log(format!(
                            "NtOpenFile {} -> {} failed {status:#x}",
                            t.rel,
                            path.display()
                        ))
                    });
                }
                if status >= 0 {
                    note_open(&t, &path, c);
                    track(*handle, t);
                }
                status
            }
        }
    })
}

unsafe extern "system" fn nt_set_information_file(
    handle: HANDLE,
    iosb: *mut c_void,
    info: *mut c_void,
    len: u32,
    class: u32,
) -> NTSTATUS {
    catch_hook_panic("NtSetInformationFile", || {
        if is_inside() {
            return hooks().set_info.call(handle, iosb, info, len, class);
        }
        let tracked = tracked_of(handle);
        let c = cfg();
        match class {
            FILE_LINK_INFORMATION | FILE_LINK_INFORMATION_EX
                if tracked.as_ref().is_some_and(|t| t.lower) =>
            {
                STATUS_ACCESS_DENIED
            }
            FILE_DISPOSITION_INFORMATION | FILE_DISPOSITION_INFORMATION_EX => {
                let Some(t) = tracked else {
                    return hooks().set_info.call(handle, iosb, info, len, class);
                };
                let required = if class == FILE_DISPOSITION_INFORMATION {
                    1
                } else {
                    4
                };
                if info.is_null() || len < required {
                    return STATUS_INFO_LENGTH_MISMATCH;
                }
                let delete = if class == FILE_DISPOSITION_INFORMATION {
                    *(info as *const u8) != 0
                } else {
                    *(info as *const u32) & FILE_DISPOSITION_DELETE != 0
                };
                if !delete {
                    return hooks().set_info.call(handle, iosb, info, len, class);
                }
                let marker = match guarded(|| record_whiteout(&t, c)) {
                    Some(Ok(created)) => created,
                    Some(Err(status)) => return status,
                    None => return STATUS_ACCESS_DENIED,
                };
                if t.lower {
                    guarded(|| log(format!("whiteout {} (delete of a lower file)", t.rel)));
                    set_iosb(iosb, STATUS_SUCCESS, 0);
                    return STATUS_SUCCESS;
                }
                let status = hooks().set_info.call(handle, iosb, info, len, class);
                if status < 0 {
                    undo_whiteout(marker, &t, c);
                }
                status
            }
            FILE_RENAME_INFORMATION | FILE_RENAME_INFORMATION_EX => {
                // The layout is FILE_RENAME_INFO's: flags/ReplaceIfExists first, then RootDirectory,
                // FileNameLength and FileName. Its offsets differ by bitness (x64: 8, 16, 20; i686: 4, 8, 12).
                let base = info as *const u8;
                let root_at = std::mem::offset_of!(FILE_RENAME_INFO, RootDirectory);
                let length_at = std::mem::offset_of!(FILE_RENAME_INFO, FileNameLength);
                let name_at = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
                if base.is_null() || (len as usize) < name_at {
                    return STATUS_INFO_LENGTH_MISMATCH;
                }
                let name_len = (base.add(length_at) as *const u32).read_unaligned() as usize;
                if name_len == 0 || !name_len.is_multiple_of(2) || name_len > len as usize - name_at
                {
                    return STATUS_INFO_LENGTH_MISMATCH;
                }
                let replace = if class == FILE_RENAME_INFORMATION {
                    *base != 0
                } else {
                    (base as *const u32).read_unaligned() & FILE_RENAME_REPLACE_IF_EXISTS != 0
                };
                let root = (base.add(root_at) as *const HANDLE).read_unaligned();
                let name_bytes = std::slice::from_raw_parts(base.add(name_at), name_len);
                let name = String::from_utf16_lossy(
                    &name_bytes
                        .chunks_exact(2)
                        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
                        .collect::<Vec<_>>(),
                );
                let target = guarded(|| {
                    if root.is_null() {
                        Ok(locate(&name, c))
                    } else {
                        locate_relative(root, &name, c)
                    }
                });
                let Some(Ok(target)) = target else {
                    return STATUS_ACCESS_DENIED;
                };
                let Some(Located {
                    rel: target_rel,
                    via: target_via,
                    form: target_form,
                }) = target
                else {
                    if tracked.as_ref().is_some_and(|t| t.lower) {
                        // Moving a lower file out of the mount would take it from its layer.
                        return STATUS_ACCESS_DENIED;
                    }
                    return hooks().set_info.call(handle, iosb, info, len, class);
                };
                let Some(t) = tracked else {
                    // A move into the view from an untracked source must not reach the mount.
                    return STATUS_ACCESS_DENIED;
                };
                let Some(target_rel) = normalize_rel(&target_rel) else {
                    // A target with `..`, a stream or a device name would land outside the view.
                    return STATUS_ACCESS_DENIED;
                };
                let outcome = guarded(|| -> Result<Option<PathBuf>, NTSTATUS> {
                    let exists = !matches!(
                        resolve(&target_rel, c),
                        Resolved::Missing | Resolved::WhitedOut
                    );
                    if exists && !replace {
                        return Err(STATUS_OBJECT_NAME_COLLISION);
                    }
                    let target = upper_for_write(&target_rel, &c.upper);
                    if t.lower {
                        let source =
                            in_any_lower(&t.rel, &c.lowers).ok_or(STATUS_OBJECT_NAME_NOT_FOUND)?;
                        let marker = record_whiteout(&t, c)?;
                        if std::fs::copy(&source, &target).is_err() {
                            if marker {
                                clear_whiteout(&t.rel, &c.upper);
                            }
                            return Err(STATUS_ACCESS_DENIED);
                        }
                        clear_whiteout(&target_rel, &c.upper);
                        log(format!(
                            "rename {} -> {} (copied from a lower layer)",
                            t.rel, target_rel
                        ));
                        Ok(None)
                    } else {
                        Ok(Some(target))
                    }
                });
                match outcome {
                    None => hooks().set_info.call(handle, iosb, info, len, class),
                    Some(Err(status)) => status,
                    Some(Ok(None)) => STATUS_SUCCESS,
                    Some(Ok(Some(target))) => {
                        let marker = match guarded(|| record_whiteout(&t, c)) {
                            Some(Ok(created)) => created,
                            Some(Err(status)) => return status,
                            None => return STATUS_ACCESS_DENIED,
                        };
                        // Upper-to-upper: the real rename, pointed at the upper path.
                        let wide: Vec<u16> = "\\??\\"
                            .encode_utf16()
                            .chain(target.as_os_str().encode_wide())
                            .collect();
                        // The FILE_RENAME_INFO layout differs by bitness: the root handle is at 8 on
                        // x64 and 4 on i686, and the name is after its length.
                        let new_len = name_at + wide.len() * 2;
                        let mut buf = vec![0u64; new_len.div_ceil(8)];
                        let p = buf.as_mut_ptr() as *mut u8;
                        // The header the caller gave (the replace flag), then our own fields.
                        std::ptr::copy_nonoverlapping(base, p, root_at);
                        *(p.add(root_at) as *mut HANDLE) = std::ptr::null_mut();
                        *(p.add(length_at) as *mut u32) = (wide.len() * 2) as u32;
                        std::ptr::copy_nonoverlapping(
                            wide.as_ptr(),
                            p.add(name_at) as *mut u16,
                            wide.len(),
                        );
                        let status = hooks().set_info.call(
                            handle,
                            iosb,
                            p as *mut c_void,
                            new_len as u32,
                            class,
                        );
                        if status >= 0 {
                            guarded(|| clear_whiteout(&target_rel, &c.upper));
                            if let Some(entry) = lock_recover(handles()).get_mut(&(handle as usize))
                            {
                                entry.rel = target_rel;
                                entry.via = target_via;
                                entry.form = target_form;
                            }
                        } else {
                            undo_whiteout(marker, &t, c);
                        }
                        status
                    }
                }
            }
            _ => hooks().set_info.call(handle, iosb, info, len, class),
        }
    })
}

unsafe extern "system" fn nt_delete_file(oa: *mut ObjectAttributes) -> NTSTATUS {
    catch_hook_panic("NtDeleteFile", || {
        let c = cfg();
        match guarded(|| {
            let located = rel_of_attrs(oa, c).map_err(|_| STATUS_ACCESS_DENIED)?;
            let Some(located) = located else {
                return Ok(None);
            };
            let Some(rel) = normalize_rel(&located.rel).filter(|rel| !rel.is_empty()) else {
                return Err(STATUS_ACCESS_DENIED);
            };
            match resolve(&rel, c) {
                Resolved::WhitedOut | Resolved::Missing => Err(STATUS_OBJECT_NAME_NOT_FOUND),
                Resolved::Lower(path) => {
                    // The lower file is never submitted to the kernel for deletion.
                    if path.is_dir() {
                        return Err(STATUS_ACCESS_DENIED);
                    }
                    add_whiteout(&rel, &c.upper).map_err(|_| STATUS_ACCESS_DENIED)?;
                    Ok(Some(STATUS_SUCCESS))
                }
                Resolved::Upper(path) => {
                    let marker = whiteout_lower(&rel, c).map_err(|_| STATUS_ACCESS_DENIED)?;
                    let redirected = redirect(oa, &path);
                    let status = hooks()
                        .delete
                        .call(&*redirected.attrs as *const _ as *mut _);
                    if status < 0 && marker {
                        clear_whiteout(&rel, &c.upper);
                    }
                    Ok(Some(status))
                }
            }
        }) {
            None | Some(Ok(None)) => hooks().delete.call(oa),
            Some(Ok(Some(status)) | Err(status)) => status,
        }
    })
}

unsafe fn query_attributes(oa: *mut ObjectAttributes, out: *mut c_void, full: bool) -> NTSTATUS {
    let call = |o| {
        if full {
            hooks().query_full_attr.call(o, out)
        } else {
            hooks().query_attr.call(o, out)
        }
    };
    let c = cfg();
    let resolved = guarded(|| {
        rel_of_attrs(oa, c)
            .ok()
            .flatten()
            .map(|loc| (loc.rel.is_empty(), resolve(&loc.rel, c)))
    });
    match resolved {
        Some(Some((_, Resolved::Upper(p)))) | Some(Some((_, Resolved::Lower(p)))) => {
            let r = redirect(oa, &p);
            call(&*r.attrs as *const _ as *mut _)
        }
        Some(Some((_, Resolved::WhitedOut))) => STATUS_OBJECT_NAME_NOT_FOUND,
        Some(Some((true, Resolved::Missing))) => {
            // The folder itself, under the mount or an alias: the mount folder is the real one.
            let r = redirect(oa, Path::new(&c.mount_original));
            call(&*r.attrs as *const _ as *mut _)
        }
        Some(Some((false, Resolved::Missing))) => STATUS_OBJECT_NAME_NOT_FOUND,
        _ => call(oa),
    }
}

unsafe extern "system" fn nt_query_attributes_file(
    oa: *mut ObjectAttributes,
    out: *mut c_void,
) -> NTSTATUS {
    catch_hook_panic("NtQueryAttributesFile", || query_attributes(oa, out, false))
}

unsafe extern "system" fn nt_query_full_attributes_file(
    oa: *mut ObjectAttributes,
    out: *mut c_void,
) -> NTSTATUS {
    catch_hook_panic("NtQueryFullAttributesFile", || {
        query_attributes(oa, out, true)
    })
}

unsafe extern "system" fn nt_query_information_by_name(
    oa: *mut ObjectAttributes,
    iosb: *mut c_void,
    out: *mut c_void,
    len: u32,
    class: u32,
) -> NTSTATUS {
    catch_hook_panic("NtQueryInformationByName", || {
        let call = |o| hooks().query_by_name.call(o, iosb, out, len, class);
        let c = cfg();
        let resolved = guarded(|| {
            rel_of_attrs(oa, c)
                .ok()
                .flatten()
                .map(|loc| (loc.rel.is_empty(), resolve(&loc.rel, c)))
        });
        match resolved {
            Some(Some((_, Resolved::Upper(p)))) | Some(Some((_, Resolved::Lower(p)))) => {
                let r = redirect(oa, &p);
                call(&*r.attrs as *const _ as *mut _)
            }
            Some(Some((_, Resolved::WhitedOut))) | Some(Some((false, Resolved::Missing))) => {
                STATUS_OBJECT_NAME_NOT_FOUND
            }
            Some(Some((true, Resolved::Missing))) => {
                // The folder itself, under the mount or an alias: the mount folder is the real one.
                let r = redirect(oa, Path::new(&c.mount_original));
                call(&*r.attrs as *const _ as *mut _)
            }
            _ => call(oa),
        }
    })
}

unsafe extern "system" fn nt_close(handle: HANDLE) -> NTSTATUS {
    catch_hook_panic("NtClose", || {
        // Our internal file work never adds handles to these tables.
        if is_inside() {
            return hooks().close.call(handle);
        }
        let removed = lock_recover(handles()).remove(&(handle as usize));
        lock_recover(listings()).remove(&(handle as usize));
        lock_recover(roots()).remove(&(handle as usize));
        // A lower handle never carries native delete-on-close. Its logical delete is the marker.
        let marker = removed
            .filter(|t| t.lower && t.delete_on_close)
            .map(|t| guarded(|| record_whiteout(&t, cfg())).unwrap_or(Err(STATUS_ACCESS_DENIED)));
        let status = hooks().close.call(handle);
        marker.and_then(Result::err).unwrap_or(status)
    })
}

unsafe extern "system" fn create_process_internal_w(
    token: HANDLE,
    app: *const u16,
    cmd: *mut u16,
    pa: *const c_void,
    ta: *const c_void,
    inherit: BOOL,
    flags: u32,
    env: *const c_void,
    cwd: *const u16,
    si: *const c_void,
    pi: *mut PROCESS_INFORMATION,
    new_token: *mut HANDLE,
) -> BOOL {
    let c = cfg();
    // The names under the view are started from where they really are: the kernel opens the image
    // itself, outside these hooks (brief decision 6). Our own work here is not redirected.
    let translated = match guarded(|| translate_start(app, cmd, cwd, c)) {
        Some(Ok(t)) => t,
        Some(Err(error)) => {
            SetLastError(error);
            return 0;
        }
        None => Translation::default(),
    };
    let app_buf = translated.app.as_ref().map(|s| wide_nul(s));
    let mut cmd_buf = translated.cmd.as_ref().map(|s| wide_nul(s));
    let cwd_buf = translated.cwd.as_ref().map(|s| wide_nul(s));
    let app_ptr = app_buf.as_ref().map_or(app, |b| b.as_ptr());
    let cmd_ptr = cmd_buf.as_mut().map_or(cmd, |b| b.as_mut_ptr());
    let cwd_ptr = cwd_buf.as_ref().map_or(cwd, |b| b.as_ptr());

    let ok = hooks().create_process.call(
        token,
        app_ptr,
        cmd_ptr,
        pa,
        ta,
        inherit,
        flags | CREATE_SUSPENDED,
        env,
        cwd_ptr,
        si,
        pi,
        new_token,
    );
    if ok != 0 {
        // Our own file work (the short path name, the log) must not be redirected.
        let was_inside = is_inside();
        crate::util::set_inside(true);
        let injected =
            crate::child::inject((*pi).hProcess, (*pi).dwProcessId, c).and_then(|method| {
                if flags & CREATE_SUSPENDED == 0 && ResumeThread((*pi).hThread) == u32::MAX {
                    return Err(format!(
                        "could not resume the protected child (error {})",
                        windows_sys::Win32::Foundation::GetLastError()
                    ));
                }
                Ok(method)
            });
        crate::util::set_inside(was_inside);
        match injected {
            Ok(method) => {
                log(format!(
                    "injected child {} by {} and confirmed its hooks",
                    (*pi).dwProcessId,
                    method.describe(),
                ));
            }
            Err(e) => {
                // A child that is not under the VFS must not run: it could write to the layers.
                let exe = agora_vfs_inject::image_path((*pi).hProcess)
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| format!("child {}", (*pi).dwProcessId));
                log(format!(
                    "ending the process {exe}: injection into child {} failed, so it is ended: {e}",
                    (*pi).dwProcessId,
                ));
                TerminateProcess((*pi).hProcess, crate::EXIT_UNPROTECTED);
                CloseHandle((*pi).hThread);
                CloseHandle((*pi).hProcess);
                SetLastError(ERROR_ACCESS_DENIED);
                return 0;
            }
        }
    }
    ok
}

/// What a process start names, where it really is, for each argument that lies under the view.
/// `None` leaves an argument as it was.
#[derive(Default)]
struct Translation {
    app: Option<String>,
    cmd: Option<String>,
    cwd: Option<String>,
}

unsafe fn translate_start(
    app: *const u16,
    cmd: *const u16,
    cwd: *const u16,
    c: &RuntimeConfig,
) -> Result<Translation, u32> {
    let app = if app.is_null() {
        None
    } else {
        translate_name(&wide_read(app), c, ERROR_FILE_NOT_FOUND)?
    };
    let cwd = if cwd.is_null() {
        None
    } else {
        translate_directory(&wide_read(cwd), c)?
    };
    let cmd = if cmd.is_null() {
        None
    } else {
        translate_command_line(&wide_read(cmd), c)?
    };
    Ok(Translation { app, cmd, cwd })
}

/// The real path of a name under the view, `None` when it is not under the view.
fn translate_name(name: &str, c: &RuntimeConfig, missing: u32) -> Result<Option<String>, u32> {
    let Some(full) = full_win32_path(name) else {
        return Ok(None);
    };
    let Some(located) = locate(&full, c) else {
        return Ok(None);
    };
    match start_path(&located, c) {
        Start::Real(path) => Ok(Some(path.display().to_string())),
        Start::NotInView => Err(missing),
    }
}

/// The real path of a current directory under the view. The mount holds the view's own copy of the
/// folder whenever it has one, so the child's relative names resolve through the view. Only when the
/// mount has no such folder (it exists in the upper, or in another lower) is the folder that wins
/// used, and then the child's relative paths are not virtual; that is logged.
fn translate_directory(name: &str, c: &RuntimeConfig) -> Result<Option<String>, u32> {
    let Some(full) = full_win32_path(name) else {
        return Ok(None);
    };
    let Some(located) = locate(&full, c) else {
        return Ok(None);
    };
    let winning = match start_path(&located, c) {
        Start::Real(path) => path,
        Start::NotInView => return Err(ERROR_PATH_NOT_FOUND),
    };
    if located.rel.is_empty() {
        return Ok(Some(winning.display().to_string()));
    }
    let in_mount = Path::new(&c.mount_original).join(&located.rel);
    if in_mount.is_dir() {
        return Ok(Some(in_mount.display().to_string()));
    }
    log(format!(
        "the child's current directory {} is not a folder of the mount, so its relative paths are not virtual",
        located.rel
    ));
    Ok(Some(winning.display().to_string()))
}

/// The command line with its first token translated. The translated token is quoted, so a real
/// path with a space in it stays one token.
fn translate_command_line(cmd: &str, c: &RuntimeConfig) -> Result<Option<String>, u32> {
    let lead = cmd.len() - cmd.trim_start().len();
    let rest = &cmd[lead..];
    let (token, end) = if let Some(quoted) = rest.strip_prefix('"') {
        match quoted.find('"') {
            Some(close) => (&quoted[..close], lead + close + 2),
            None => (quoted, cmd.len()),
        }
    } else {
        let end = rest.find([' ', '\t']).unwrap_or(rest.len());
        (&rest[..end], lead + end)
    };
    // Only an absolute first token is translated, and never at the cost of the start: Windows
    // searches for a relative one, tries an unquoted one at each space, and when the application name
    // is given the token is only the child's argv[0]. What is not resolved here is left for Windows.
    if !is_absolute_win32(token) {
        return Ok(None);
    }
    match translate_name(token, c, ERROR_FILE_NOT_FOUND) {
        Ok(Some(real)) => Ok(Some(format!("{}\"{real}\"{}", &cmd[..lead], &cmd[end..]))),
        Ok(None) | Err(_) => Ok(None),
    }
}

/// A drive-absolute (`X:\`, `X:/`) or UNC or device (`\\…`) Win32 path.
fn is_absolute_win32(name: &str) -> bool {
    let b = name.as_bytes();
    name.starts_with(r"\\")
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/'))
}

/// The path Windows itself uses for a Win32 name before it opens anything: repeated separators
/// collapsed (SKSE's loader starts `game\\SkyrimSE.exe`), `/` made `\`, `.` and `..` resolved, and a
/// relative name completed from the current directory. A `\\?\` name is taken verbatim, as Windows
/// takes it. Lexical only: nothing is opened.
fn full_win32_path(name: &str) -> Option<String> {
    if let Some(verbatim) = name.strip_prefix(r"\\?\") {
        return Some(verbatim.to_string());
    }
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let mut buf = vec![0u16; 1024];
    loop {
        // SAFETY: `wide` is NUL-terminated and `buf` is writable for the length passed.
        let n = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetFullPathNameW(
                wide.as_ptr(),
                buf.len() as u32,
                buf.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        } as usize;
        if n == 0 {
            return None;
        }
        if n < buf.len() {
            return Some(String::from_utf16_lossy(&buf[..n]));
        }
        buf.resize(n + 1, 0);
    }
}

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// A NUL-terminated wide string read from a Win32 argument.
unsafe fn wide_read(p: *const u16) -> String {
    let mut len = 0usize;
    while *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

unsafe extern "system" fn nt_query_directory_file(
    handle: HANDLE,
    event: HANDLE,
    apc: *mut c_void,
    apc_ctx: *mut c_void,
    iosb: *mut c_void,
    out: *mut c_void,
    length: u32,
    class: u32,
    single: u8,
    pattern: *mut UnicodeString,
    restart: u8,
) -> NTSTATUS {
    catch_hook_panic("NtQueryDirectoryFile", || {
        let c = cfg();
        match query_directory(
            handle,
            iosb,
            out,
            length,
            class,
            single != 0,
            pattern,
            restart != 0,
            c,
        ) {
            Some(status) => status,
            None => hooks().query_dir.call(
                handle, event, apc, apc_ctx, iosb, out, length, class, single, pattern, restart,
            ),
        }
    })
}

unsafe extern "system" fn nt_query_directory_file_ex(
    handle: HANDLE,
    event: HANDLE,
    apc: *mut c_void,
    apc_ctx: *mut c_void,
    iosb: *mut c_void,
    out: *mut c_void,
    length: u32,
    class: u32,
    flags: u32,
    pattern: *mut UnicodeString,
) -> NTSTATUS {
    catch_hook_panic("NtQueryDirectoryFileEx", || {
        let single = flags & SL_RETURN_SINGLE_ENTRY != 0;
        let restart = flags & SL_RESTART_SCAN != 0;
        let c = cfg();
        match query_directory(
            handle, iosb, out, length, class, single, pattern, restart, c,
        ) {
            Some(status) => status,
            None => hooks().query_dir_ex.call(
                handle, event, apc, apc_ctx, iosb, out, length, class, flags, pattern,
            ),
        }
    })
}

/// The tracked record of a handle, if the DLL opened it.
fn tracked_of(handle: HANDLE) -> Option<Tracked> {
    lock_recover(handles()).get(&(handle as usize)).cloned()
}

/// Write an IO_STATUS_BLOCK: the status, then the information.
unsafe fn set_iosb(iosb: *mut c_void, status: NTSTATUS, information: usize) {
    if !iosb.is_null() {
        std::ptr::write_unaligned(iosb as *mut usize, status as u32 as usize);
        std::ptr::write_unaligned((iosb as *mut usize).add(1), information);
    }
}

/// The name of a tracked handle, as FileNameInformation reports it (volume-relative), in UTF-16:
/// the folder as the caller spelled it, then the rel as opened.
fn view_name_utf16(t: &Tracked, c: &RuntimeConfig) -> Option<Vec<u16>> {
    opened_view_path(t.via, &t.form, &t.rel, c).map(|p| p.encode_utf16().collect())
}

/// The name of a tracked handle as the normalized classes report it (volume-relative), in UTF-16:
/// Windows names every component in its long form there, whichever spelling the caller opened.
fn normalized_name_utf16(t: &Tracked, c: &RuntimeConfig) -> Option<Vec<u16>> {
    normalized_view_path(t.via, &t.rel, t.lower, c).map(|p| p.encode_utf16().collect())
}

/// Write a `FileAllInformation` answer: the kernel's fixed part (the first [`FILE_ALL_NAME_AT`] less
/// four bytes of `fixed`) and the count and name of the view. Anything past the name stays the
/// caller's own, which is what the real file leaves there.
unsafe fn fill_all_information(
    out: *mut u8,
    len: u32,
    name: &[u16],
    iosb: *mut c_void,
    fixed: &[u8],
) -> NTSTATUS {
    std::ptr::copy_nonoverlapping(fixed.as_ptr(), out, FILE_ALL_NAME_AT - 4);
    let (status, information) = fill_name_block(out, len, FILE_ALL_NAME_AT, FILE_ALL_MIN_LEN, name);
    set_iosb(iosb, status, information);
    status
}

/// The reverse name of a handle with its device, as ObjectNameInformation reports it, and the byte
/// length of the device part.
fn object_name_utf16(t: &Tracked, c: &RuntimeConfig) -> Option<(Vec<u16>, usize)> {
    let name: Vec<u16> = device_path(t.via, &t.form, &t.rel, c)?
        .encode_utf16()
        .collect();
    let device = c.prefix(t.via).device.as_ref()?;
    Some((name, device.encode_utf16().count() * 2))
}

/// NtQueryInformationFile for a tracked handle: its name reports the folder it was opened through
/// (FileNameInformation, FileNormalizedNameInformation and the name part of FileAllInformation).
/// Windows names those three differently: FileNormalizedNameInformation, and so
/// `GetFinalPathNameByHandle`'s normalized flags, gives every component in its long form, while
/// FileNameInformation (and the name inside FileAllInformation) keeps the spelling it was opened
/// with. A handle opened through an 8.3 name — a runner's `TEMP` is one — must not answer that one
/// spelling where the real file answers the other. Untracked handles and other classes pass through
/// unchanged.
unsafe extern "system" fn nt_query_information_file(
    handle: HANDLE,
    iosb: *mut c_void,
    info: *mut c_void,
    len: u32,
    class: u32,
) -> NTSTATUS {
    catch_hook_panic("NtQueryInformationFile", || {
        let original = || hooks().query_info.call(handle, iosb, info, len, class);
        if is_inside()
            || info.is_null()
            || !matches!(
                class,
                FILE_NAME_INFORMATION | FILE_NORMALIZED_NAME_INFORMATION | FILE_ALL_INFORMATION
            )
        {
            return original();
        }
        let Some(t) = tracked_of(handle) else {
            return original();
        };
        let c = cfg();
        let name = if class == FILE_NORMALIZED_NAME_INFORMATION {
            guarded(|| normalized_name_utf16(&t, c)).flatten()
        } else {
            guarded(|| view_name_utf16(&t, c)).flatten()
        };
        let Some(name) = name else {
            return original();
        };
        if class == FILE_ALL_INFORMATION {
            if (len as usize) < FILE_ALL_MIN_LEN {
                set_iosb(iosb, STATUS_INFO_LENGTH_MISMATCH, 0);
                return STATUS_INFO_LENGTH_MISMATCH;
            }
            // The fixed part (times, sizes, attributes) is the real file's, so the kernel fills it —
            // into a buffer of ours, because its own answer names the layer's path: that name can be
            // longer than the view's, and its leftovers would put the layer's path in the caller's
            // buffer.
            let mut fixed = [0u8; FILE_ALL_MIN_LEN];
            let status = hooks().query_info.call(
                handle,
                iosb,
                fixed.as_mut_ptr() as *mut c_void,
                fixed.len() as u32,
                class,
            );
            if status < 0 && status != STATUS_BUFFER_OVERFLOW {
                return status;
            }
            return fill_all_information(info as *mut u8, len, &name, iosb, &fixed);
        }
        let (status, information) =
            fill_name_block(info as *mut u8, len, 4, FILE_NAME_MIN_LEN, &name);
        set_iosb(iosb, status, information);
        status
    })
}

/// NtQueryObject for a tracked handle: ObjectNameInformation reports the device and the folder it
/// was opened through. Other classes and untracked handles pass through unchanged.
unsafe extern "system" fn nt_query_object(
    handle: HANDLE,
    class: u32,
    info: *mut c_void,
    len: u32,
    ret: *mut u32,
) -> NTSTATUS {
    catch_hook_panic("NtQueryObject", || {
        let original = || hooks().query_object.call(handle, class, info, len, ret);
        if is_inside() || info.is_null() || class != OBJECT_NAME_INFORMATION {
            return original();
        }
        let Some(t) = tracked_of(handle) else {
            return original();
        };
        let c = cfg();
        let Some((name, device_bytes)) = guarded(|| object_name_utf16(&t, c)).flatten() else {
            return original();
        };
        fill_object_name(info as *mut u8, len, &name, device_bytes, ret)
    })
}

unsafe fn proc_addr<T>(module: &str, name: &str) -> T {
    let m: Vec<u16> = module.encode_utf16().chain(Some(0)).collect();
    let n = std::ffi::CString::new(name).unwrap();
    let f = GetProcAddress(GetModuleHandleW(m.as_ptr()), n.as_ptr() as *const u8).expect(name);
    std::mem::transmute_copy(&f)
}

pub unsafe fn install_hooks() -> Result<(), retour::Error> {
    let mut installed: Vec<&'static dyn HookEnable> = Vec::new();

    let create = GenericDetour::new(
        proc_addr::<NtCreateFileFn>("ntdll.dll", "NtCreateFile"),
        nt_create_file,
    )?;
    let open = GenericDetour::new(
        proc_addr::<NtOpenFileFn>("ntdll.dll", "NtOpenFile"),
        nt_open_file,
    )?;
    let set_info = GenericDetour::new(
        proc_addr::<NtSetInformationFileFn>("ntdll.dll", "NtSetInformationFile"),
        nt_set_information_file,
    )?;
    let query_attr = GenericDetour::new(
        proc_addr::<NtQueryAttributesFileFn>("ntdll.dll", "NtQueryAttributesFile"),
        nt_query_attributes_file,
    )?;
    let query_full_attr = GenericDetour::new(
        proc_addr::<NtQueryAttributesFileFn>("ntdll.dll", "NtQueryFullAttributesFile"),
        nt_query_full_attributes_file,
    )?;
    let close = GenericDetour::new(proc_addr::<NtCloseFn>("ntdll.dll", "NtClose"), nt_close)?;
    let delete = GenericDetour::new(
        proc_addr::<NtDeleteFileFn>("ntdll.dll", "NtDeleteFile"),
        nt_delete_file,
    )?;
    let create_process = GenericDetour::new(
        proc_addr::<CreateProcessInternalWFn>("kernelbase.dll", "CreateProcessInternalW"),
        create_process_internal_w,
    )?;
    let query_dir = GenericDetour::new(
        proc_addr::<NtQueryDirectoryFileFn>("ntdll.dll", "NtQueryDirectoryFile"),
        nt_query_directory_file,
    )?;
    let query_dir_ex = GenericDetour::new(
        proc_addr::<NtQueryDirectoryFileExFn>("ntdll.dll", "NtQueryDirectoryFileEx"),
        nt_query_directory_file_ex,
    )?;
    let query_by_name = GenericDetour::new(
        proc_addr::<NtQueryInformationByNameFn>("ntdll.dll", "NtQueryInformationByName"),
        nt_query_information_by_name,
    )?;
    let query_info = GenericDetour::new(
        proc_addr::<NtQueryInformationFileFn>("ntdll.dll", "NtQueryInformationFile"),
        nt_query_information_file,
    )?;
    let query_object = GenericDetour::new(
        proc_addr::<NtQueryObjectFn>("ntdll.dll", "NtQueryObject"),
        nt_query_object,
    )?;

    let h = Hooks {
        create,
        open,
        set_info,
        query_attr,
        query_full_attr,
        close,
        delete,
        create_process,
        query_dir,
        query_dir_ex,
        query_by_name,
        query_info,
        query_object,
    };
    let h = HOOKS.get_or_init(|| h);

    trait HookEnable {
        unsafe fn enable_hook(&self) -> Result<(), retour::Error>;
        unsafe fn disable_hook(&self) -> Result<(), retour::Error>;
    }
    impl<T: Copy + retour::Function> HookEnable for GenericDetour<T> {
        unsafe fn enable_hook(&self) -> Result<(), retour::Error> {
            self.enable()
        }
        unsafe fn disable_hook(&self) -> Result<(), retour::Error> {
            self.disable()
        }
    }

    let all_hooks: [&dyn HookEnable; 13] = [
        &h.create,
        &h.open,
        &h.set_info,
        &h.query_attr,
        &h.query_full_attr,
        &h.close,
        &h.delete,
        &h.create_process,
        &h.query_dir,
        &h.query_dir_ex,
        &h.query_by_name,
        &h.query_info,
        &h.query_object,
    ];

    for hook in all_hooks {
        if let Err(e) = hook.enable_hook() {
            log(format!("Failed to enable hook, rolling back: {e}"));
            for prev in installed {
                let _ = prev.disable_hook();
            }
            return Err(e);
        }
        // transmute reference to static lifetime since `h` is stored in static OnceLock HOOKS
        let static_ref: &'static dyn HookEnable = std::mem::transmute(hook);
        installed.push(static_ref);
    }

    Ok(())
}

#[cfg(test)]
mod start_tests {
    use super::*;
    use crate::config::VfsConfig;

    #[test]
    fn a_poisoned_handle_table_remains_usable() {
        let panicked = std::thread::spawn(|| {
            let _table = handles().lock().unwrap_or_else(|error| error.into_inner());
            panic!("synthetic hook panic");
        })
        .join();
        assert!(panicked.is_err());

        let handle = usize::MAX as HANDLE;
        track(
            handle,
            Tracked {
                rel: "probe.txt".to_string(),
                via: Via::Mount,
                form: "D:\\Games\\Skyrim".to_string(),
                lower: true,
                delete_on_close: false,
                dir: false,
            },
        );
        assert_eq!(tracked_of(handle).unwrap().rel, "probe.txt");
        handles()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(handle as usize));
    }

    /// A mount that is also the lowest layer, holding `SkyrimSE.exe` and `Data\`, as a game launch has.
    fn mount_config(root: &Path) -> RuntimeConfig {
        let mount = root.join("game");
        std::fs::create_dir_all(mount.join("Data")).unwrap();
        std::fs::write(mount.join("SkyrimSE.exe"), b"exe").unwrap();
        let json = serde_json::json!({
            "version": 1,
            "mount": mount,
            "upper": root.join("upper"),
            "lowers": [mount],
            "dll": root.join("agora_vfs.dll"),
        });
        VfsConfig::from_json_str(&json.to_string()).unwrap()
    }

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("agvfs-start-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn a_doubled_separator_is_the_same_file_as_windows_sees_it() {
        // SKSE's loader starts `<game>\\SkyrimSE.exe`; Windows collapses the separators, so must we.
        let root = temp_root("doubled");
        let c = mount_config(&root);
        let doubled = format!(r"{}\\SkyrimSE.exe", root.join("game").display());
        let real = translate_name(&doubled, &c, ERROR_FILE_NOT_FOUND).unwrap();
        assert_eq!(
            real.map(PathBuf::from),
            Some(root.join("game").join("SkyrimSE.exe"))
        );
        let slashes = format!("{}/./Data/../SkyrimSE.exe", root.join("game").display());
        assert!(translate_name(&slashes, &c, ERROR_FILE_NOT_FOUND)
            .unwrap()
            .is_some());
        let dir = format!(r"{}\\Data\", root.join("game").display());
        assert_eq!(
            translate_directory(&dir, &c).unwrap().map(PathBuf::from),
            Some(root.join("game").join("Data"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_name_in_no_layer_is_refused_only_as_the_application_name() {
        let root = temp_root("missing");
        let c = mount_config(&root);
        let missing = format!(r"{}\Missing Tool.exe", root.join("game").display());
        assert_eq!(
            translate_name(&missing, &c, ERROR_FILE_NOT_FOUND),
            Err(ERROR_FILE_NOT_FOUND)
        );
        // As a command line it is left for Windows: unquoted, Windows tries it at each space.
        let unquoted = format!("{} -x", missing);
        assert_eq!(translate_command_line(&unquoted, &c), Ok(None));
        let quoted = format!("\"{}\" -x", missing);
        assert_eq!(translate_command_line(&quoted, &c), Ok(None));
        // A relative token is searched for by Windows, never translated.
        assert_eq!(translate_command_line("cmd.exe /c exit", &c), Ok(None));
        // A doubled separator in a quoted absolute token is translated, with the arguments kept.
        let exe = format!(
            r#""{}\\SkyrimSE.exe" -forcesteamloader"#,
            root.join("game").display()
        );
        let translated = translate_command_line(&exe, &c).unwrap().unwrap();
        assert!(translated.ends_with(" -forcesteamloader"), "{translated}");
        assert!(translated.starts_with('"'), "{translated}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn absolute_win32_names() {
        assert!(is_absolute_win32(r"C:\x.exe"));
        assert!(is_absolute_win32("C:/x.exe"));
        assert!(is_absolute_win32(r"\\server\share\x.exe"));
        assert!(!is_absolute_win32("x.exe"));
        assert!(!is_absolute_win32(r"C:x.exe"));
        assert!(!is_absolute_win32(""));
        assert_eq!(
            full_win32_path(r"\\?\C:\a\\b").as_deref(),
            Some(r"C:\a\\b"),
            "a verbatim name is not normalised"
        );
    }
}
