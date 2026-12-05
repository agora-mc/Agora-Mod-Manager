//! Adversarial review tests for MASTER_SPEC §34.3 pack state storage (M1)
//! in the Minecraft game package.

use std::fs;
use std::io::Write;
use std::path::Path;

use tempfile::TempDir;

use crate::import::validate_pack_file;
use crate::override_sanitizer::{extract_overrides_with, OverridePolicy};
use crate::pack_inventory::pack_state;

#[test]
fn override_sanitizer_blocks_pack_state_file_in_permissive_mode() {
    assert!(
        validate_pack_file(Path::new(pack_state::FILE_NAME)).is_err(),
        "agora-packs.json is Agora-owned and must be refused in pack files"
    );
    assert!(
        validate_pack_file(Path::new("agora-packs.json.")).is_err(),
        "Windows trailing-dot variant of agora-packs.json must be refused too"
    );
    assert!(
        !OverridePolicy::Permissive.admits(pack_state::FILE_NAME),
        "Permissive override extraction must not admit agora-packs.json"
    );
    let displaced_sample = format!("{}/{}", pack_state::DISPLACED_DIR, "a".repeat(64));
    assert!(
        validate_pack_file(Path::new(&displaced_sample)).is_err(),
        ".agora-displaced/ is Agora-owned and must be refused in pack files"
    );
    assert!(
        !OverridePolicy::Permissive.admits(&displaced_sample),
        "Permissive override extraction must not admit .agora-displaced/"
    );

    let dir = TempDir::new().unwrap();
    let zip_path = dir.path().join("overrides.zip");
    {
        let mut zip = zip::ZipWriter::new(fs::File::create(&zip_path).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file(pack_state::FILE_NAME, opts).unwrap();
        zip.write_all(br#"{"format_version":1,"members":[]}"#)
            .unwrap();
        zip.start_file(&displaced_sample, opts).unwrap();
        zip.write_all(b"forged displaced bytes").unwrap();
        zip.start_file("config/ok.toml", opts).unwrap();
        zip.write_all(b"ok = true\n").unwrap();
        zip.finish().unwrap();
    }

    let dest = dir.path().join("instance");
    fs::create_dir_all(&dest).unwrap();
    let original = serde_json::to_vec(&crate::pack_update::tests::pack_state_fixture(
        "mods/a.jar",
        b"a",
    ))
    .unwrap();
    fs::write(dest.join(pack_state::FILE_NAME), &original).unwrap();

    let result = extract_overrides_with(&zip_path, &dest, OverridePolicy::Permissive).unwrap();
    assert_eq!(
        fs::read(dest.join(pack_state::FILE_NAME)).unwrap(),
        original,
        "an overrides archive must never overwrite Agora-owned agora-packs.json"
    );
    assert!(
        !dest.join(pack_state::DISPLACED_DIR).exists(),
        "an overrides archive must never populate .agora-displaced/"
    );
    assert!(
        result.skipped.iter().any(|p| p == pack_state::FILE_NAME),
        "agora-packs.json must be reported in skipped: {:?}",
        result.skipped
    );
    assert!(
        result.skipped.iter().any(|p| p == &displaced_sample),
        ".agora-displaced/ entry must be reported in skipped: {:?}",
        result.skipped
    );
}
