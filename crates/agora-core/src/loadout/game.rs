//! Loadout profiles for game instances (MASTER_SPEC §26.10).
//!
//! A Minecraft loadout records which content is on and restores that set with an
//! undo snapshot (`crate::loadout`). A game instance keeps more of its setup in
//! more places: content layers in the instance manifest, plugin lists and INI
//! copies under the instance folder, load-after rules in the database, and its
//! save choice in the manifest. This module records all of it in the same
//! `.agora_loadouts` store the Minecraft profiles use, so the CLI and the
//! desktop show one kind of loadout, not two.
//!
//! Core holds no game knowledge here: a game's plugin lists, INI files and save
//! rule all come from its [`GameDefinition`], and a game without them records
//! no such section.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use agora_game_api::{GameDefinition, LayerSource};
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;
use crate::game_instance::{self, SavesChoice};
use crate::instance_runtime::InstanceGuard;
use crate::loadout::{
    self, LoadoutApplyError, LoadoutChange, LoadoutChangeKind, LoadoutProfile, LoadoutUpdate,
};
use crate::lock_manager::LockResource;

/// One content layer's enabled state, by layer id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameLoadoutContent {
    pub item: String,
    pub enabled: bool,
}

/// One plugin list's file, as it was. `None` means the instance had no copy of
/// the list when the profile was saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameLoadoutPluginList {
    pub list: String,
    /// The bytes of the instance's copy of the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contents: Option<Vec<u8>>,
}

/// One INI file's instance copy. `None` means the instance used the game's
/// shared file when the profile was saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameLoadoutIni {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contents: Option<Vec<u8>>,
}

/// One list's load-after rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameLoadoutRules {
    pub list: String,
    pub rules: Vec<crate::game_load_order::LoadAfterRule>,
}

/// The part of a game instance's setup a loadout records.
///
/// Every field except `layer_order` and `save_folder` is required. They were all written by the
/// first version of this record, so a section without one is a record that lost its state, not one
/// that records nothing: applying an empty loadout would turn every managed layer off, clear the
/// lists and switch the instance to the shared saves (MASTER_SPEC §26.10, §32.7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameLoadout {
    pub content: Vec<GameLoadoutContent>,
    /// Content layer order (layer ids, lowest priority first, matching `LayerStack`).
    /// Empty (including loadouts saved before this field existed) leaves the instance's
    /// current layer order untouched. Layers missing from this list keep their relative
    /// place at the end.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layer_order: Vec<String>,
    pub plugin_lists: Vec<GameLoadoutPluginList>,
    pub inis: Vec<GameLoadoutIni>,
    pub rules: Vec<GameLoadoutRules>,
    pub saves: SavesChoice,
    /// The own save folder this loadout uses. `Some(scope)` names a folder under the instance;
    /// `None` with `saves = Own` means the instance's single own folder, adopted from before
    /// loadouts had folders of their own. Unused when `saves = Shared`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_folder: Option<String>,
}

/// The state an apply replaced, kept so the change can be undone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameUndo {
    pub profile: String,
    pub state: GameLoadout,
}

fn instance_dir(ctx: &Ctx, instance_id: &str) -> Result<PathBuf, String> {
    ctx.paths
        .instance_dir(instance_id)
        .map_err(|e| e.to_string())
}

/// The undo point lives in its own folder, because `list_profiles` reads every
/// `.json` file directly in the loadouts folder as a profile.
fn undo_path(instance_dir: &std::path::Path) -> PathBuf {
    loadout::loadouts_dir(instance_dir)
        .join("undo")
        .join("last.json")
}

fn read_optional(path: &std::path::Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Cannot read {}: {e}", path.display())),
    }
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    crate::snapshot::atomic_write_pub(path, bytes)
}

/// Record the setup of `instance_id` as it is now.
pub fn capture(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
) -> Result<GameLoadout, String> {
    let manifest = game_instance::get_manifest(ctx, instance_id).map_err(|e| e.to_string())?;
    let dir = instance_dir(ctx, instance_id)?;

    let mut content = Vec::new();
    let mut layer_order = Vec::new();
    for layer in manifest.layers.layers() {
        if matches!(
            layer.source,
            LayerSource::Content { .. } | LayerSource::InstanceContent { .. }
        ) {
            let id = layer.id.as_str().to_string();
            content.push(GameLoadoutContent {
                item: id.clone(),
                enabled: layer.enabled,
            });
            layer_order.push(id);
        }
    }

    let mut plugin_lists = Vec::new();
    for rule in &definition.load_orders {
        let contents = read_optional(&dir.join(rule.file.as_str()))?;
        plugin_lists.push(GameLoadoutPluginList {
            list: rule.id.clone(),
            contents,
        });
    }

    // Only the instance's own copies are part of a profile. The game's shared file is where a
    // copy is seeded from, not something an apply restores, so capturing never needs the user's
    // Documents folder and a machine without one still gets a complete profile.
    let store = crate::game_ini::store_of(ctx, instance_id).map_err(|e| e.to_string())?;
    let mut inis = Vec::new();
    for mapping in definition
        .user_files
        .iter()
        .filter(|m| m.applies_to_store(&store))
    {
        let instance_path = mapping.instance_path.as_str().to_string();
        let contents = read_optional(&crate::game_ini::join_rel(&dir, &instance_path))?;
        inis.push(GameLoadoutIni {
            file: instance_path,
            contents,
        });
    }

    let mut rules = Vec::new();
    for rule in &definition.load_orders {
        let list = crate::game_load_order::load_after_rules(ctx, instance_id, &rule.id)
            .map_err(|e| e.to_string())?;
        rules.push(GameLoadoutRules {
            list: rule.id.clone(),
            rules: list,
        });
    }

    Ok(GameLoadout {
        content,
        layer_order,
        plugin_lists,
        inis,
        rules,
        saves: manifest.saves,
        save_folder: match manifest.saves {
            SavesChoice::Shared => None,
            SavesChoice::Own => manifest.save_scope.clone(),
        },
    })
}

/// Create a loadout profile from the setup of a game instance.
pub fn create_game_profile(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    name: &str,
) -> Result<LoadoutProfile, String> {
    if name.trim().is_empty() {
        return Err("A loadout profile needs a name".into());
    }
    let mut state = capture(ctx, instance_id, definition)?;
    if state.saves == SavesChoice::Own {
        let dir = instance_dir(ctx, instance_id)?;
        let single_claimed = loadout::list_profiles(&dir)
            .map_err(|e| e.to_string())?
            .profiles
            .iter()
            .any(|profile| {
                profile.name != name
                    && profile.game.as_ref().is_some_and(|game| {
                        game.saves == SavesChoice::Own && game.save_folder.is_none()
                    })
            });
        let store = crate::game_ini::store_of(ctx, instance_id).map_err(|e| e.to_string())?;
        let single_has_saves = crate::game_saves::rule_for(definition, &store)
            .and_then(|rule| crate::game_saves::own_folder(rule, instance_id).ok())
            .is_some_and(|folder| folder_has_saves(&folder));
        state.save_folder = match &state.save_folder {
            // A named folder belongs to the loadout that made it; this one gets its own.
            Some(_) => Some(name.to_string()),
            // The single own folder is adopted by the first own-saves loadout only, and only
            // when it already holds saves the player can see in the game.
            None if single_claimed || !single_has_saves => Some(name.to_string()),
            None => None,
        };
    }
    let enabled_mods = state
        .content
        .iter()
        .filter(|item| item.enabled)
        .map(|item| item.item.clone())
        .collect();
    let profile = LoadoutProfile {
        name: name.to_string(),
        enabled_mods,
        created_at: chrono::Utc::now().to_rfc3339(),
        covers: None,
        items: None,
        game: Some(state),
    };
    loadout::write_profile(&instance_dir(ctx, instance_id)?, &profile)?;
    Ok(profile)
}

/// Write a profile with `state` under `name`. Used by an import, which builds
/// each profile's state from the setup it read rather than from the instance as
/// it stands. An existing profile keeps its `created_at`.
pub fn save_game_profile(
    ctx: &Ctx,
    instance_id: &str,
    name: &str,
    state: GameLoadout,
) -> Result<LoadoutProfile, String> {
    if name.trim().is_empty() {
        return Err("A loadout profile needs a name".into());
    }
    let dir = instance_dir(ctx, instance_id)?;
    let created_at = loadout::read_profile(&dir, name)
        .map(|existing| existing.created_at)
        .unwrap_or_else(|_| chrono::Utc::now().to_rfc3339());
    let enabled_mods = state
        .content
        .iter()
        .filter(|item| item.enabled)
        .map(|item| item.item.clone())
        .collect();
    let profile = LoadoutProfile {
        name: name.to_string(),
        enabled_mods,
        created_at,
        covers: None,
        items: None,
        game: Some(state),
    };
    loadout::write_profile(&dir, &profile)?;
    Ok(profile)
}

/// The changes that [`update_game_profile`] would make, in the order the
/// sections are recorded. Only the content items are compared one by one; each
/// other section is reported as a whole when its bytes or rules differ.
pub fn plan_game_profile_update(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    profile_name: &str,
) -> Result<LoadoutUpdate, String> {
    let dir = instance_dir(ctx, instance_id)?;
    let old = loadout::read_profile(&dir, profile_name)?;
    let old_state = old
        .game
        .as_ref()
        .ok_or_else(|| format!("'{profile_name}' is not a game-instance loadout"))?;
    let current = capture(ctx, instance_id, definition)?;
    Ok(LoadoutUpdate {
        name: old.name,
        changes: diff(old_state, &current),
    })
}

/// Save `profile_name` again so it records the game instance's current setup.
/// The profile's `created_at` stays as it was.
pub fn update_game_profile(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    profile_name: &str,
) -> Result<LoadoutUpdate, String> {
    let dir = instance_dir(ctx, instance_id)?;
    let old = loadout::read_profile(&dir, profile_name)?;
    let old_state = old
        .game
        .as_ref()
        .ok_or_else(|| format!("'{profile_name}' is not a game-instance loadout"))?;
    let mut current = capture(ctx, instance_id, definition)?;
    current.save_folder = old_state.save_folder.clone();
    let changes = diff(old_state, &current);
    let enabled_mods = current
        .content
        .iter()
        .filter(|item| item.enabled)
        .map(|item| item.item.clone())
        .collect();
    let profile = LoadoutProfile {
        name: old.name.clone(),
        enabled_mods,
        created_at: old.created_at,
        covers: None,
        items: None,
        game: Some(current),
    };
    loadout::write_profile(&dir, &profile)?;
    Ok(LoadoutUpdate {
        name: old.name,
        changes,
    })
}

fn item_change(filename: &str, content_type: &str, kind: LoadoutChangeKind) -> LoadoutChange {
    LoadoutChange {
        filename: filename.to_string(),
        content_type: content_type.to_string(),
        kind,
    }
}

fn diff(old: &GameLoadout, new: &GameLoadout) -> Vec<LoadoutChange> {
    let mut changes = Vec::new();

    let old_content: HashMap<&str, bool> = old
        .content
        .iter()
        .map(|item| (item.item.as_str(), item.enabled))
        .collect();
    for item in &new.content {
        match old_content.get(item.item.as_str()) {
            None => changes.push(item_change(
                &item.item,
                "content",
                LoadoutChangeKind::Added {
                    enabled: item.enabled,
                },
            )),
            Some(was) if *was == item.enabled => {}
            Some(true) => changes.push(item_change(
                &item.item,
                "content",
                LoadoutChangeKind::TurnedOff,
            )),
            Some(false) => changes.push(item_change(
                &item.item,
                "content",
                LoadoutChangeKind::TurnedOn,
            )),
        }
    }
    let new_content: HashMap<&str, bool> = new
        .content
        .iter()
        .map(|item| (item.item.as_str(), item.enabled))
        .collect();
    for item in &old.content {
        if !new_content.contains_key(item.item.as_str()) {
            changes.push(item_change(
                &item.item,
                "content",
                LoadoutChangeKind::Removed {
                    enabled: item.enabled,
                },
            ));
        }
    }

    for old_list in &old.plugin_lists {
        let new_list = new.plugin_lists.iter().find(|l| l.list == old_list.list);
        if new_list.map(|l| &l.contents) != Some(&old_list.contents) {
            changes.push(item_change(
                &old_list.list,
                "plugin_list",
                LoadoutChangeKind::Added { enabled: true },
            ));
        }
    }
    for new_list in &new.plugin_lists {
        if !old.plugin_lists.iter().any(|l| l.list == new_list.list) {
            changes.push(item_change(
                &new_list.list,
                "plugin_list",
                LoadoutChangeKind::Added { enabled: true },
            ));
        }
    }

    for old_ini in &old.inis {
        let new_ini = new.inis.iter().find(|i| i.file == old_ini.file);
        if new_ini.map(|i| &i.contents) != Some(&old_ini.contents) {
            changes.push(item_change(
                &old_ini.file,
                "ini",
                LoadoutChangeKind::Added { enabled: true },
            ));
        }
    }
    for new_ini in &new.inis {
        if !old.inis.iter().any(|i| i.file == new_ini.file) {
            changes.push(item_change(
                &new_ini.file,
                "ini",
                LoadoutChangeKind::Added { enabled: true },
            ));
        }
    }

    for old_rules in &old.rules {
        let new_rules = new.rules.iter().find(|r| r.list == old_rules.list);
        if new_rules.map(|r| &r.rules) != Some(&old_rules.rules) {
            changes.push(item_change(
                &old_rules.list,
                "rule",
                LoadoutChangeKind::Added { enabled: true },
            ));
        }
    }

    if old.layer_order != new.layer_order {
        changes.push(item_change(
            "order",
            "layer_order",
            LoadoutChangeKind::Added { enabled: true },
        ));
    }

    if old.saves != new.saves {
        changes.push(item_change(
            "saves",
            "save_choice",
            LoadoutChangeKind::Added { enabled: true },
        ));
    }

    changes
}

/// Apply a game-instance profile: record the undo point, then restore every
/// section the profile holds. Refused while the game runs. `unlisted` is not
/// used for content: a game profile records every content layer, and a layer it
/// does not name is switched off, as a Minecraft profile switches off an
/// unlisted mod.
pub fn apply_game_profile_with_undo(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
    profile_name: &str,
    allow_while_running: bool,
) -> Result<(), LoadoutApplyError> {
    crate::settings::admit_major_action(ctx)
        .map_err(|error| LoadoutApplyError::Profile(error.to_string()))?;
    let dir = instance_dir(ctx, instance_id).map_err(LoadoutApplyError::Profile)?;
    let profile = loadout::read_profile(&dir, profile_name).map_err(LoadoutApplyError::Profile)?;
    let state = profile.game.ok_or_else(|| {
        LoadoutApplyError::Profile(format!("'{profile_name}' is not a game-instance loadout"))
    })?;

    let guard = if allow_while_running {
        InstanceGuard::for_mutation_while_running(ctx, instance_id, "apply_game_loadout")
    } else {
        InstanceGuard::for_mutation(ctx, instance_id, "apply_game_loadout")
    }
    .map_err(|error| LoadoutApplyError::Profile(error.to_string()))?;

    // The same automatic recovery point Minecraft takes before applying a
    // loadout. The instance lock is already held.
    crate::game_snapshot::create_locked(
        ctx,
        instance_id,
        definition,
        Some(crate::loadout::UNDO_SNAPSHOT_LABEL),
        crate::snapshot::SnapshotOrigin::Automatic,
    )
    .map_err(LoadoutApplyError::UndoPoint)?;

    let undo = capture(ctx, instance_id, definition).map_err(LoadoutApplyError::UndoPoint)?;
    let undo = GameUndo {
        profile: profile.name.clone(),
        state: undo,
    };
    let bytes = serde_json::to_vec_pretty(&undo)
        .map_err(|e| LoadoutApplyError::UndoPoint(e.to_string()))?;
    write_atomic(&undo_path(&dir), &bytes).map_err(LoadoutApplyError::UndoPoint)?;

    if let Err(error) = apply_state(ctx, &guard, instance_id, definition, &state) {
        let rollback = apply_state(ctx, &guard, instance_id, definition, &undo.state)
            .map_err(|e| e.to_string());
        return Err(LoadoutApplyError::Apply { error, rollback });
    }
    Ok(())
}

/// Put back the state the last apply replaced, then forget it. An instance
/// with no undo point is an error, not a silent success.
pub fn undo_game_apply(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
) -> Result<String, String> {
    let dir = instance_dir(ctx, instance_id)?;
    let _guard =
        crate::instance_runtime::InstanceGuard::for_mutation(ctx, instance_id, "undo_game_loadout")
            .map_err(|error| error.to_string())?;
    let bytes = fs::read(undo_path(&dir))
        .map_err(|e| format!("No loadout apply to undo for '{instance_id}': {e}"))?;
    let undo: GameUndo =
        serde_json::from_slice(&bytes).map_err(|e| format!("Invalid undo point: {e}"))?;
    apply_state(ctx, &_guard, instance_id, definition, &undo.state)?;
    fs::remove_file(undo_path(&dir)).map_err(|e| format!("Cannot clear the undo point: {e}"))?;
    Ok(undo.profile)
}

fn apply_state(
    ctx: &Ctx,
    guard: &InstanceGuard,
    instance_id: &str,
    definition: &GameDefinition,
    state: &GameLoadout,
) -> Result<(), String> {
    for ini in &state.inis {
        if crate::save_backup::safe_relative(&ini.file).is_none() {
            return Err(format!(
                "the loadout's INI '{}' is not a file inside the instance; nothing was applied",
                ini.file
            ));
        }
    }
    // The caller holds the instance lock. The save choice edits the game INI, so take the same
    // user-files lock every other INI edit takes before touching it.
    let store = crate::game_ini::store_of(ctx, instance_id).map_err(|e| e.to_string())?;
    let _user_files = ctx
        .lock_manager
        .acquire(
            LockResource::GameUserFiles(definition.id.clone(), store.clone()),
            "apply_game_loadout",
        )
        .map_err(|e| e.to_string())?;
    let mut manifest = game_instance::get_manifest(ctx, instance_id).map_err(|e| e.to_string())?;

    let wanted: HashMap<&str, bool> = state
        .content
        .iter()
        .map(|item| (item.item.as_str(), item.enabled))
        .collect();
    let mut layers = manifest.layers.layers().to_vec();
    for layer in &mut layers {
        if matches!(
            layer.source,
            LayerSource::Content { .. } | LayerSource::InstanceContent { .. }
        ) {
            layer.enabled = wanted.get(layer.id.as_str()).copied().unwrap_or(false);
        }
    }
    if !state.layer_order.is_empty() {
        let mut rank: HashMap<&str, usize> = HashMap::with_capacity(state.layer_order.len());
        for (index, id) in state.layer_order.iter().enumerate() {
            rank.entry(id.as_str()).or_insert(index);
        }
        let positions: Vec<usize> = layers
            .iter()
            .enumerate()
            .filter_map(|(idx, layer)| {
                matches!(
                    layer.source,
                    LayerSource::Content { .. } | LayerSource::InstanceContent { .. }
                )
                .then_some(idx)
            })
            .collect();
        let mut ordered: Vec<agora_game_api::Layer> =
            positions.iter().map(|&idx| layers[idx].clone()).collect();
        ordered.sort_by_key(|layer| rank.get(layer.id.as_str()).copied().unwrap_or(usize::MAX));
        for (pos, layer) in positions.into_iter().zip(ordered) {
            layers[pos] = layer;
        }
    }
    manifest.layers = agora_game_api::LayerStack::new(layers).map_err(|e| e.to_string())?;
    manifest.saves = state.saves;
    crate::game_deploy::write_instance_manifest_atomic(ctx, instance_id, &manifest)
        .map_err(|e| e.to_string())?;

    let dir = instance_dir(ctx, instance_id)?;

    for list in &state.plugin_lists {
        let rule = definition
            .load_orders
            .iter()
            .find(|rule| rule.id == list.list)
            .ok_or_else(|| format!("the game has no load order named '{}'", list.list))?;
        let path = dir.join(rule.file.as_str());
        match &list.contents {
            Some(bytes) => write_atomic(&path, bytes)?,
            None => remove_if_present(&path)?,
        }
    }

    for ini in &state.inis {
        let path = dir.join(&ini.file);
        match &ini.contents {
            Some(bytes) => write_atomic(&path, bytes)?,
            None => remove_if_present(&path)?,
        }
    }

    for rules in &state.rules {
        crate::game_load_order::replace_load_after_rules(
            ctx,
            instance_id,
            &rules.list,
            &rules.rules,
        )
        .map_err(|e| e.to_string())?;
    }

    // After the loadout's own INIs are in place, so the save-folder setting is not overwritten.
    // A game without a save-folder setting keeps the recorded choice as it always did.
    if crate::game_saves::rule_for(definition, &store).is_some() {
        let scope = if state.saves == SavesChoice::Own {
            state.save_folder.as_deref()
        } else {
            None
        };
        crate::game_saves::set_choice_locked(
            ctx,
            guard,
            definition,
            &store,
            state.saves,
            true,
            scope,
        )
        .map_err(|e| e.to_string())?;
    }

    Ok(())
}

/// Whether a folder holds anything (the single own save folder has saves to adopt).
fn folder_has_saves(folder: &std::path::Path) -> bool {
    std::fs::read_dir(folder).is_ok_and(|entries| entries.flatten().next().is_some())
}

fn remove_if_present(path: &std::path::Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Cannot remove {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_instance::GameInstanceManifest;
    use agora_game_api::{
        BaseReference, GameId, Layer, LayerId, LoadOrderDefinition, LoadOrderFormat,
        LoadOrderItems, LoadOrderRules, RelPath, RuntimeIdentity, StoreId,
    };

    fn definition() -> GameDefinition {
        GameDefinition {
            long_path_aware: false,
            snapshot: None,
            mo2_game_name: None,
            import_ids: Default::default(),
            session: Default::default(),
            id: GameId::new("test-game").unwrap(),
            extends: None,
            name: "Test Game".into(),
            stores: vec![],
            version_sources: vec![],
            deployment: agora_game_api::DeploymentStrategy::Redirect,
            content_rules: vec![],
            content_layout: None,
            framework_ids: vec![],
            tool_ids: vec![],
            launch: None,
            user_files: vec![agora_game_api::UserFileMapping::new(
                agora_game_api::GamePath::UserData {
                    location: agora_game_api::UserDataLocation::Documents,
                    path: RelPath::new("Test Game/Settings.ini").unwrap(),
                },
                RelPath::new("user/Settings.ini").unwrap(),
                agora_game_api::UserFileStrategy::JournaledSwap,
            )
            .with_stores(vec![StoreId::steam()])],
            save_paths: vec![],
            linked_archive_patterns: vec![],
            declared_writes: vec![],
            excluded_paths: vec![],
            load_orders: vec![LoadOrderDefinition {
                id: "plugins".into(),
                name: "Plugins".into(),
                file: RelPath::new("user/Plugins.txt").unwrap(),
                destination: Default::default(),
                items: LoadOrderItems {
                    folder: RelPath::new("Data").unwrap(),
                    patterns: vec!["*.esp".into()],
                    folders: false,
                },
                format: LoadOrderFormat::Lines {
                    active_prefix: "*".into(),
                    header: vec![],
                },
                rules: LoadOrderRules {
                    kind: "none".into(),
                    entry: None,
                    implicit: Vec::new(),
                    implicit_list_file: None,
                    sorter: None,
                    overlaps: None,
                },
                intro: None,
                item_heading: None,
            }],
            runtime_files: Vec::new(),
            save_location: Vec::new(),
            ini_checks: Vec::new(),
            launch_alternatives: Vec::new(),
            copy_patterns: Vec::new(),
        }
    }

    fn manifest() -> GameInstanceManifest {
        let runtime = RuntimeIdentity {
            game: GameId::new("test-game").unwrap(),
            store: StoreId::steam(),
            version: "1.0.0".into(),
            build: None,
        };
        let mut manifest = GameInstanceManifest::new(
            runtime.game.clone(),
            "test-instance",
            "Test",
            Some(runtime),
            BaseReference::Unpinned {
                install: agora_game_api::InstallId::new("steam:1").unwrap(),
                reason: "test".into(),
            },
        );
        manifest.layers = agora_game_api::LayerStack::new(vec![
            Layer {
                id: LayerId::new("content:a").unwrap(),
                enabled: true,
                mount_path: RelPath::new("Data").unwrap(),
                source_path: RelPath::default(),
                source: LayerSource::Content {
                    content: "a".into(),
                },
                whiteouts: Vec::new(),
                own_copy: false,
            },
            Layer {
                id: LayerId::new("content:b").unwrap(),
                enabled: true,
                mount_path: RelPath::new("Data").unwrap(),
                source_path: RelPath::default(),
                source: LayerSource::Content {
                    content: "b".into(),
                },
                whiteouts: Vec::new(),
                own_copy: false,
            },
        ])
        .unwrap();
        manifest
    }

    struct Setup {
        _tmp: tempfile::TempDir,
        ctx: Ctx,
        dir: PathBuf,
        def: GameDefinition,
    }

    fn setup() -> Setup {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_testing(tmp.path().join("data"));
        crate::db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
        let dir = ctx.paths.instance_dir("test-instance").unwrap();
        fs::create_dir_all(dir.join("user")).unwrap();
        let manifest = manifest();
        crate::game_deploy::write_instance_manifest_atomic(&ctx, "test-instance", &manifest)
            .unwrap();
        fs::write(dir.join("user/Plugins.txt"), b"*A.esp\n*B.esp\n").unwrap();
        fs::write(dir.join("user/Settings.ini"), b"[General]\nValue=1\n").unwrap();
        let def = definition();
        crate::game_load_order::replace_load_after_rules(
            &ctx,
            "test-instance",
            "plugins",
            &[crate::game_load_order::LoadAfterRule {
                item: "B.esp".into(),
                after: "A.esp".into(),
            }],
        )
        .unwrap();
        Setup {
            _tmp: tmp,
            ctx,
            dir,
            def,
        }
    }

    #[test]
    fn create_apply_round_trip_and_undo() {
        let s = setup();
        create_game_profile(&s.ctx, "test-instance", &s.def, "base").unwrap();

        // Change everything the profile covers.
        let mut manifest = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        let mut layers = manifest.layers.layers().to_vec();
        layers[0].enabled = false;
        layers[1].enabled = true;
        manifest.layers = agora_game_api::LayerStack::new(layers).unwrap();
        manifest.saves = SavesChoice::Own;
        crate::game_deploy::write_instance_manifest_atomic(&s.ctx, "test-instance", &manifest)
            .unwrap();
        fs::write(s.dir.join("user/Plugins.txt"), b"*C.esp\n").unwrap();
        fs::write(s.dir.join("user/Settings.ini"), b"[General]\nValue=2\n").unwrap();
        crate::game_load_order::replace_load_after_rules(&s.ctx, "test-instance", "plugins", &[])
            .unwrap();

        apply_game_profile_with_undo(&s.ctx, "test-instance", &s.def, "base", false).unwrap();

        let restored = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        assert!(restored.layers.layers()[0].enabled);
        assert!(restored.layers.layers()[1].enabled);
        assert_eq!(restored.saves, SavesChoice::Shared);
        assert_eq!(
            fs::read(s.dir.join("user/Plugins.txt")).unwrap(),
            b"*A.esp\n*B.esp\n"
        );
        assert_eq!(
            fs::read(s.dir.join("user/Settings.ini")).unwrap(),
            b"[General]\nValue=1\n"
        );
        assert_eq!(
            crate::game_load_order::load_after_rules(&s.ctx, "test-instance", "plugins")
                .unwrap()
                .len(),
            1
        );

        // The undo point brings back the state before the apply.
        undo_game_apply(&s.ctx, "test-instance", &s.def).unwrap();
        let after_undo = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        assert!(!after_undo.layers.layers()[0].enabled);
        assert_eq!(after_undo.saves, SavesChoice::Own);
        assert_eq!(
            fs::read(s.dir.join("user/Plugins.txt")).unwrap(),
            b"*C.esp\n"
        );
        assert_eq!(
            fs::read(s.dir.join("user/Settings.ini")).unwrap(),
            b"[General]\nValue=2\n"
        );
        assert!(
            crate::game_load_order::load_after_rules(&s.ctx, "test-instance", "plugins")
                .unwrap()
                .is_empty()
        );
        assert!(
            undo_game_apply(&s.ctx, "test-instance", &s.def).is_err(),
            "the undo point is used once"
        );
    }

    #[test]
    fn apply_is_refused_while_the_game_runs() {
        let s = setup();
        create_game_profile(&s.ctx, "test-instance", &s.def, "base").unwrap();
        // A session journal whose starting launcher is this still-live process
        // reads as running, the way a launch between the swap and the spawn does.
        let identity = crate::process_identity::capture_self().expect("self identity");
        let journal = crate::game_user_files::with_new_envelope(
            serde_json::json!({
                "game": "test-game",
                "store": "steam",
                "instance_id": "test-instance",
                "created_at": "2026-01-01T00:00:00Z",
                "running_from": s.dir,
                "processes": [],
                "starting_launcher": identity,
                "files": [],
            }),
            &agora_game_api::GameId::new("test-game").unwrap(),
            &agora_game_api::StoreId::steam(),
            crate::game_user_files::SessionState::Swapped,
        )
        .unwrap();
        let path = s.ctx.paths.user_files_journal_path("test-game", "steam");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();

        let error = apply_game_profile_with_undo(&s.ctx, "test-instance", &s.def, "base", false)
            .expect_err("a running game refuses the apply");
        assert!(error.to_string().contains("running"), "{error}");
        assert!(
            !undo_path(&s.dir).exists(),
            "nothing is written when the apply is refused"
        );
    }

    #[test]
    fn update_records_the_current_setup() {
        let s = setup();
        create_game_profile(&s.ctx, "test-instance", &s.def, "base").unwrap();

        let mut manifest = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        let mut layers = manifest.layers.layers().to_vec();
        layers[1].enabled = false;
        manifest.layers = agora_game_api::LayerStack::new(layers).unwrap();
        crate::game_deploy::write_instance_manifest_atomic(&s.ctx, "test-instance", &manifest)
            .unwrap();
        fs::write(s.dir.join("user/Plugins.txt"), b"*A.esp\n").unwrap();

        let planned = plan_game_profile_update(&s.ctx, "test-instance", &s.def, "base").unwrap();
        assert!(!planned.changes.is_empty());

        let done = update_game_profile(&s.ctx, "test-instance", &s.def, "base").unwrap();
        assert_eq!(done.name, "base");
        let profiles = loadout::list_profiles(&s.dir).unwrap().profiles;
        let game = profiles[0].game.as_ref().unwrap();
        assert!(
            !game
                .content
                .iter()
                .find(|c| c.item == "content:b")
                .unwrap()
                .enabled
        );
        assert_eq!(
            game.plugin_lists[0].contents.as_deref(),
            Some(&b"*A.esp\n"[..])
        );

        // A second update with nothing changed reports nothing.
        assert!(update_game_profile(&s.ctx, "test-instance", &s.def, "base")
            .unwrap()
            .changes
            .is_empty());
    }

    #[test]
    fn apply_restores_layer_order_and_undo_reverts_it() {
        let s = setup();
        // Starts with [content:a, content:b].
        create_game_profile(&s.ctx, "test-instance", &s.def, "ab-order").unwrap();

        // Reorder to [content:b, content:a] and add two new layers c and d.
        let mut manifest = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        let mut layers = manifest.layers.layers().to_vec();
        layers.reverse(); // [content:b, content:a]
        for id in ["content:c", "content:d"] {
            layers.push(Layer {
                id: LayerId::new(id).unwrap(),
                enabled: true,
                mount_path: RelPath::new("Data").unwrap(),
                source_path: RelPath::default(),
                source: LayerSource::Content {
                    content: id.strip_prefix("content:").unwrap().into(),
                },
                whiteouts: Vec::new(),
                own_copy: false,
            });
        }
        manifest.layers = agora_game_api::LayerStack::new(layers).unwrap();
        crate::game_deploy::write_instance_manifest_atomic(&s.ctx, "test-instance", &manifest)
            .unwrap();

        // Applying "ab-order" restores [content:a, content:b], with unlisted [content:c, content:d]
        // keeping their relative place at the end.
        apply_game_profile_with_undo(&s.ctx, "test-instance", &s.def, "ab-order", false).unwrap();
        let ids = |m: &GameInstanceManifest| -> Vec<String> {
            m.layers
                .layers()
                .iter()
                .map(|l| l.id.as_str().to_string())
                .collect()
        };
        let restored = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        assert_eq!(
            ids(&restored),
            vec!["content:a", "content:b", "content:c", "content:d"],
            "loadout order is restored and unlisted layers keep their relative place at the end"
        );

        // Undo brings back the previous [content:b, content:a, content:c, content:d] order.
        undo_game_apply(&s.ctx, "test-instance", &s.def).unwrap();
        let after_undo = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        assert_eq!(
            ids(&after_undo),
            vec!["content:b", "content:a", "content:c", "content:d"],
            "undo restores the previous layer order"
        );
    }

    #[test]
    fn legacy_loadout_without_layer_order_leaves_instance_order_unchanged() {
        let s = setup();
        // A profile saved before `layer_order` existed has no such key in JSON.
        let legacy_json = serde_json::json!({
            "name": "legacy",
            "enabled_mods": ["content:a"],
            "created_at": "2026-01-01T00:00:00Z",
            "game": {
                "content": [
                    { "item": "content:a", "enabled": true },
                    { "item": "content:b", "enabled": false }
                ],
                "plugin_lists": [],
                "inis": [],
                "rules": [],
                "saves": "shared"
            }
        });
        let loadouts_dir = loadout::loadouts_dir(&s.dir);
        fs::create_dir_all(&loadouts_dir).unwrap();
        fs::write(
            loadouts_dir.join("legacy.json"),
            serde_json::to_vec_pretty(&legacy_json).unwrap(),
        )
        .unwrap();

        // Reverse instance layers to [content:b, content:a].
        let mut manifest = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        let mut layers = manifest.layers.layers().to_vec();
        layers.reverse();
        manifest.layers = agora_game_api::LayerStack::new(layers).unwrap();
        crate::game_deploy::write_instance_manifest_atomic(&s.ctx, "test-instance", &manifest)
            .unwrap();

        apply_game_profile_with_undo(&s.ctx, "test-instance", &s.def, "legacy", false).unwrap();
        let after = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        let ids: Vec<&str> = after
            .layers
            .layers()
            .iter()
            .map(|l| l.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["content:b", "content:a"],
            "legacy loadout with no recorded order keeps the instance's current order"
        );
        assert!(!after.layers.layers()[0].enabled, "content:b turned off");
        assert!(after.layers.layers()[1].enabled, "content:a kept on");
    }

    #[test]
    fn a_profile_written_before_schema_32_applies_the_same() {
        let s = setup();
        create_game_profile(&s.ctx, "test-instance", &s.def, "base").unwrap();
        // Rewrite the record in the shape code before schema 32 wrote: one game's state, flat,
        // with no `sections` map. This is data from before the slice, read by the code after it.
        let saved = loadout::read_profile(&s.dir, "base").unwrap();
        let legacy = serde_json::json!({
            "name": saved.name,
            "enabled_mods": saved.enabled_mods,
            "created_at": saved.created_at,
            "covers": saved.covers,
            "items": saved.items,
            "game": saved.game,
        });
        let profiles_dir = loadout::loadouts_dir(&s.dir);
        fs::create_dir_all(&profiles_dir).unwrap();
        fs::write(profiles_dir.join("base.json"), legacy.to_string()).unwrap();

        // Change everything the profile covers, then apply the old record.
        let mut manifest = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        let mut layers = manifest.layers.layers().to_vec();
        layers[0].enabled = false;
        manifest.layers = agora_game_api::LayerStack::new(layers).unwrap();
        manifest.saves = SavesChoice::Own;
        crate::game_deploy::write_instance_manifest_atomic(&s.ctx, "test-instance", &manifest)
            .unwrap();
        fs::write(s.dir.join("user/Plugins.txt"), b"*C.esp\n").unwrap();

        apply_game_profile_with_undo(&s.ctx, "test-instance", &s.def, "base", false).unwrap();

        let restored = game_instance::get_manifest(&s.ctx, "test-instance").unwrap();
        assert!(restored.layers.layers()[0].enabled);
        assert_eq!(restored.saves, SavesChoice::Shared);
        assert_eq!(
            fs::read(s.dir.join("user/Plugins.txt")).unwrap(),
            b"*A.esp\n*B.esp\n"
        );
    }
}
