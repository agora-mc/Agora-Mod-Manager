//! The user's own tools for an instance (MASTER_SPEC §26.9).
//!
//! Besides the tools a game package declares, a player may keep a list of programs that ship inside
//! their mods: an executable, a name and optional arguments. The list lives in
//! `<instance>/user_tools.json` as `{ "version": 1, "tools": [UserTool...] }`.
//!
//! A missing file is an empty list. A present file that cannot be read, is malformed, or names
//! another version is an error: the screen says so rather than showing "no tools", and adding a tool
//! refuses to overwrite it.
//!
//! `find_candidates` looks through the instance's enabled mods for `.exe` files and recognises the
//! tools the game declares. It suggests; nothing is added until the person confirms.
//!
//! A tool the game declares needs no entry here: [`detect_known_tools`] finds it in the instance's
//! deployment whenever a mod (or the game) provides its executable, so installing the mod lists the
//! tool and turning the mod off unlists it. [`import_tools`] adds another manager's executables
//! (Mod Organizer 2's list) when an instance is imported.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use agora_game_api::{fold_path_case, GameDefinition, GamePath, ToolDefinition};
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;
use crate::game_deploy::{self, DeployMode, FileSource};
use crate::game_instance::{self, GameInstanceManifest};
use crate::instance_runtime::InstanceGuard;
use crate::lock_manager::LockResource;

const USER_TOOLS_FILE: &str = "user_tools.json";
const USER_TOOLS_VERSION: u32 = 1;
/// The longest a tool's name may be, in characters.
pub const NAME_MAX_CHARS: usize = 80;

/// Executables that are installers rather than tools a player runs from Agora. Everything else is
/// offered; there is no other exclusion.
pub const EXCLUDED_EXE_NAMES: &[&str] = &["uninstall.exe", "unins000.exe"];

#[derive(Debug, thiserror::Error)]
pub enum UserToolError {
    #[error("instance '{0}' not found")]
    InstanceNotFound(String),
    #[error("the game of instance '{0}' is not known here")]
    GameNotFound(String),
    #[error("the user tools file '{path}' cannot be read: {reason}")]
    Unreadable { path: String, reason: String },
    #[error("the user tools file '{path}' is not valid: {reason}")]
    Malformed { path: String, reason: String },
    #[error(
        "the user tools file '{path}' has version {found}, which this Agora does not understand"
    )]
    UnsupportedVersion { path: String, found: u32 },
    #[error("the tool '{0}' is not in this instance's list")]
    NotFound(String),
    #[error("the tool '{exe}' is already in this instance's list")]
    Duplicate { exe: String },
    #[error("{0}")]
    InvalidExe(String),
    #[error("{0}")]
    InvalidName(String),
    #[error(transparent)]
    Deploy(#[from] game_deploy::DeployError),
    #[error(transparent)]
    Content(#[from] crate::content_store::ContentError),
    #[error(transparent)]
    Instance(#[from] game_instance::InstanceError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

/// One tool the user added to an instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserTool {
    /// Generated, stable for the tool's life in the list.
    pub id: String,
    pub name: String,
    /// Game-relative path, with forward slashes.
    pub exe: String,
    pub args: Vec<String>,
    /// The game-declared tool this executable matches, when it is one.
    #[serde(default)]
    pub known_tool_id: Option<String>,
    /// The tool writes a whole mod into a folder instead of files for the game (MASTER_SPEC §26.9).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output_is_mod: bool,
    /// The folder the tool writes its mod into. A relative folder is next to the executable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_folder: Option<String>,
    /// The person said the tool builds files the game reads, so its output is tracked as a build
    /// ("Not built yet", "Rebuild"). Without it the tool is run-only: it simply runs, and anything
    /// it writes is still kept (MASTER_SPEC §26.9).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keeps_output: bool,
}

impl UserTool {
    /// Whether the tool is run-only: neither a build the person tracks nor a mod-output tool.
    pub fn is_run_only(&self) -> bool {
        !self.keeps_output && !self.output_is_mod
    }
}

/// What `add` is given: the user chose the name, path and arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewUserTool {
    pub name: String,
    pub exe: String,
    pub args: Vec<String>,
    pub output_is_mod: bool,
    pub output_folder: Option<String>,
    pub keeps_output: bool,
}

/// Where a candidate's executable comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CandidateSource {
    /// An enabled mod.
    Mod,
    /// The instance's own files: its writable layer.
    InstanceFiles,
    /// The game: its own files, or the path of a program that launches it (a mod may supply that
    /// file, as a script extender's loader does; it is still how the game starts, not a tool).
    Game,
}

/// One executable `find_candidates` found, for the person to confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolCandidate {
    /// Game-relative path, with forward slashes.
    pub exe: String,
    /// The mod that wins this path. Empty when no enabled mod ships it.
    pub mod_id: String,
    pub mod_name: String,
    pub source: CandidateSource,
    pub known_tool_id: Option<String>,
    pub suggested_name: String,
    pub already_added: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct UserToolsFile {
    version: u32,
    tools: Vec<UserTool>,
}

/// The instance's list. A missing file is an empty list; a present file that cannot be read,
/// parsed or understood is an error.
pub fn list(ctx: &Ctx, instance_id: &str) -> Result<Vec<UserTool>, UserToolError> {
    let instance_dir = instance_dir(ctx, instance_id)?;
    get_manifest(ctx, instance_id)?;
    read_file(&instance_dir.join(USER_TOOLS_FILE))
}

fn refuse_during_tool_run(ctx: &Ctx, instance_id: &str) -> Result<(), UserToolError> {
    let resource = LockResource::Instance(instance_id.to_string());
    if ctx
        .lock_manager
        .current_operation(&resource)
        .is_some_and(|operation| operation.starts_with("tool-"))
    {
        return Err(UserToolError::Other(format!(
            "a tool is running for instance '{instance_id}'; wait for it to finish, then try again"
        )));
    }
    Ok(())
}

fn guard_for(
    ctx: &Ctx,
    instance_id: &str,
    operation: &str,
    allow_while_running: bool,
) -> Result<InstanceGuard, UserToolError> {
    if allow_while_running {
        InstanceGuard::for_mutation_while_running(ctx, instance_id, operation)
            .map_err(|error| UserToolError::Other(error.to_string()))
    } else {
        InstanceGuard::for_mutation(ctx, instance_id, operation)
            .map_err(|error| UserToolError::Other(error.to_string()))
    }
}

/// Add a tool to the instance's list.
///
/// `exe` must be a path `find_candidates` returns for this instance right now, a known tool's
/// executable (relative, not traversing, no device name, not from a disabled mod), or an absolute
/// path to an existing `.exe` the user chose outside the game folder (see [`is_absolute_exe`]).
/// The same executable twice is refused.
pub fn add(ctx: &Ctx, instance_id: &str, new: NewUserTool) -> Result<UserTool, UserToolError> {
    add_while_running(ctx, instance_id, new, false)
}

/// [`add`], with the user's explicit answer to a running game.
pub fn add_while_running(
    ctx: &Ctx,
    instance_id: &str,
    new: NewUserTool,
    allow_while_running: bool,
) -> Result<UserTool, UserToolError> {
    refuse_during_tool_run(ctx, instance_id)?;
    let guard = guard_for(ctx, instance_id, "user-tool-add", allow_while_running)?;
    add_locked(ctx, &guard, new)
}

/// [`add`] for a caller that already holds the instance guard.
pub fn add_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    new: NewUserTool,
) -> Result<UserTool, UserToolError> {
    let instance_id = guard.instance_id();
    let definition = definition_of(ctx, instance_id)?;
    let instance_dir = instance_dir(ctx, instance_id)?;
    let path = instance_dir.join(USER_TOOLS_FILE);
    let mut tools = read_file(&path)?;

    let exe = normalise_any_exe(&new.exe)?;
    let candidates = find_candidates(ctx, instance_id, &definition)?;
    let matched = candidates
        .iter()
        .find(|candidate| fold_path_case(&candidate.exe) == fold_path_case(&exe));
    if matched.is_none() && !is_absolute_path(&exe) {
        return Err(UserToolError::InvalidExe(format!(
            "'{exe}' is not an executable this instance's deployment provides from an enabled mod or the game's files"
        )));
    }
    let canonical = matched.map(|m| m.exe.clone()).unwrap_or(exe);
    if tools
        .iter()
        .any(|tool| fold_path_case(&tool.exe) == fold_path_case(&canonical))
    {
        return Err(UserToolError::Duplicate { exe: canonical });
    }

    let name = new.name.trim().to_string();
    if name.is_empty() {
        return Err(UserToolError::InvalidName(
            "a tool needs a name".to_string(),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(UserToolError::InvalidName(
            "a tool's name cannot contain control characters such as a line break or a tab"
                .to_string(),
        ));
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(UserToolError::InvalidName(format!(
            "a tool's name can be at most {NAME_MAX_CHARS} characters"
        )));
    }

    let (output_is_mod, output_folder) = normalise_output(new.output_is_mod, new.output_folder)?;
    let known_tool_id = matched.and_then(|m| m.known_tool_id.clone());

    let tool = UserTool {
        id: new_user_tool_id(),
        name,
        exe: canonical,
        args: new.args,
        known_tool_id,
        output_is_mod,
        output_folder,
        keeps_output: new.keeps_output,
    };
    tools.push(tool.clone());
    write_file(
        &path,
        &UserToolsFile {
            version: USER_TOOLS_VERSION,
            tools,
        },
    )?;
    Ok(tool)
}

/// Remove a tool from the instance's list. Only the list is edited; no file is deleted.
pub fn remove(ctx: &Ctx, instance_id: &str, id: &str) -> Result<Vec<UserTool>, UserToolError> {
    remove_while_running(ctx, instance_id, id, false)
}

/// [`remove`], with the user's explicit answer to a running game.
pub fn remove_while_running(
    ctx: &Ctx,
    instance_id: &str,
    id: &str,
    allow_while_running: bool,
) -> Result<Vec<UserTool>, UserToolError> {
    refuse_during_tool_run(ctx, instance_id)?;
    let guard = guard_for(ctx, instance_id, "user-tool-remove", allow_while_running)?;
    remove_locked(ctx, &guard, id)
}

/// [`remove`] for a caller that already holds the instance guard.
pub fn remove_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    id: &str,
) -> Result<Vec<UserTool>, UserToolError> {
    let instance_id = guard.instance_id();
    let instance_dir = instance_dir(ctx, instance_id)?;
    let path = instance_dir.join(USER_TOOLS_FILE);
    let mut tools = read_file(&path)?;
    let before = tools.len();
    tools.retain(|tool| tool.id != id);
    if tools.len() == before {
        return Err(UserToolError::NotFound(id.to_string()));
    }
    write_file(
        &path,
        &UserToolsFile {
            version: USER_TOOLS_VERSION,
            tools: tools.clone(),
        },
    )?;
    Ok(tools)
}

/// Every `.exe` in the files of the instance's enabled mods and its writable layer, plus the
/// game-declared tools whose executable the deployment provides.
///
/// A path held by several enabled mods is one row, for the mod the deployment lets win it. A tool
/// the game declares is recognised by the file name of its executable (the last path segment),
/// compared case-insensitively. The two installer names in [`EXCLUDED_EXE_NAMES`] are left out.
pub fn find_candidates(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
) -> Result<Vec<ToolCandidate>, UserToolError> {
    let plan = game_deploy::plan(ctx, instance_id, definition, DeployMode::Links)?;
    let known = known_tools(ctx, definition);
    let mut added: Vec<String> = list(ctx, instance_id)?
        .into_iter()
        .map(|tool| fold_path_case(&tool.exe))
        .collect();
    added.sort();
    let is_added = |exe: &str| added.binary_search(&fold_path_case(exe)).is_ok();

    let game_programs = game_program_paths(definition);
    let mut rows: BTreeMap<String, ToolCandidate> = BTreeMap::new();
    // A mod can ship many programs, and reading its record is the slow part of this.
    let mut mod_names: HashMap<&str, String> = HashMap::new();
    for file in &plan.files {
        let path = file.path.as_str();
        let Some(base) = file_name(path) else {
            continue;
        };
        if !fold_path_case(base).ends_with(".exe") {
            continue;
        }
        if is_excluded_exe(base) {
            continue;
        }
        let lower = fold_path_case(path);
        if rows.contains_key(&lower) {
            continue;
        }
        let (mod_id, mod_name, source) = match &file.source {
            FileSource::Content { item_id, .. } => {
                let name = match mod_names.get(item_id.as_str()) {
                    Some(name) => name.clone(),
                    None => {
                        let name = crate::content_store::get_item(ctx, item_id)?.name;
                        mod_names.insert(item_id, name.clone());
                        name
                    }
                };
                (item_id.clone(), name, CandidateSource::Mod)
            }
            FileSource::Writable { .. } | FileSource::Override { .. } => {
                (String::new(), String::new(), CandidateSource::InstanceFiles)
            }
            FileSource::Base { .. } | FileSource::Generated { .. } => continue,
        };
        let source = if game_programs.contains(&lower) {
            CandidateSource::Game
        } else {
            source
        };
        let added = is_added(path);
        rows.insert(
            lower,
            candidate_row(path, base, mod_id, mod_name, source, &known, added),
        );
    }

    // A known tool's executable is also a candidate when the deployment provides it from a source
    // that is not an enabled mod (for example the game's own files).
    for tool in &known {
        if rows
            .keys()
            .any(|key| fold_path_case(key) == fold_path_case(&tool.exe))
        {
            continue;
        }
        let provided = plan
            .files
            .iter()
            .any(|file| fold_path_case(file.path.as_str()) == fold_path_case(&tool.exe));
        if !provided {
            continue;
        }
        rows.insert(
            fold_path_case(&tool.exe),
            candidate_row(
                &tool.exe,
                file_name(&tool.exe).unwrap_or(tool.exe.as_str()),
                String::new(),
                String::new(),
                CandidateSource::Game,
                &known,
                is_added(&tool.exe),
            ),
        );
    }

    Ok(rows.into_values().collect())
}

/// Where a tool the game declares was found in an instance's deployment (MASTER_SPEC §26.9).
///
/// A declared tool is installed when a file of the deployment has its executable's file name. The
/// match ignores case and folder depth, so a tool a mod ships one folder deeper than the package
/// expects is still found, and runs from where it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundTool {
    /// The executable's game-relative path, with forward slashes, as the deployment has it.
    pub exe: String,
    /// The mod that provides it. Empty when it is one of the game's own files.
    pub mod_id: String,
    pub mod_name: String,
    /// The executable is where the game's package declares it.
    pub at_declared_path: bool,
}

/// The tools the game declares that the instance's deployment provides, by tool id.
///
/// Every file the deployment shows counts except a tool's own generated output and the game's own
/// writes: a mod, the game's files and the instance's overrides. When the file name is found in
/// several places, the copy from the highest-priority layer is the one the tool runs from; between
/// two copies in the same layer, the one at the declared path wins.
pub fn detect_known_tools(
    ctx: &Ctx,
    definition: &GameDefinition,
    manifest: &GameInstanceManifest,
    plan: &game_deploy::DeploymentPlan,
) -> Result<BTreeMap<String, FoundTool>, UserToolError> {
    let known = known_tools(ctx, definition);
    if known.is_empty() {
        return Ok(BTreeMap::new());
    }
    // The stack's order is lowest priority first; the base sits below every layer and the
    // instance's overrides above them.
    let rank_of = |layer_id: &str| -> usize {
        match layer_id {
            "base" => 0,
            "overrides" => usize::MAX,
            other => manifest
                .layers
                .layers()
                .iter()
                .position(|layer| layer.id.as_str() == other)
                .map_or(0, |index| index + 1),
        }
    };
    // Where a tool's exe can come from: a file of a mod or of the base. A tool's output or the
    // game's own writes never provide a tool, but a copy there does not take it away either: the
    // mod's file it covers still counts (2026-12-08, Ubuntu: a copy of Pandora's exe in the
    // writable layer made Pandora look removed while its mod was on).
    let covered: HashSet<String> = plan
        .files
        .iter()
        .filter(|file| {
            matches!(
                file.source,
                FileSource::Generated { .. } | FileSource::Writable { .. }
            )
        })
        .map(|file| fold_path_case(file.path.as_str()))
        .collect();
    let content_of = |layer_id: &str| -> Option<&str> {
        manifest
            .layers
            .layers()
            .iter()
            .find(|layer| layer.id.as_str() == layer_id)
            .and_then(|layer| match &layer.source {
                agora_game_api::LayerSource::Content { content } => Some(content.as_str()),
                _ => None,
            })
    };
    // (path, layer, the mod's content id when the layer is a mod)
    let mut sources: Vec<(&str, &str, Option<&str>)> = Vec::new();
    for file in &plan.files {
        if covered.contains(&fold_path_case(file.path.as_str())) {
            continue;
        }
        let item = match &file.source {
            FileSource::Content { item_id, .. } => Some(item_id.as_str()),
            _ => None,
        };
        sources.push((file.path.as_str(), file.layer_id.as_str(), item));
    }
    for covered_file in &plan.overrides {
        if !covered.contains(&fold_path_case(covered_file.path.as_str())) {
            continue;
        }
        // The highest layer under the copy that is a mod, the base, or the instance's overrides.
        if let Some(layer) = covered_file.hidden.iter().rev().find(|id| {
            id.as_str() == "base" || id.as_str() == "overrides" || content_of(id).is_some()
        }) {
            sources.push((
                covered_file.path.as_str(),
                layer.as_str(),
                content_of(layer),
            ));
        }
    }
    let mut found: BTreeMap<String, FoundTool> = BTreeMap::new();
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    for tool in &known {
        let declared_folded = fold_path_case(&tool.exe);
        let mut best: Option<(usize, bool, &str, Option<&str>)> = None;
        for &(path, layer_id, item) in &sources {
            if !file_name(path).is_some_and(|name| tool.answers_to(name)) {
                continue;
            }
            let rank = rank_of(layer_id);
            let exact = fold_path_case(path) == declared_folded;
            let better = match &best {
                None => true,
                Some((best_rank, best_exact, best_path, _)) => {
                    (rank, exact) > (*best_rank, *best_exact)
                        || ((rank, exact) == (*best_rank, *best_exact)
                            && fold_path_case(path) < fold_path_case(best_path))
                }
            };
            if better {
                best = Some((rank, exact, path, item));
            }
        }
        let Some((_, exact, path, item)) = best else {
            continue;
        };
        let (mod_id, mod_name) = match item {
            Some(item_id) => {
                let name = match names.get(item_id) {
                    Some(name) => name.clone(),
                    None => {
                        let name = crate::content_store::get_item(ctx, item_id)?.name;
                        names.insert(item_id.to_string(), name.clone());
                        name
                    }
                };
                (item_id.to_string(), name)
            }
            None => (String::new(), String::new()),
        };
        found.insert(
            tool.id.clone(),
            FoundTool {
                exe: path.to_string(),
                mod_id,
                mod_name,
                at_declared_path: exact,
            },
        );
    }
    Ok(found)
}

/// [`detect_known_tools`] for an instance, planning its deployment. An instance that is not pinned
/// to a base has no deployment, so nothing is installed in it.
pub fn installed_known_tools(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
) -> Result<BTreeMap<String, FoundTool>, UserToolError> {
    let manifest = get_manifest(ctx, instance_id)?;
    let plan = match game_deploy::plan(ctx, instance_id, definition, DeployMode::Links) {
        Ok(plan) => plan,
        Err(game_deploy::DeployError::UnpinnedInstance(_)) => return Ok(BTreeMap::new()),
        Err(other) => return Err(other.into()),
    };
    detect_known_tools(ctx, definition, &manifest, &plan)
}

/// The instance's own tools, each with whether its executable is there now: a game-relative one
/// must be in the deployment (its mod may have been turned off or removed), an absolute one must
/// exist. The deployment is planned only when a tool needs it. A tool is never dropped from the
/// list for being missing; the person removes it.
pub fn list_with_presence(
    ctx: &Ctx,
    instance_id: &str,
    definition: &GameDefinition,
) -> Result<Vec<(UserTool, bool)>, UserToolError> {
    let tools = list(ctx, instance_id)?;
    let needs_plan = tools.iter().any(|tool| !is_absolute_path(&tool.exe));
    let provided: Option<Vec<String>> = if needs_plan {
        match game_deploy::plan(ctx, instance_id, definition, DeployMode::Links) {
            Ok(plan) => {
                let mut paths: Vec<String> = plan
                    .files
                    .iter()
                    .map(|file| fold_path_case(file.path.as_str()))
                    .collect();
                paths.sort();
                Some(paths)
            }
            // No deployment to look in: say nothing is missing rather than everything.
            Err(game_deploy::DeployError::UnpinnedInstance(_)) => None,
            Err(other) => return Err(other.into()),
        }
    } else {
        None
    };
    Ok(tools
        .into_iter()
        .map(|tool| {
            let present = if is_absolute_path(&tool.exe) {
                Path::new(&tool.exe).is_file()
            } else {
                provided
                    .as_ref()
                    .is_none_or(|paths| paths.binary_search(&fold_path_case(&tool.exe)).is_ok())
            };
            (tool, present)
        })
        .collect())
}

/// One tool an import offers the list, with the reason it was left out when it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportedTool {
    Added(UserTool),
    /// The game declares this tool and the deployment provides it, so it is listed already.
    AlreadyDetected {
        name: String,
    },
    /// The same executable is in the list already.
    AlreadyListed {
        name: String,
    },
    Skipped {
        name: String,
        reason: String,
    },
}

/// Add tools another manager listed (Mod Organizer 2's executables) to the instance's list, under
/// the same rules as [`add`]: a game-relative executable must be provided by an enabled mod or the
/// game's files, and an absolute one must be an existing `.exe`. A tool the game declares and the
/// deployment provides is already listed, so it is not added twice; neither is an executable the
/// list has. Each entry gets its own answer; one that cannot be added does not stop the rest.
pub fn import_tools(
    ctx: &Ctx,
    instance_id: &str,
    entries: Vec<NewUserTool>,
) -> Result<Vec<ImportedTool>, UserToolError> {
    import_tools_while_running(ctx, instance_id, entries, false)
}

/// [`import_tools`], with the user's explicit answer to a running game.
pub fn import_tools_while_running(
    ctx: &Ctx,
    instance_id: &str,
    entries: Vec<NewUserTool>,
    allow_while_running: bool,
) -> Result<Vec<ImportedTool>, UserToolError> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let guard = guard_for(ctx, instance_id, "user-tool-import", allow_while_running)?;
    import_tools_locked(ctx, &guard, entries)
}

/// [`import_tools`] for a caller that already holds the instance guard.
pub fn import_tools_locked(
    ctx: &Ctx,
    guard: &InstanceGuard,
    entries: Vec<NewUserTool>,
) -> Result<Vec<ImportedTool>, UserToolError> {
    let instance_id = guard.instance_id();
    let definition = definition_of(ctx, instance_id)?;
    let path = instance_dir(ctx, instance_id)?.join(USER_TOOLS_FILE);
    let mut tools = read_file(&path)?;
    let candidates = find_candidates(ctx, instance_id, &definition)?;
    let detected = installed_known_tools(ctx, instance_id, &definition)?;

    let mut answers = Vec::with_capacity(entries.len());
    for entry in entries {
        let name = clean_name(&entry.name, &entry.exe);
        let exe = match normalise_any_exe(&entry.exe) {
            Ok(exe) => exe,
            Err(error) => {
                answers.push(ImportedTool::Skipped {
                    name,
                    reason: error.to_string(),
                });
                continue;
            }
        };
        let matched = candidates
            .iter()
            .find(|candidate| fold_path_case(&candidate.exe) == fold_path_case(&exe));
        if let Some(known) = matched.and_then(|m| m.known_tool_id.as_deref()) {
            if detected.contains_key(known) {
                answers.push(ImportedTool::AlreadyDetected { name });
                continue;
            }
        }
        if matched.is_none() && !is_absolute_path(&exe) {
            answers.push(ImportedTool::Skipped {
                name,
                reason: format!(
                    "'{exe}' is not in this instance: the mod that has it is off or was not imported"
                ),
            });
            continue;
        }
        let canonical = matched.map(|m| m.exe.clone()).unwrap_or(exe);
        if tools
            .iter()
            .any(|tool| fold_path_case(&tool.exe) == fold_path_case(&canonical))
        {
            answers.push(ImportedTool::AlreadyListed { name });
            continue;
        }
        let (output_is_mod, output_folder) =
            match normalise_output(entry.output_is_mod, entry.output_folder) {
                Ok(output) => output,
                Err(error) => {
                    answers.push(ImportedTool::Skipped {
                        name,
                        reason: error.to_string(),
                    });
                    continue;
                }
            };
        let tool = UserTool {
            id: new_user_tool_id(),
            name,
            exe: canonical,
            args: entry.args,
            known_tool_id: matched.and_then(|m| m.known_tool_id.clone()),
            output_is_mod,
            output_folder,
            keeps_output: entry.keeps_output,
        };
        tools.push(tool.clone());
        answers.push(ImportedTool::Added(tool));
    }
    if answers
        .iter()
        .any(|answer| matches!(answer, ImportedTool::Added(_)))
    {
        write_file(
            &path,
            &UserToolsFile {
                version: USER_TOOLS_VERSION,
                tools,
            },
        )?;
    }
    Ok(answers)
}

/// A name an import can use: without control characters, trimmed, at most [`NAME_MAX_CHARS`], and
/// the executable's stem when the other manager gave none.
fn clean_name(raw: &str, exe: &str) -> String {
    let name: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(NAME_MAX_CHARS)
        .collect();
    if !name.trim().is_empty() {
        return name.trim().to_string();
    }
    let path = exe.replace('\\', "/");
    let stem: String = exe_stem(file_name(&path).unwrap_or("Tool"))
        .chars()
        .filter(|c| !c.is_control())
        .take(NAME_MAX_CHARS)
        .collect();
    if stem.trim().is_empty() {
        "Tool".to_string()
    } else {
        stem.trim().to_string()
    }
}

struct KnownTool {
    id: String,
    name: String,
    /// The executable's game-relative path, with forward slashes.
    exe: String,
    /// Every file name the executable goes by, folded: the declared path's own, then the
    /// package's `executable_names`.
    names: Vec<String>,
}

impl KnownTool {
    fn answers_to(&self, file_name: &str) -> bool {
        let folded = fold_path_case(file_name);
        self.names.contains(&folded)
    }
}

fn known_tools(ctx: &Ctx, definition: &GameDefinition) -> Vec<KnownTool> {
    definition
        .tool_ids
        .iter()
        .filter_map(|id| {
            let tool: ToolDefinition = ctx.games.tool(&definition.id, id)?.clone();
            let GamePath::Runtime { path } = &tool.launch.executable else {
                return None;
            };
            let exe = path.as_str().to_string();
            let names = file_name(&exe)
                .into_iter()
                .map(str::to_string)
                .chain(tool.executable_names.iter().cloned())
                .map(|name| fold_path_case(name.trim()))
                .filter(|name| !name.is_empty())
                .collect();
            Some(KnownTool {
                id: id.to_string(),
                name: tool.name,
                exe,
                names,
            })
        })
        .collect()
}

/// Match an external executable for tool-specific instructions without treating it as installed.
pub(crate) fn known_external_tool(
    ctx: &Ctx,
    definition: &GameDefinition,
    exe: &str,
) -> Option<String> {
    let path = exe.replace('\\', "/");
    let name = file_name(&path)?;
    known_tools(ctx, definition)
        .into_iter()
        .find(|tool| tool.answers_to(name))
        .map(|tool| tool.id)
}

/// The folded game-relative paths of the programs that launch the game.
fn game_program_paths(definition: &GameDefinition) -> HashSet<String> {
    definition
        .launch
        .iter()
        .map(|recipe| &recipe.executable)
        .chain(
            definition
                .launch_alternatives
                .iter()
                .map(|alternative| &alternative.executable),
        )
        .filter_map(|executable| match executable {
            GamePath::Runtime { path } => Some(fold_path_case(path.as_str())),
            _ => None,
        })
        .collect()
}

fn candidate_row(
    exe: &str,
    base: &str,
    mod_id: String,
    mod_name: String,
    source: CandidateSource,
    known: &[KnownTool],
    already_added: bool,
) -> ToolCandidate {
    let known_tool = known
        .iter()
        .find(|tool| fold_path_case(&tool.exe) == fold_path_case(exe) || tool.answers_to(base));
    ToolCandidate {
        exe: exe.to_string(),
        mod_id,
        mod_name,
        source,
        known_tool_id: known_tool.map(|tool| tool.id.clone()),
        suggested_name: known_tool
            .map(|tool| tool.name.clone())
            .unwrap_or_else(|| exe_stem(base)),
        already_added,
    }
}

/// The file's stem, without its `.exe`, for a name suggestion.
fn exe_stem(base: &str) -> String {
    if fold_path_case(base).ends_with(".exe") {
        // ".exe" is four ASCII bytes in the original too, so this is a char boundary.
        base.get(..base.len() - 4).unwrap_or(base).to_string()
    } else {
        base.to_string()
    }
}

fn is_excluded_exe(base: &str) -> bool {
    EXCLUDED_EXE_NAMES
        .iter()
        .any(|name| fold_path_case(base) == fold_path_case(name))
}

fn file_name(path: &str) -> Option<&str> {
    path.rsplit('/').find(|segment| !segment.is_empty())
}

fn instance_dir(ctx: &Ctx, instance_id: &str) -> Result<std::path::PathBuf, UserToolError> {
    ctx.paths
        .instance_dir(instance_id)
        .map_err(|e| UserToolError::Other(e.to_string()))
}

fn get_manifest(ctx: &Ctx, instance_id: &str) -> Result<GameInstanceManifest, UserToolError> {
    game_instance::get_manifest(ctx, instance_id).map_err(|e| match e {
        game_instance::InstanceError::NotFound(id) => UserToolError::InstanceNotFound(id),
        other => UserToolError::Instance(other),
    })
}

fn definition_of(ctx: &Ctx, instance_id: &str) -> Result<GameDefinition, UserToolError> {
    let manifest = get_manifest(ctx, instance_id)?;
    ctx.games
        .game(&manifest.game)
        .cloned()
        .ok_or_else(|| UserToolError::GameNotFound(instance_id.to_string()))
}

fn read_file(path: &Path) -> Result<Vec<UserTool>, UserToolError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path).map_err(|error| UserToolError::Unreadable {
        path: path.display().to_string(),
        reason: error.to_string(),
    })?;
    let file: UserToolsFile =
        serde_json::from_str(&text).map_err(|error| UserToolError::Malformed {
            path: path.display().to_string(),
            reason: error.to_string(),
        })?;
    if file.version != USER_TOOLS_VERSION {
        return Err(UserToolError::UnsupportedVersion {
            path: path.display().to_string(),
            found: file.version,
        });
    }
    Ok(file.tools)
}

fn write_file(path: &Path, file: &UserToolsFile) -> Result<(), UserToolError> {
    let parent = path
        .parent()
        .ok_or_else(|| UserToolError::Other("the user tools file has no folder".to_string()))?;
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{USER_TOOLS_FILE}.{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let mut bytes = serde_json::to_vec_pretty(file)?;
    bytes.push(b'\n');
    if let Err(error) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error.into());
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error.into());
    }
    Ok(())
}

fn new_user_tool_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

/// Normalise a path the way the store writes it, and refuse anything that cannot safely name an
/// executable inside the game folder.
fn normalise_exe(raw: &str) -> Result<String, UserToolError> {
    if raw.trim().is_empty() {
        return Err(UserToolError::InvalidExe(
            "a tool needs an executable".to_string(),
        ));
    }
    let path = raw.replace('\\', "/");
    if path.trim().is_empty() {
        return Err(UserToolError::InvalidExe(
            "a tool needs an executable".to_string(),
        ));
    }
    if path.starts_with('/')
        || path.contains(':')
        || path.starts_with("//")
        || Path::new(&path).is_absolute()
    {
        return Err(UserToolError::InvalidExe(format!(
            "'{raw}' is not a path inside the game folder"
        )));
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return Err(UserToolError::InvalidExe(format!(
            "'{raw}' has an empty path segment"
        )));
    }
    for segment in &segments {
        if *segment == "." || *segment == ".." {
            return Err(UserToolError::InvalidExe(format!(
                "'{raw}' cannot leave the game folder"
            )));
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(UserToolError::InvalidExe(format!(
                "'{raw}' has a segment ending in a dot or a space"
            )));
        }
        let stem = segment
            .split_once('.')
            .map(|(stem, _)| stem)
            .unwrap_or(segment);
        if is_device_name(stem) {
            return Err(UserToolError::InvalidExe(format!("'{raw}' names a device")));
        }
    }
    let base = segments.last().copied().unwrap_or_default();
    if !fold_path_case(base).ends_with(".exe") || fold_path_case(base) == ".exe" {
        return Err(UserToolError::InvalidExe(format!(
            "'{raw}' is not an .exe file"
        )));
    }
    Ok(path)
}

/// A relative path the deployment provides, or an absolute `.exe` the user chose (MASTER_SPEC
/// §26.9). An absolute path is only accepted when it names an existing `.exe` file and has no
/// control characters, so the run cannot be pointed at anything else.
fn normalise_any_exe(raw: &str) -> Result<String, UserToolError> {
    if raw.chars().any(char::is_control) {
        return Err(UserToolError::InvalidExe(
            "an executable cannot contain control characters".to_string(),
        ));
    }
    if !is_absolute_path(raw) {
        return normalise_exe(raw);
    }
    let path = raw.replace('\\', "/");
    let path = path.trim();
    if path.is_empty() {
        return Err(UserToolError::InvalidExe(
            "a tool needs an executable".to_string(),
        ));
    }
    let base = path.rsplit('/').find(|segment| !segment.is_empty());
    let Some(base) = base else {
        return Err(UserToolError::InvalidExe(format!(
            "'{raw}' does not name a file"
        )));
    };
    if !base.to_ascii_lowercase().ends_with(".exe") || base.eq_ignore_ascii_case(".exe") {
        return Err(UserToolError::InvalidExe(format!(
            "'{raw}' is not an .exe file"
        )));
    }
    if base.ends_with('.') || base.ends_with(' ') {
        return Err(UserToolError::InvalidExe(format!(
            "'{raw}' has a file name ending in a dot or a space"
        )));
    }
    let stem = base.split_once('.').map(|(stem, _)| stem).unwrap_or(base);
    if is_device_name(stem) {
        return Err(UserToolError::InvalidExe(format!("'{raw}' names a device")));
    }
    let file = Path::new(&path);
    if !file.is_absolute() {
        return Err(UserToolError::InvalidExe(format!(
            "'{raw}' is not an absolute path"
        )));
    }
    match std::fs::metadata(file) {
        Ok(meta) if meta.is_file() => {}
        _ => {
            return Err(UserToolError::InvalidExe(format!(
                "'{raw}' is not an existing .exe file"
            )))
        }
    }
    Ok(path.to_string())
}

/// Whether a stored executable is an absolute path outside the game folder. Read when a tool runs,
/// so a saved list written by hand is judged by the same rule as `add`.
pub fn is_absolute_exe(exe: &str) -> bool {
    is_absolute_path(exe)
}

fn is_absolute_path(raw: &str) -> bool {
    let path = raw.replace('\\', "/");
    let path = path.trim();
    let bytes = path.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || path.starts_with('/')
}

/// The output choice a user tool made. A mod-output tool needs a folder; a relative folder is next
/// to the executable, so it is stored as given.
fn normalise_output(
    is_mod: bool,
    folder: Option<String>,
) -> Result<(bool, Option<String>), UserToolError> {
    if !is_mod {
        return Ok((false, None));
    }
    let folder = folder.unwrap_or_default().trim().replace('\\', "/");
    if folder.is_empty() {
        return Err(UserToolError::InvalidExe(
            "a tool whose output is a mod needs an output folder".to_string(),
        ));
    }
    if folder.chars().any(char::is_control) {
        return Err(UserToolError::InvalidExe(
            "an output folder cannot contain control characters".to_string(),
        ));
    }
    Ok((true, Some(folder)))
}

fn is_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let digits = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"));
    matches!(
        digits,
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
    )
}
