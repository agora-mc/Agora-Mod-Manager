//! The folders a Minecraft instance's snapshot covers (MASTER_SPEC §23, §32.7).
//!
//! The list lives here because it is Minecraft's, not the launcher core's: a
//! generic game instance declares its own scope from its game definition, and
//! core's snapshot code takes the roots as an argument.

/// The full tracked-entry set, the starting point for an operation's recovery
/// scope.
pub const TRACKED_ENTRIES: &[&str] = &[
    "mods",
    "config",
    // Pack overrides and instance templates write these, so a rollback that
    // did not capture them left the failed operation's partial writes in place
    // while reporting a clean restore.
    "defaultconfigs",
    "kubejs",
    "resourcepacks",
    "shaderpacks",
    "datapacks",
    "saves",
    "options.txt",
    "instance_manifest.json",
    "agora-packs.json",
    ".agora-displaced",
];

/// Tracked entries captured by the mandatory pre-launch snapshot.
///
/// World data (`saves/`) is deliberately excluded: it changes on every game
/// session, so including it forced the pre-launch path to re-walk and re-hash
/// potentially gigabytes of world files each launch. Pre-launch recovery
/// points therefore cover the mod/config/layout state that actually causes
/// launch failures; world data remains protected by the full snapshots taken
/// by install, import, and explicit backup operations.
pub const PRELAUNCH_TRACKED_ENTRIES: &[&str] = &[
    "mods",
    "config",
    "defaultconfigs",
    "kubejs",
    "resourcepacks",
    "shaderpacks",
    "datapacks",
    "options.txt",
    "instance_manifest.json",
    "agora-packs.json",
    ".agora-displaced",
];

/// The full tracked-entry set.
pub fn tracked_entries() -> &'static [&'static str] {
    TRACKED_ENTRIES
}

/// The scope this package declares to core (MASTER_SPEC §32.7): the folders a snapshot of a
/// Minecraft instance owns, checked by the same rules every other package's declaration is.
/// Core reads this instead of holding a Minecraft folder list of its own.
pub fn declaration() -> agora_game_api::SnapshotScope {
    // The launcher owns pack state. Core adds these roots to the package's scope.
    let game_entries = |entries: &[&'static str]| {
        entries
            .iter()
            .copied()
            .filter(|entry| *entry != "agora-packs.json" && *entry != ".agora-displaced")
            .collect::<Vec<_>>()
    };
    agora_game_api::SnapshotScope::declared(
        &game_entries(TRACKED_ENTRIES),
        Some(&game_entries(PRELAUNCH_TRACKED_ENTRIES)),
    )
    .expect("build bug: the Minecraft snapshot scope is refused")
}

/// The tracked-entry set a mandatory pre-launch snapshot captures.
pub fn prelaunch_tracked_entries() -> &'static [&'static str] {
    PRELAUNCH_TRACKED_ENTRIES
}
