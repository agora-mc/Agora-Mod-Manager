//! Desktop shim for dependency resolution.
//!
//! Re-exports all types and functions from `agora_core::dependency_ops`. The
//! JAR metadata parser has been deduplicated to `agora_game_minecraft::jar_metadata`;
//! callers use `agora_game_minecraft::jar_metadata::parse_jar_metadata` directly.

use agora_core::dependency_ops::JarDeps;

// ---------------------------------------------------------------------------
// 1. Re-export all public types from core
// ---------------------------------------------------------------------------

pub use agora_core::dependency_ops::{
    AliasMap, DepCandidate, DepConflict, DepSource, DependencyEdge, DependentInfo, DisablePlan,
    IncompatibilityDecl, IncompatibilitySource, InstallPlan, RemovalPlan, Requirement,
    ResolvedInstallDeps,
};

// ---------------------------------------------------------------------------
// 2. Re-export core functions that callers reference
// ---------------------------------------------------------------------------

pub use agora_core::dependency_ops::{
    build_dependency_graph, build_dependency_graph_with_aliases, build_disable_plan_with_aliases,
    build_install_plan_with_aliases, build_removal_plan_with_aliases, detect_source_disagreement,
    find_dependents, find_dependents_with_aliases, resolve_install_deps,
    resolve_install_deps_with_aliases,
};

// ---------------------------------------------------------------------------
// 3. Desktop-specific wrappers preserving original signatures
// ---------------------------------------------------------------------------

/// Build a disable plan for a target mod.
///
/// Preserves the original signature used by `commands::get_disable_plan`.
pub fn build_disable_plan(
    installed: &[crate::models::InstalledMod],
    target: &crate::models::InstalledMod,
) -> DisablePlan {
    agora_core::dependency_ops::build_disable_plan(installed, target)
}

/// Build a removal plan for a target mod.
///
/// Preserves the original signature used by `commands::get_removal_plan`.
pub fn build_removal_plan(
    installed: &[crate::models::InstalledMod],
    target: &crate::models::InstalledMod,
) -> RemovalPlan {
    agora_core::dependency_ops::build_removal_plan(installed, target)
}

/// Build an install plan for a target mod.
///
/// Delegates directly to `agora_core::dependency_ops::build_install_plan`.
/// Callers pass `agora_core::dependency_ops::JarDeps` (from
/// `agora_game_minecraft::jar_metadata::parse_jar_metadata`) directly.
pub fn build_install_plan(
    target_manifest_deps: Option<crate::registry::ManifestDeps>,
    target_jar_deps: &JarDeps,
    installed: &[crate::models::InstalledMod],
    loader: &str,
    loader_version: &str,
    on_disk: &std::collections::HashSet<String>,
) -> InstallPlan {
    agora_core::dependency_ops::build_install_plan(
        target_manifest_deps,
        target_jar_deps,
        installed,
        loader,
        loader_version,
        on_disk,
    )
}

/// Refresh dependency identity metadata from the physical JARs of an instance.
///
/// The work, and its on-disk cache, live in
/// `agora_game_minecraft::dependency_service::refresh_installed_jar_metadata`; this only
/// resolves the instance directory from the Tauri app handle.
pub fn refresh_installed_jar_metadata<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    instance_id: &str,
    installed: &mut [crate::models::InstalledMod],
) -> crate::error::LauncherResult<()> {
    let instance_dir = crate::paths::instance_dir(app, instance_id)
        .map_err(|_| crate::error::LauncherError::InstanceCreateFailed)?;
    agora_game_minecraft::dependency_service::refresh_installed_jar_metadata(
        &instance_dir,
        installed,
    )
}

/// Read the whole installed-content dependency graph for an instance.
///
/// Read-only, and one call rather than one per mod — a UI that draws
/// relationships needs every edge at once, and `get_disable_plan` answers only
/// "who needs THIS one". Edges are filename-to-filename because that is the
/// identifier the content list already carries.
#[tauri::command]
pub async fn get_dependency_graph(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: String,
) -> crate::error::LauncherResult<Vec<DependencyEdge>> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::dependency_service::DependencyService::new(ctx).graph(&instance_id)
    })
    .await
    .map_err(|_| crate::error::LauncherError::LocalStateFailed)?
}

/// Mods that were installed only as dependencies and that nothing needs now.
///
/// Read this *after* a removal: the answer is always about the manifest as it
/// stands, so the caller never has to model what a removal would cascade into.
#[tauri::command]
pub async fn get_orphaned_dependencies(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: String,
) -> crate::error::LauncherResult<Vec<agora_core::dependency_ops::OrphanedDependency>> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::dependency_service::DependencyService::new(ctx).orphans(&instance_id)
    })
    .await
    .map_err(|_| crate::error::LauncherError::LocalStateFailed)?
}

/// "Why is this mod here?" — trace one installed item back to the mods that
/// need it, and to the mod the user actually asked for.
#[tauri::command]
pub async fn explain_mod_presence(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: String,
    filename: String,
) -> crate::error::LauncherResult<Option<agora_core::dependency_ops::PresenceExplanation>> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::dependency_service::DependencyService::new(ctx)
            .presence(&instance_id, &filename)
    })
    .await
    .map_err(|_| crate::error::LauncherError::LocalStateFailed)?
}

/// Build a disable plan for a mod: which other installed mods would be affected
/// if this mod is disabled (renamed to `.disabled`).
#[tauri::command]
pub async fn get_disable_plan(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: String,
    filename: String,
) -> crate::error::LauncherResult<DisablePlan> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        agora_game_minecraft::dependency_service::DependencyService::new(ctx)
            .disable_plan(&instance_id, &filename)
    })
    .await
    .map_err(|_| crate::error::LauncherError::LocalStateFailed)?
}

/// Build a removal plan for a mod: which other installed mods would break if
/// this mod is removed entirely.
#[tauri::command]
pub async fn get_removal_plan(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: String,
    filename: String,
) -> crate::error::LauncherResult<RemovalPlan> {
    tokio::task::spawn_blocking(move || {
        let mut manifest = crate::instances::load_manifest(&app, &instance_id)?;
        refresh_installed_jar_metadata(&app, &instance_id, &mut manifest.mods)?;
        let target = manifest
            .mods
            .iter()
            .chain(manifest.resourcepacks.iter())
            .chain(manifest.shaders.iter())
            .chain(manifest.datapacks.iter())
            .chain(manifest.worlds.iter())
            .find(|m| m.filename == filename)
            .ok_or_else(|| crate::error::LauncherError::Generic {
                code: "ERR_MOD_NOT_FOUND".to_string(),
                message: format!("'{}' not found in instance manifest.", filename),
            })?
            .clone();
        Ok(build_removal_plan(&manifest.mods, &target))
    })
    .await
    .map_err(|_| crate::error::LauncherError::LocalStateFailed)?
}

/// Build an install plan for a target mod: which dependencies are missing,
/// which are optional, and whether there are any conflicts between jar and
/// manifest declarations.
#[tauri::command]
pub async fn get_install_plan(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: String,
    item_id: String,
    jar_path: String,
) -> crate::error::LauncherResult<InstallPlan> {
    let ctx = crate::core_context(&app)?;
    let svc = agora_core::registry::RegistryService::new(ctx);

    tokio::task::spawn_blocking(move || {
        // Fetch the target mod's manifest-declared dependencies from the registry.
        let manifest_deps = svc.get_manifest_dependencies(&item_id)?;

        // Load the target instance's installed mods to determine which deps are missing.
        let mut manifest = crate::instances::load_manifest(&app, &instance_id)?;
        // Parse only the metadata for the instance's active loader.
        let jar_metadata = agora_game_minecraft::jar_metadata::parse_jar_metadata_for_loader(
            std::path::Path::new(&jar_path),
            &manifest.loader,
        );
        refresh_installed_jar_metadata(&app, &instance_id, &mut manifest.mods)?;

        let aliases = svc.get_all_mod_aliases()?;
        let instance_dir = crate::paths::instance_dir(&app, &instance_id)
            .map_err(|_| crate::error::LauncherError::InstanceCreateFailed)?;
        let on_disk = agora_core::dependency_ops::mod_jars_on_disk(&instance_dir);
        Ok(build_install_plan_with_aliases(
            manifest_deps,
            &jar_metadata,
            &manifest.mods,
            &AliasMap::from_pairs(&aliases),
            &manifest.loader,
            &manifest.loader_version,
            &on_disk,
        ))
    })
    .await
    .map_err(|_| crate::error::LauncherError::LocalStateFailed)?
}

/// Enable a mod by renaming `<filename>.disabled` → `<filename>` and
/// auto-re-enable any previously-disabled required dependencies.
///
/// Returns the list of filenames that were auto-enabled (toast messages).
/// Best-effort: individual enable failures are logged but do not abort the
/// entire operation.
#[tauri::command]
pub async fn enable_mod_with_auto_deps(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: String,
    filename: String,
) -> crate::error::LauncherResult<Vec<String>> {
    let ctx = crate::core_context(&app)?;
    tokio::task::spawn_blocking(move || {
        let outcome = agora_game_minecraft::dependency_service::DependencyService::new(ctx)
            .enable_with_auto_deps(&instance_id, &filename)
            .inspect_err(|error| {
                crate::auth::log_line(&format!(
                    "enable_mod_with_auto_deps: failed to enable target '{}': {}",
                    filename, error
                ));
            })?;
        for failure in &outcome.failed_dependencies {
            crate::auth::log_line(&format!(
                "enable_mod_with_auto_deps: failed to enable dep '{}': {}",
                failure.filename, failure.message
            ));
        }
        Ok(outcome.enabled_dependencies)
    })
    .await
    .map_err(|_| crate::error::LauncherError::LocalStateFailed)?
}
