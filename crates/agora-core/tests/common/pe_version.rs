//! A generated PE32 or PE32+ fixture with one .rsrc section and a binary VS_VERSIONINFO root.
//! The resource tree has one RT_VERSION, one name (1), and one language (US English).

pub const VERSION_BLOB_OFFSET: usize = 0x260;
pub const FIXED_INFO_OFFSET: usize = VERSION_BLOB_OFFSET + 40;

pub fn synthetic_pe(magic: u16, components: [u16; 4]) -> Vec<u8> {
    let mut file = vec![0u8; 0x400];
    file[..2].copy_from_slice(b"MZ");
    put_u32(&mut file, 0x3c, 0x40);
    file[0x40..0x44].copy_from_slice(b"PE\0\0");
    let coff = 0x44;
    let (machine, directories) = if magic == 0x20b {
        (0x8664, 112)
    } else {
        (0x014c, 96)
    };
    let optional_size = directories + 16 * 8;
    put_u16(&mut file, coff, machine);
    put_u16(&mut file, coff + 2, 1); // NumberOfSections
    put_u16(&mut file, coff + 16, optional_size as u16);
    put_u16(&mut file, coff + 18, 0x02); // IMAGE_FILE_EXECUTABLE_IMAGE
    let optional = coff + 20;
    put_u16(&mut file, optional, magic);
    put_u32(&mut file, optional + 32, 0x1000); // SectionAlignment
    put_u32(&mut file, optional + 36, 0x200); // FileAlignment
    put_u32(&mut file, optional + 56, 0x2000); // SizeOfImage
    put_u32(&mut file, optional + 60, 0x200); // SizeOfHeaders
    put_u16(&mut file, optional + 68, 3); // IMAGE_SUBSYSTEM_WINDOWS_CUI
    put_u32(&mut file, optional + directories - 4, 16); // NumberOfRvaAndSizes
    put_u32(&mut file, optional + directories + 16, 0x1000);
    put_u32(&mut file, optional + directories + 20, 0x200);

    let section = optional + optional_size;
    file[section..section + 6].copy_from_slice(b".rsrc\0");
    put_u32(&mut file, section + 8, 0x200); // VirtualSize
    put_u32(&mut file, section + 12, 0x1000); // VirtualAddress
    put_u32(&mut file, section + 16, 0x200); // SizeOfRawData
    put_u32(&mut file, section + 20, 0x200); // PointerToRawData
    put_u32(&mut file, section + 36, 0x4000_0040); // Readable initialized data

    let rsrc = 0x200;
    for (table, id, target) in [
        (0, 16, 0x8000_0018),
        (0x18, 1, 0x8000_0030),
        (0x30, 0x409, 0x48),
    ] {
        put_u16(&mut file, rsrc + table + 14, 1);
        put_u32(&mut file, rsrc + table + 16, id);
        put_u32(&mut file, rsrc + table + 20, target);
    }
    put_u32(&mut file, rsrc + 0x48, 0x1060); // Resource data RVA
    put_u32(&mut file, rsrc + 0x4c, 92); // Resource data size

    put_u16(&mut file, VERSION_BLOB_OFFSET, 92); // wLength
    put_u16(&mut file, VERSION_BLOB_OFFSET + 2, 52); // wValueLength
    for (index, unit) in "VS_VERSION_INFO\0".encode_utf16().enumerate() {
        put_u16(&mut file, VERSION_BLOB_OFFSET + 6 + index * 2, unit);
    }
    put_u32(&mut file, FIXED_INFO_OFFSET, 0xFEEF_04BD);
    put_u32(&mut file, FIXED_INFO_OFFSET + 4, 0x0001_0000);
    put_u32(
        &mut file,
        FIXED_INFO_OFFSET + 8,
        (u32::from(components[0]) << 16) | u32::from(components[1]),
    );
    put_u32(
        &mut file,
        FIXED_INFO_OFFSET + 12,
        (u32::from(components[2]) << 16) | u32::from(components[3]),
    );
    file
}

pub fn put_u16(file: &mut [u8], at: usize, value: u16) {
    file[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

pub fn put_u32(file: &mut [u8], at: usize, value: u32) {
    file[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
