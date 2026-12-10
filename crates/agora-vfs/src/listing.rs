use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use windows_sys::Win32::Foundation::HANDLE;

use crate::config::RuntimeConfig;
use crate::hooks::hooks;
use crate::nt::*;
use crate::paths::whited_out;
use crate::util::{guarded, lock_recover, log};

/// (offset of FileNameLength, offset of FileName) for the listing formats we merge.
pub fn name_offsets(class: u32) -> Option<(usize, usize)> {
    Some(match class {
        1 => (60, 64),   // FileDirectoryInformation
        2 => (60, 68),   // FileFullDirectoryInformation
        3 => (60, 94),   // FileBothDirectoryInformation
        12 => (8, 12),   // FileNamesInformation
        37 => (60, 104), // FileIdBothDirectoryInformation
        38 => (60, 80),  // FileIdFullDirectoryInformation
        60 => (60, 88),  // FileIdExtdDirectoryInformation
        63 => (60, 114), // FileIdExtdBothDirectoryInformation
        _ => return None,
    })
}

pub struct Listing {
    pub class: u32,
    pub entries: Vec<Vec<u8>>, // each entry's bytes, NextEntryOffset zeroed
    pub cursor: usize,
    pub returned_any: bool,
}

#[derive(Default)]
pub struct DirectoryScan {
    pattern: OnceLock<Option<String>>,
    listing: Mutex<Option<Listing>>,
}

static LISTINGS: OnceLock<Mutex<HashMap<usize, Arc<DirectoryScan>>>> = OnceLock::new();
pub fn listings() -> &'static Mutex<HashMap<usize, Arc<DirectoryScan>>> {
    LISTINGS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with_listing<T>(
    slot: &Mutex<Option<Listing>>,
    class: u32,
    restart: bool,
    build: impl FnOnce() -> Vec<Vec<u8>>,
    consume: impl FnOnce(&mut Listing) -> T,
) -> T {
    if !restart {
        let mut slot = lock_recover(slot);
        if let Some(listing) = slot.as_mut().filter(|listing| listing.class == class) {
            return consume(listing);
        }
    }

    // Enumerating real directories can block. The handle's slot survives a racing close without
    // repopulating the table for a reused handle number.
    let entries = build();
    let mut slot = lock_recover(slot);
    if restart || slot.as_ref().is_some_and(|listing| listing.class != class) {
        *slot = None;
    }
    let listing = slot.get_or_insert(Listing {
        class,
        entries,
        cursor: 0,
        returned_any: false,
    });
    consume(listing)
}

static UNMERGED_CLASSES: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
pub fn log_unmerged_class_once(class: u32, rel: &str) {
    let first =
        lock_recover(UNMERGED_CLASSES.get_or_init(|| Mutex::new(HashSet::new()))).insert(class);
    if first {
        log(format!(
            "listing class {class} not merged for {rel} (passed through)"
        ));
    }
}

pub fn entry_name(entry: &[u8], class: u32) -> String {
    let (len_at, name_at) = name_offsets(class).unwrap();
    let len = u32::from_le_bytes(entry[len_at..len_at + 4].try_into().unwrap()) as usize;
    let bytes = &entry[name_at..(name_at + len).min(entry.len())];
    let wide: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&wide)
}

/// Raw entries of one real directory, in `class` format.
pub unsafe fn read_real_dir(dir: &Path, class: u32) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut wide: Vec<u16> = "\\??\\"
        .encode_utf16()
        .chain(dir.as_os_str().encode_wide())
        .collect();
    let len = (wide.len() * 2) as u16;
    let mut name = UnicodeString {
        length: len,
        maximum_length: len,
        buffer: wide.as_mut_ptr(),
    };
    let mut oa = ObjectAttributes {
        length: std::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: std::ptr::null_mut(),
        object_name: &mut name,
        attributes: 0x40, // OBJ_CASE_INSENSITIVE
        security_descriptor: std::ptr::null_mut(),
        security_quality_of_service: std::ptr::null_mut(),
    };
    let mut handle: HANDLE = std::ptr::null_mut();
    // An IO_STATUS_BLOCK is two pointer-sized fields: 8 bytes on i686, 16 on x64.
    let mut iosb = [0usize; 2];
    let status = hooks().open.call(
        &mut handle,
        FILE_LIST_DIRECTORY | SYNCHRONIZE,
        &mut oa,
        iosb.as_mut_ptr() as *mut c_void,
        FILE_SHARE_ALL,
        FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
    );
    if status < 0 {
        return out;
    }
    let (len_at, name_at) = name_offsets(class).unwrap();
    let mut buf = vec![0u64; 64 * 1024 / 8];
    let mut first = 1u8;
    loop {
        let status = hooks().query_dir.call(
            handle,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            iosb.as_mut_ptr() as *mut c_void,
            buf.as_mut_ptr() as *mut c_void,
            (buf.len() * 8) as u32,
            class,
            0,
            std::ptr::null_mut(),
            first,
        );
        first = 0;
        if status < 0 || status == STATUS_NO_MORE_FILES {
            break;
        }
        let bytes = std::slice::from_raw_parts(buf.as_ptr() as *const u8, iosb[1]);
        let mut offset = 0usize;
        while offset + name_at <= bytes.len() {
            let next = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
            let name_len = u32::from_le_bytes(
                bytes[offset + len_at..offset + len_at + 4]
                    .try_into()
                    .unwrap(),
            ) as usize;
            let end = (offset + name_at + name_len).min(bytes.len());
            let mut entry = bytes[offset..end].to_vec();
            entry[0..4].copy_from_slice(&0u32.to_le_bytes());
            out.push(entry);
            if next == 0 {
                break;
            }
            offset += next;
        }
    }
    hooks().close.call(handle);
    out
}

/// Windows file-name matching, including the DOS wildcards FindFirstFile translates to.
///
/// Implements the MS-FSA "Algorithm for Determining if a FileName Is in an Expression" rules
/// (`FsRtlIsNameInExpression`,
/// <https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/0b034646-4e23-4874-8488-2adac231ff23>):
/// - `*`: Matches zero or more characters.
/// - `?`: Matches a single character.
/// - `"` (`DOS_DOT`): Matches either a period (`.`) or zero characters beyond the name string.
/// - `>` (`DOS_QM`): Matches any single character or, upon encountering a period or the end of
///   the name string, advances the expression to the end of the set of contiguous `DOS_QM`s.
/// - `<` (`DOS_STAR`): Matches zero or more characters until encountering and matching the final
///   `.` in the name.
pub fn wildcard(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let plen = p.len();
    let nlen = n.len();
    let last_dot = n.iter().rposition(|&c| c == '.');
    let cols = nlen + 1;
    let mut dp = vec![false; (plen + 1) * cols];
    dp[plen * cols + nlen] = true;

    for pi in (0..plen).rev() {
        let row = pi * cols;
        let next_row = (pi + 1) * cols;
        dp[row + nlen] = matches!(p[pi], '*' | '<' | '>' | '"') && dp[next_row + nlen];

        let after_dos_qm = if p[pi] == '>' {
            let mut k = pi + 1;
            while k < plen && p[k] == '>' {
                k += 1;
            }
            k * cols
        } else {
            next_row
        };

        for ni in (0..nlen).rev() {
            dp[row + ni] = match p[pi] {
                '*' => dp[next_row + ni] || dp[row + ni + 1],
                '<' => {
                    dp[next_row + ni] || (last_dot.is_none_or(|dot| ni <= dot) && dp[row + ni + 1])
                }
                '?' => dp[next_row + ni + 1],
                '>' => {
                    if n[ni] == '.' {
                        dp[after_dos_qm + ni]
                    } else {
                        dp[next_row + ni + 1]
                    }
                }
                '"' => n[ni] == '.' && dp[next_row + ni + 1],
                a => {
                    let b = n[ni];
                    let same = if a.is_ascii() && b.is_ascii() {
                        a.eq_ignore_ascii_case(&b)
                    } else {
                        agora_game_api::fold_path_case(&a.to_string())
                            == agora_game_api::fold_path_case(&b.to_string())
                    };
                    same && dp[next_row + ni + 1]
                }
            };
        }
    }
    dp[0]
}

/// The VFS's own whiteout folder, matched through the same case fold as every other name.
fn is_whiteout_dir(folded_name: &str) -> bool {
    folded_name == ".agvfs-wh"
}

/// The merged listing of virtual directory `rel`: upper first, then lowers in priority order;
/// a name seen in a higher layer hides the same name below, whiteouts hide it entirely.
/// If `mount == lowers[0]` or any folders point to the exact same path, duplicates are de-duped.
pub unsafe fn build_listing(
    rel: &str,
    class: u32,
    pattern: Option<&str>,
    cfg: &RuntimeConfig,
) -> Vec<Vec<u8>> {
    let mut sources = Vec::new();
    let mut added_dirs: HashSet<PathBuf> = HashSet::new();

    let upper_dir = cfg.upper.join(rel);
    if added_dirs.insert(upper_dir.clone()) {
        sources.push(upper_dir);
    }

    for lower in &cfg.lowers {
        let dir = lower.join(rel);
        if added_dirs.insert(dir.clone()) {
            sources.push(dir);
        }
    }

    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for dir in sources {
        if !dir.is_dir() {
            continue;
        }
        for entry in read_real_dir(&dir, class) {
            let name = entry_name(&entry, class);
            let key = agora_game_api::fold_path_case(&name);
            if rel.is_empty() && is_whiteout_dir(&key) {
                continue;
            }
            if !seen.insert(key) {
                continue;
            }
            if name != "." && name != ".." {
                let child = if rel.is_empty() {
                    name.clone()
                } else {
                    format!("{rel}\\{name}")
                };
                if whited_out(&child, &cfg.upper) {
                    continue;
                }
            }
            if let Some(p) = pattern {
                if !wildcard(p, &name) {
                    continue;
                }
            }
            entries.push(entry);
        }
    }
    entries
}

#[allow(clippy::too_many_arguments)]
pub unsafe fn query_directory(
    handle: HANDLE,
    iosb: *mut c_void,
    out: *mut c_void,
    length: u32,
    class: u32,
    single: bool,
    pattern: *mut UnicodeString,
    restart: bool,
    cfg: &RuntimeConfig,
) -> Option<NTSTATUS> {
    if crate::util::is_inside() {
        return None;
    }
    let (tracked, slot) = {
        // Keep the handle table locked through slot acquisition, so NtClose cannot remove a
        // tracked handle and leave a newly created slot behind for the same number.
        let handles = lock_recover(crate::handles());
        let tracked = handles
            .get(&(handle as usize))
            .filter(|tracked| tracked.dir)?
            .clone();
        let slot = name_offsets(class).map(|_| {
            lock_recover(listings())
                .entry(handle as usize)
                .or_default()
                .clone()
        });
        (tracked, slot)
    };
    let Some(slot) = slot else {
        guarded(|| log_unmerged_class_once(class, &tracked.rel));
        return None;
    };
    // NtQueryDirectoryFile captures FileName on the first call for a handle. RestartScan
    // rewinds the scan without changing that search expression.
    // https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-ntquerydirectoryfile
    let pattern = slot
        .pattern
        .get_or_init(|| unicode(pattern).filter(|p| !p.is_empty() && p != "*"))
        .as_deref();
    guarded(|| {
        log(format!(
            "list {:?} class {class} single {single} restart {restart} pattern {pattern:?}",
            tracked.rel
        ))
    });
    guarded(|| {
        with_listing(
            &slot.listing,
            class,
            restart,
            || build_listing(&tracked.rel, class, pattern, cfg),
            |listing| write_listing(listing, iosb, out, length, single),
        )
    })
}

unsafe fn write_listing(
    listing: &mut Listing,
    iosb: *mut c_void,
    out: *mut c_void,
    length: u32,
    single: bool,
) -> NTSTATUS {
    let out_bytes = std::slice::from_raw_parts_mut(out as *mut u8, length as usize);
    let mut written = 0usize;
    let mut last_entry_at: Option<usize> = None;
    let fixed_len = name_offsets(listing.class).map_or(0, |(_, name_at)| name_at);
    while listing.cursor < listing.entries.len() {
        let entry = &listing.entries[listing.cursor];
        let start = written.next_multiple_of(8);
        if start + entry.len() > out_bytes.len() {
            if last_entry_at.is_none() && !listing.returned_any {
                // Per NtQueryDirectoryFile: on the first call, when the first entry does not fit
                // completely, return the fixed fields and as much of FileName as fits with
                // STATUS_BUFFER_OVERFLOW.
                // https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-ntquerydirectoryfile
                let iosb = iosb as *mut usize;
                if out_bytes.len() < fixed_len {
                    // Nothing is returned, so the caller's retry is still the first call.
                    *iosb = STATUS_INFO_LENGTH_MISMATCH as u32 as usize;
                    *iosb.add(1) = 0;
                    return STATUS_INFO_LENGTH_MISMATCH;
                }
                listing.returned_any = true;
                let copy_len = fixed_len + ((out_bytes.len() - fixed_len) & !1);
                out_bytes[..copy_len].copy_from_slice(&entry[..copy_len]);
                *iosb = STATUS_BUFFER_OVERFLOW as u32 as usize;
                *iosb.add(1) = copy_len;
                return STATUS_BUFFER_OVERFLOW;
            }
            break;
        }
        if let Some(prev) = last_entry_at {
            out_bytes[prev..prev + 4].copy_from_slice(&((start - prev) as u32).to_le_bytes());
        }
        out_bytes[start..start + entry.len()].copy_from_slice(entry);
        last_entry_at = Some(start);
        written = start + entry.len();
        listing.cursor += 1;
        if single {
            break;
        }
    }
    let status = if last_entry_at.is_some() {
        listing.returned_any = true;
        STATUS_SUCCESS
    } else if listing.returned_any {
        if listing.cursor < listing.entries.len() {
            // Subsequent call whose buffer cannot hold the next complete entry: return
            // STATUS_SUCCESS with Information = 0 so the caller can resize and retry.
            STATUS_SUCCESS
        } else {
            STATUS_NO_MORE_FILES
        }
    } else {
        listing.returned_any = true;
        STATUS_NO_SUCH_FILE
    };
    let iosb = iosb as *mut usize;
    *iosb = status as u32 as usize;
    *iosb.add(1) = written;
    status
}

#[cfg(test)]
mod tests {
    use super::{
        is_whiteout_dir, listings, name_offsets, wildcard, with_listing, write_listing, Listing,
    };
    use crate::nt::{
        STATUS_BUFFER_OVERFLOW, STATUS_INFO_LENGTH_MISMATCH, STATUS_NO_MORE_FILES, STATUS_SUCCESS,
    };
    use std::ffi::c_void;

    fn make_both_dir_entry(name: &str) -> Vec<u8> {
        let (len_at, name_at) = name_offsets(3).unwrap();
        let wide: Vec<u16> = name.encode_utf16().collect();
        let name_len = wide.len() * 2;
        let mut buf = vec![0u8; name_at + name_len];
        buf[len_at..len_at + 4].copy_from_slice(&(name_len as u32).to_le_bytes());
        for (i, ch) in wide.iter().enumerate() {
            buf[name_at + i * 2..name_at + i * 2 + 2].copy_from_slice(&ch.to_le_bytes());
        }
        buf
    }

    #[test]
    fn dos_wildcard_semantics_match_ms_fsa() {
        // DOS_QM (>): matches any single character, or zero characters at '.' or end of name.
        assert!(wildcard("slot>.ess", "slot.ess"));
        assert!(wildcard("slot>.ess", "slot1.ess"));
        assert!(!wildcard("slot>.ess", "slot12.ess"));
        assert!(!wildcard("slot>.ess", "slot..ess"));
        assert!(wildcard("slot>>.ess", "slot.ess"));
        assert!(wildcard("slot>>.ess", "slot1.ess"));
        assert!(wildcard("slot>>.ess", "slot12.ess"));
        assert!(!wildcard("slot>>.ess", "slot123.ess"));
        assert!(wildcard("slot>", "slot"));
        assert!(!wildcard("slot>", "slot."));

        // DOS_STAR (<): matches zero or more chars up to and including the final '.'.
        assert!(wildcard("<.ess", "slot.ess"));
        assert!(wildcard("<.ess", "a.b.ess"));
        assert!(wildcard("<.ess", ".ess"));
        assert!(!wildcard("<.ess", "slot.txt"));
        assert!(wildcard("slot<\"", "slot"));
        assert!(wildcard("slot<\"", "slot."));
        assert!(wildcard("slot<\"", "slot123"));
        assert!(wildcard("slot<\"", "slot123."));
        assert!(!wildcard("slot<\"", "slot.ess"));
        assert!(!wildcard("slot<\"", "slot.a.b"));
        assert!(wildcard("foo<txt", "foo.txt"));
        assert!(!wildcard("foo<bar", "foo.txtbar"));

        // DOS_DOT ("): matches a '.' or zero characters beyond the end of name.
        assert!(wildcard("slot\"", "slot"));
        assert!(wildcard("slot\"", "slot."));
        assert!(!wildcard("slot\"", "slot.ess"));
        assert!(!wildcard("slot\"", "slota"));
        assert!(wildcard("slot\".ess", "slot..ess"));
        assert!(!wildcard("slot\".ess", "slot.ess"));
    }

    #[test]
    fn first_call_small_buffer_returns_fixed_fields_and_partial_name_with_overflow() {
        let entry = make_both_dir_entry("very_long_save_name.ess");
        let (_, name_at) = name_offsets(3).unwrap();
        let mut listing = Listing {
            class: 3,
            entries: vec![entry.clone()],
            cursor: 0,
            returned_any: false,
        };
        let mut out = vec![0u8; name_at + 16];
        let mut iosb = [0usize; 2];
        let status = unsafe {
            write_listing(
                &mut listing,
                iosb.as_mut_ptr() as *mut c_void,
                out.as_mut_ptr() as *mut c_void,
                out.len() as u32,
                false,
            )
        };
        assert_eq!(status, STATUS_BUFFER_OVERFLOW);
        assert_eq!(iosb[0], STATUS_BUFFER_OVERFLOW as u32 as usize);
        assert_eq!(iosb[1], out.len());
        assert_eq!(&out[..], &entry[..out.len()]);
    }

    /// A first call whose buffer cannot hold even the fixed fields returns nothing, so the retry
    /// with a bigger (still too small) buffer is still the first call that returns an entry.
    #[test]
    fn a_retry_after_a_buffer_below_the_fixed_fields_still_gets_the_partial_first_entry() {
        let entry = make_both_dir_entry("very_long_save_name.ess");
        let (_, name_at) = name_offsets(3).unwrap();
        let mut listing = Listing {
            class: 3,
            entries: vec![entry.clone()],
            cursor: 0,
            returned_any: false,
        };
        let mut iosb = [0usize; 2];
        let mut tiny = vec![0u8; name_at - 1];
        let status = unsafe {
            write_listing(
                &mut listing,
                iosb.as_mut_ptr() as *mut c_void,
                tiny.as_mut_ptr() as *mut c_void,
                tiny.len() as u32,
                false,
            )
        };
        assert_eq!(status, STATUS_INFO_LENGTH_MISMATCH);
        assert_eq!(iosb[1], 0);

        let mut out = vec![0u8; name_at + 16];
        let status = unsafe {
            write_listing(
                &mut listing,
                iosb.as_mut_ptr() as *mut c_void,
                out.as_mut_ptr() as *mut c_void,
                out.len() as u32,
                false,
            )
        };
        assert_eq!(status, STATUS_BUFFER_OVERFLOW);
        assert_eq!(iosb[1], out.len());
        assert_eq!(&out[..], &entry[..out.len()]);
    }

    #[test]
    fn subsequent_call_small_buffer_returns_success_with_zero_bytes_and_keeps_cursor() {
        let first = make_both_dir_entry("a.ess");
        let second = make_both_dir_entry("very_long_second_entry.ess");
        let mut listing = Listing {
            class: 3,
            entries: vec![first.clone(), second.clone()],
            cursor: 0,
            returned_any: false,
        };
        let mut out = vec![0u8; first.len() + 4];
        let mut iosb = [0usize; 2];

        let status1 = unsafe {
            write_listing(
                &mut listing,
                iosb.as_mut_ptr() as *mut c_void,
                out.as_mut_ptr() as *mut c_void,
                out.len() as u32,
                false,
            )
        };
        assert_eq!(status1, STATUS_SUCCESS);
        assert_eq!(iosb[1], first.len());
        assert_eq!(listing.cursor, 1);

        // Next call cannot fit `second`: returns STATUS_SUCCESS with 0 bytes so caller can resize.
        let status2 = unsafe {
            write_listing(
                &mut listing,
                iosb.as_mut_ptr() as *mut c_void,
                out.as_mut_ptr() as *mut c_void,
                out.len() as u32,
                false,
            )
        };
        assert_eq!(status2, STATUS_SUCCESS);
        assert_eq!(iosb[0], STATUS_SUCCESS as u32 as usize);
        assert_eq!(iosb[1], 0);
        assert_eq!(listing.cursor, 1);

        // Retry with a larger buffer succeeds and yields `second`.
        let mut big = vec![0u8; 256];
        let status3 = unsafe {
            write_listing(
                &mut listing,
                iosb.as_mut_ptr() as *mut c_void,
                big.as_mut_ptr() as *mut c_void,
                big.len() as u32,
                false,
            )
        };
        assert_eq!(status3, STATUS_SUCCESS);
        assert_eq!(iosb[1], second.len());
        assert_eq!(listing.cursor, 2);

        let status4 = unsafe {
            write_listing(
                &mut listing,
                iosb.as_mut_ptr() as *mut c_void,
                big.as_mut_ptr() as *mut c_void,
                big.len() as u32,
                false,
            )
        };
        assert_eq!(status4, STATUS_NO_MORE_FILES);
        assert_eq!(iosb[1], 0);
    }

    #[test]
    fn first_call_buffer_smaller_than_fixed_fields_returns_info_length_mismatch() {
        let entry = make_both_dir_entry("a.ess");
        let (_, name_at) = name_offsets(3).unwrap();
        let mut listing = Listing {
            class: 3,
            entries: vec![entry],
            cursor: 0,
            returned_any: false,
        };
        let mut out = vec![0u8; name_at - 4];
        let mut iosb = [0usize; 2];
        let status = unsafe {
            write_listing(
                &mut listing,
                iosb.as_mut_ptr() as *mut c_void,
                out.as_mut_ptr() as *mut c_void,
                out.len() as u32,
                false,
            )
        };
        assert_eq!(status, STATUS_INFO_LENGTH_MISMATCH);
        assert_eq!(iosb[0], STATUS_INFO_LENGTH_MISMATCH as u32 as usize);
        assert_eq!(iosb[1], 0);
    }

    #[test]
    fn directory_listing_io_does_not_hold_the_listing_table_lock() {
        let table_available = std::cell::Cell::new(false);
        let slot = std::sync::Mutex::new(None);
        with_listing(
            &slot,
            12,
            true,
            || {
                table_available.set(listings().try_lock().is_ok() && slot.try_lock().is_ok());
                Vec::new()
            },
            |_| (),
        );
        assert!(
            table_available.get(),
            "directory I/O held the listing table lock"
        );
    }

    #[test]
    fn whiteout_folder_name_matches_whatever_its_case() {
        for name in [".agvfs-wh", ".AGVFS-WH", ".AgVfs-Wh"] {
            assert!(is_whiteout_dir(&agora_game_api::fold_path_case(name)));
        }
        assert!(!is_whiteout_dir(&agora_game_api::fold_path_case(
            ".agvfs-wh-copy"
        )));
    }
}
