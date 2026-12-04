//! Reads the `FileVersion` of a Windows PE file from its version resource (MASTER_SPEC §26.8).
//!
//! Read-only and bounds-checked: every offset comes from the file, and a malformed or truncated
//! file is an error, never a panic. It does not load the file or call a Windows API, so it runs
//! the same on every platform and never starts what it reads.

use std::fmt;
use std::fs::File;

use object::endian::LittleEndian as LE;
use object::pe::{
    self, ImageNtHeaders32, ImageNtHeaders64, IMAGE_DIRECTORY_ENTRY_RESOURCE,
    IMAGE_NT_OPTIONAL_HDR32_MAGIC, IMAGE_NT_OPTIONAL_HDR64_MAGIC,
};
use object::read::pe::{optional_header_magic, ImageNtHeaders, ResourceDirectory};
use object::read::{ReadCache, ReadRef};

/// Why a file's version could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeVersionError {
    /// The bytes are not a PE file (no `MZ` header, no `PE\0\0` signature, or an unknown
    /// optional-header magic).
    NotPe,
    /// The file ends before a structure the reader needs.
    Truncated,
    /// The PE file has no version resource.
    NoVersionResource,
    /// The resource directory or version resource exceeds the read limit.
    ResourceTooLarge,
    /// The version resource has no `VS_FIXEDFILEINFO` block.
    NoFixedFileInfo,
}

impl fmt::Display for PeVersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PeVersionError::NotPe => write!(f, "not a PE file"),
            PeVersionError::Truncated => write!(f, "the PE file is truncated"),
            PeVersionError::NoVersionResource => write!(f, "the PE file has no version resource"),
            PeVersionError::ResourceTooLarge => write!(f, "the PE resource exceeds the size limit"),
            PeVersionError::NoFixedFileInfo => {
                write!(f, "the version resource has no fixed file information")
            }
        }
    }
}

impl std::error::Error for PeVersionError {}

const RT_VERSION: u32 = 16;
const FIXED_FILE_INFO_SIGNATURE: u32 = 0xFEEF_04BD;
const FIXED_FILE_INFO_SIZE: usize = 52;
const VERSION_INFO_KEY: &[u8] = b"V\0S\0_\0V\0E\0R\0S\0I\0O\0N\0_\0I\0N\0F\0O\0\0\0";
const MAX_RESOURCE_DIRECTORY_SIZE: u32 = 16 * 1024 * 1024;
const MAX_VERSION_RESOURCE_SIZE: u32 = 64 * 1024;

/// The PE file version as four 16-bit components.
pub fn read_file_version(bytes: &[u8]) -> Result<[u16; 4], PeVersionError> {
    read_version(bytes)
}

/// Read just the headers and bounded resource data from an open PE file.
pub(crate) fn read_open_file_version(file: File) -> Result<[u16; 4], PeVersionError> {
    read_version(&ReadCache::new(file))
}

fn read_version<'data>(data: impl ReadRef<'data>) -> Result<[u16; 4], PeVersionError> {
    match optional_header_magic(data).map_err(|_| PeVersionError::NotPe)? {
        IMAGE_NT_OPTIONAL_HDR32_MAGIC => read_pe_version::<ImageNtHeaders32>(data),
        IMAGE_NT_OPTIONAL_HDR64_MAGIC => read_pe_version::<ImageNtHeaders64>(data),
        _ => Err(PeVersionError::NotPe),
    }
}

fn read_pe_version<'data, Pe: ImageNtHeaders>(
    data: impl ReadRef<'data>,
) -> Result<[u16; 4], PeVersionError> {
    let dos = pe::ImageDosHeader::parse(data).map_err(|_| PeVersionError::NotPe)?;
    let mut offset = u64::from(dos.nt_headers_offset());
    let (headers, directories) =
        Pe::parse(data, &mut offset).map_err(|_| PeVersionError::Truncated)?;
    let sections = headers
        .sections(data, offset)
        .map_err(|_| PeVersionError::Truncated)?;

    let directory = directories
        .get(IMAGE_DIRECTORY_ENTRY_RESOURCE)
        .ok_or(PeVersionError::NoVersionResource)?;
    let (offset, size) = directory
        .file_range(&sections)
        .map_err(|_| PeVersionError::Truncated)?;
    let directory = ResourceDirectory::new(read_resource(
        data,
        offset,
        size,
        MAX_RESOURCE_DIRECTORY_SIZE,
    )?);
    let root = directory.root().map_err(|_| PeVersionError::Truncated)?;
    let version = root
        .entries
        .iter()
        .find(|entry| entry.name_or_id.get(LE) == RT_VERSION)
        .ok_or(PeVersionError::NoVersionResource)?;

    // The resource tree has exactly three levels: type, name, then language.
    let names = version
        .data(directory)
        .map_err(|_| PeVersionError::Truncated)?
        .table()
        .ok_or(PeVersionError::NoVersionResource)?;
    let name = names
        .entries
        .first()
        .ok_or(PeVersionError::NoVersionResource)?;
    let languages = name
        .data(directory)
        .map_err(|_| PeVersionError::Truncated)?
        .table()
        .ok_or(PeVersionError::NoVersionResource)?;
    let entry = languages
        .entries
        .first()
        .ok_or(PeVersionError::NoVersionResource)?
        .data(directory)
        .map_err(|_| PeVersionError::Truncated)?
        .data()
        .ok_or(PeVersionError::NoVersionResource)?;

    let (offset, available) = sections
        .pe_file_range_at(entry.offset_to_data.get(LE))
        .ok_or(PeVersionError::Truncated)?;
    let size = entry.size.get(LE);
    if size > available {
        return Err(PeVersionError::Truncated);
    }
    fixed_file_version(read_resource(
        data,
        offset,
        size,
        MAX_VERSION_RESOURCE_SIZE,
    )?)
}

fn read_resource<'data>(
    data: impl ReadRef<'data>,
    offset: u32,
    size: u32,
    limit: u32,
) -> Result<&'data [u8], PeVersionError> {
    if size > limit {
        return Err(PeVersionError::ResourceTooLarge);
    }
    data.read_bytes_at(u64::from(offset), u64::from(size))
        .map_err(|_| PeVersionError::Truncated)
}

fn fixed_file_version(block: &[u8]) -> Result<[u16; 4], PeVersionError> {
    let &[length_lo, length_hi, value_lo, value_hi, type_lo, type_hi] =
        block.first_chunk().ok_or(PeVersionError::Truncated)?;
    let length = usize::from(u16::from_le_bytes([length_lo, length_hi]));
    let value_length = usize::from(u16::from_le_bytes([value_lo, value_hi]));
    let value_type = u16::from_le_bytes([type_lo, type_hi]);
    let block = block.get(..length).ok_or(PeVersionError::Truncated)?;
    if value_type != 0
        || value_length != FIXED_FILE_INFO_SIZE
        || !block
            .get(6..)
            .is_some_and(|rest| rest.starts_with(VERSION_INFO_KEY))
    {
        return Err(PeVersionError::NoFixedFileInfo);
    }

    // VS_FIXEDFILEINFO begins at the first DWORD boundary after the UTF-16 key.
    let value_offset = (6 + VERSION_INFO_KEY.len()).next_multiple_of(4);
    let fixed = block
        .get(value_offset..value_offset + FIXED_FILE_INFO_SIZE)
        .ok_or(PeVersionError::Truncated)?;
    if read_word(fixed, 0)? != FIXED_FILE_INFO_SIGNATURE {
        return Err(PeVersionError::NoFixedFileInfo);
    }
    let most = read_word(fixed, 8)?;
    let least = read_word(fixed, 12)?;
    Ok([
        (most >> 16) as u16,
        most as u16,
        (least >> 16) as u16,
        least as u16,
    ])
}

fn read_word(bytes: &[u8], offset: u64) -> Result<u32, PeVersionError> {
    let word: [u8; 4] = bytes
        .read_at(offset)
        .copied()
        .map_err(|_| PeVersionError::Truncated)?;
    Ok(u32::from_le_bytes(word))
}

#[cfg(test)]
#[path = "../tests/common/pe_version.rs"]
pub(crate) mod fixture;

#[cfg(test)]
mod tests {
    use super::*;

    use super::fixture::{put_u32, synthetic_pe, FIXED_INFO_OFFSET};

    #[test]
    fn reads_the_file_version_of_a_pe32_file() {
        let file = synthetic_pe(0x010B, [0, 2, 2, 6]);
        assert_eq!(read_file_version(&file), Ok([0, 2, 2, 6]));
    }

    #[test]
    fn reads_the_file_version_of_a_pe32_plus_file() {
        let file = synthetic_pe(0x020B, [1, 6, 1170, 0]);
        assert_eq!(read_file_version(&file), Ok([1, 6, 1170, 0]));
    }

    #[test]
    fn refuses_bytes_that_are_not_a_pe_file() {
        assert_eq!(read_file_version(b"plain text"), Err(PeVersionError::NotPe));
        let mut file = synthetic_pe(0x010B, [0, 2, 2, 6]);
        file[0x40..0x44].copy_from_slice(b"XX\0\0");
        assert_eq!(read_file_version(&file), Err(PeVersionError::NotPe));
    }

    #[test]
    fn a_truncated_file_is_an_error_not_a_panic() {
        let file = synthetic_pe(0x010B, [0, 2, 2, 6]);
        for cut in [0, 0x30, 0x80, 0x180, 0x280, 0x2BB] {
            assert!(read_file_version(&file[..cut]).is_err(), "cut at {cut:#x}");
        }
    }

    #[test]
    fn a_file_without_a_version_resource_says_so() {
        let mut file = synthetic_pe(0x010B, [0, 2, 2, 6]);
        put_u32(&mut file, 0x44 + 20 + 96 + 16, 0);
        assert_eq!(
            read_file_version(&file),
            Err(PeVersionError::NoVersionResource)
        );
    }

    #[test]
    fn a_version_resource_without_fixed_info_says_so() {
        let mut file = synthetic_pe(0x010B, [0, 2, 2, 6]);
        put_u32(&mut file, FIXED_INFO_OFFSET, 0);
        assert_eq!(
            read_file_version(&file),
            Err(PeVersionError::NoFixedFileInfo)
        );
    }

    #[test]
    fn file_version_rejects_an_oversized_resource_directory() {
        let mut file = synthetic_pe(0x10b, [0, 2, 2, 6]);
        let optional = 0x58;
        let section = optional + 224;
        let size = MAX_RESOURCE_DIRECTORY_SIZE + 1;
        put_u32(&mut file, optional + 96 + 20, size);
        put_u32(&mut file, section + 8, size);
        put_u32(&mut file, section + 16, size);
        assert_eq!(
            read_file_version(&file),
            Err(PeVersionError::ResourceTooLarge)
        );
    }

    /// The real SKSE loader, read-only. Its FileVersion is `0.2.2.6`, which is what the manifest
    /// calls `2.2.6` once the leading zero is dropped.
    #[test]
    #[ignore = "reads the real SKSE loader in the p3 bases; run with --ignored"]
    fn reads_the_real_skse_loader_version() {
        let path = std::path::Path::new(
            r"D:\Agora-bench\p3-done\bases\deployments\p3-modded\game\skse64_loader.exe",
        );
        let bytes = std::fs::read(path).expect("the real SKSE loader is readable");
        let version = read_file_version(&bytes).expect("a version resource");
        println!("real skse64_loader.exe FileVersion components: {version:?}");
        assert_eq!(version, [0, 2, 2, 6]);
    }
}
