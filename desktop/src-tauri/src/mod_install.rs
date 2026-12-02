use crate::auth;
use crate::error::{LauncherError, LauncherResult};
use crate::models::{InstalledMod, InstanceRow, ModVersionCandidate};
use crate::registry;
use std::path::Path;

/// Resolve instance info via core InstanceService.
pub fn load_instance_info(
    app: &tauri::AppHandle,
    instance_id: &str,
) -> LauncherResult<InstanceRow> {
    let ctx = crate::core_context(app)?;
    let svc = agora_game_minecraft::instance_service::InstanceService::new(ctx);
    svc.get(instance_id)?
        .map(|detail| detail.row)
        .ok_or_else(|| LauncherError::Generic {
            code: "ERR_INSTANCE_NOT_FOUND".into(),
            message: format!("Instance '{instance_id}' not found."),
        })
}

/// Resolve a registry item via core RegistryService.
pub fn load_registry_item(
    app: &tauri::AppHandle,
    item_id: &str,
) -> LauncherResult<registry::RegistryItem> {
    let ctx = crate::core_context(app)?;
    let svc = agora_core::registry::RegistryService::new(ctx);
    svc.get_item_by_id(item_id)?
        .ok_or_else(|| LauncherError::Generic {
            code: "ERR_ITEM_NOT_FOUND".into(),
            message: format!("Registry item '{item_id}' not found."),
        })
}

/// Check instance is not locked via core InstallService.
pub(crate) fn check_not_locked(app: &tauri::AppHandle, instance_id: &str) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    let svc = agora_game_minecraft::install_service::InstallService::new(ctx);
    svc.check_not_locked(instance_id)
}

/// List versions for a curated registry item via core Resolver.
pub async fn list_mod_versions(
    app: &tauri::AppHandle,
    instance_id: &str,
    item_id: &str,
) -> LauncherResult<Vec<ModVersionCandidate>> {
    let instance = load_instance_info(app, instance_id)?;
    list_mod_versions_for(app, item_id, &instance.minecraft_version, &instance.loader).await
}

/// List versions for a curated registry item against an explicit
/// `(mc_version, loader)` pair.
///
/// Both may be empty, which asks every source for its complete version list
/// rather than a filtered one. That is what the Versions tab needs when it is
/// opened from Browse with no instance chosen: a curated entry is browsable
/// because one of its sources is enabled, so it must be listable on the same
/// terms — requiring an instance first would make an installable entry look
/// broken.
pub async fn list_mod_versions_for(
    app: &tauri::AppHandle,
    item_id: &str,
    mc_version: &str,
    loader: &str,
) -> LauncherResult<Vec<ModVersionCandidate>> {
    let ctx = crate::core_context(app)?;
    let item = load_registry_item(app, item_id)?;
    let resolver = agora_game_minecraft::resolver::Resolver::new(ctx);
    resolver
        .list_curated_versions(&item, mc_version, loader)
        .await
}

// The bounded candidate set for update checks is resolved by
// `agora_game_minecraft::update_cache::check_single_instance_updates_with`, which owns
// the caching and the matching rules for both the background sweep and the
// `check_instance_updates` command. Adapters must not open a second door to
// `Resolver::list_curated_versions_for_update` — see check 9 in
// `scripts/check_architecture.py`.

/// Quick compatibility badge via core Resolver.
pub async fn check_mod_compat(
    app: &tauri::AppHandle,
    instance_id: &str,
    item_id: &str,
) -> LauncherResult<String> {
    let ctx = crate::core_context(app)?;
    let instance = load_instance_info(app, instance_id)?;
    let item = load_registry_item(app, item_id)?;
    let resolver = agora_game_minecraft::resolver::Resolver::new(ctx);
    list_curated_versions_tolerant(
        &resolver,
        &item,
        &instance.minecraft_version,
        &instance.loader,
    )
    .await
}

async fn list_curated_versions_tolerant(
    resolver: &agora_game_minecraft::resolver::Resolver,
    item: &registry::RegistryItem,
    mc_version: &str,
    loader: &str,
) -> LauncherResult<String> {
    let candidates = resolver
        .list_curated_versions(item, mc_version, loader)
        .await
        .unwrap_or_default();
    Ok(candidates
        .iter()
        .map(|c| c.version_compat.as_str())
        .find(|c| !c.is_empty())
        .unwrap_or("")
        .to_string())
}

async fn make_resolver(
    ctx: agora_core::ctx::Ctx,
    app: &tauri::AppHandle,
) -> agora_game_minecraft::resolver::Resolver {
    let base = agora_game_minecraft::resolver::Resolver::new(ctx);
    match auth::get_valid_access_token(app).await {
        Some(tok) => base.with_stored_github_token(tok),
        None => base,
    }
}

/// Bi-directional initial fetch: page 1 + last 3 pages via core Resolver.
///
/// Takes the repo explicitly rather than reading it off the item: an item's
/// preferred `source_identifier` is only a GitHub repo when its preferred
/// source is `github_release`.
pub async fn resolve_github_releases_initial(
    app: &tauri::AppHandle,
    source_identifier: &str,
    mc_version: &str,
    loader: &str,
) -> LauncherResult<(Vec<ModVersionCandidate>, u32, Vec<u32>)> {
    let ctx = crate::core_context(app)?;
    let resolver = make_resolver(ctx, app).await;
    resolver
        .fetch_github_releases_initial(source_identifier, mc_version, loader)
        .await
}

/// An item's download sources in preference order, minus anything the user
/// turned off in Settings.
pub fn enabled_download_sources(
    app: &tauri::AppHandle,
    item: &registry::RegistryItem,
) -> LauncherResult<Vec<agora_core::registry::DownloadSource>> {
    let ctx = crate::core_context(app)?;
    Ok(agora_game_minecraft::resolver::Resolver::new(ctx).enabled_download_sources(item))
}

/// The source an item lists versions from: the curator's preferred source
/// minus anything the user turned off in Settings.
///
/// Every strategy can list without an instance, so this is the same source the
/// install will use — the Versions tab shows what the user will actually get.
/// Returns `None` only when every source is turned off.
pub fn version_listing_source(
    app: &tauri::AppHandle,
    item: &registry::RegistryItem,
) -> LauncherResult<Option<agora_core::registry::DownloadSource>> {
    Ok(enabled_download_sources(app, item)?.into_iter().next())
}

/// Batch-fetch specific GitHub pages via core Resolver.
pub async fn fetch_github_versions_batch(
    app: &tauri::AppHandle,
    source: &str,
    mc_version: &str,
    loader: &str,
    pages: &[u32],
) -> LauncherResult<Vec<(u32, Vec<ModVersionCandidate>)>> {
    let ctx = crate::core_context(app)?;
    let resolver = make_resolver(ctx, app).await;
    resolver
        .fetch_github_versions_batch(source, mc_version, loader, pages)
        .await
}

/// Install a mod version via core InstallService.
///
/// `accept_hash_confirmation` is the user's answer to ERR_HASH_CONFIRMATION_REQUIRED:
/// it lets a download through that differs from a curator pin or from the hash
/// recorded on an earlier install. It never lets a mismatch against the hash
/// the source published through.
pub async fn install_mod_version(
    app: &tauri::AppHandle,
    instance_id: &str,
    item_id: &str,
    candidate: &ModVersionCandidate,
    accept_hash_confirmation: bool,
) -> LauncherResult<InstalledMod> {
    let ctx = crate::core_context(app)?;
    let item = load_registry_item(app, item_id)?;
    let mut request = agora_game_minecraft::install_service::InstallRequest::for_catalog_candidate(
        instance_id,
        &item,
        candidate,
    )?;
    request.accept_hash_confirmation = accept_hash_confirmation;
    let svc = agora_game_minecraft::install_service::InstallService::new(ctx);
    svc.install_artifact(&request).await
}

/// Remove artifact via core InstallService.
pub async fn remove_mod_from_instance(
    app: &tauri::AppHandle,
    instance_id: &str,
    filename: &str,
) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    let (iid, fn_own) = (instance_id.to_string(), filename.to_string());
    let removed = tokio::task::spawn_blocking(move || {
        let svc = agora_game_minecraft::install_service::InstallService::new(ctx);
        svc.remove_artifact(&iid, &fn_own)
    })
    .await
    .map_err(|_| LauncherError::Generic {
        code: "ERR_REMOVE_FAILED".into(),
        message: "Remove file task failed.".into(),
    })??;
    auth::log_line(&format!(
        "remove_mod_from_instance: file '{filename}' removed={removed}"
    ));
    Ok(())
}

/// Disable an artifact; a data pack's worlds follow at once.
pub fn disable_instance_mod(
    app: &tauri::AppHandle,
    instance_id: &str,
    filename: &str,
) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::datapack_sync::set_artifact_enabled(&ctx, instance_id, filename, false)
}

/// Enable an artifact; a data pack's worlds follow at once.
pub fn enable_instance_mod(
    app: &tauri::AppHandle,
    instance_id: &str,
    filename: &str,
) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::datapack_sync::set_artifact_enabled(&ctx, instance_id, filename, true)
}

/// Add manual .jar via core InstallService.
pub async fn add_manual_mod(
    app: &tauri::AppHandle,
    instance_id: &str,
    source_path: &str,
) -> LauncherResult<InstalledMod> {
    let ctx = crate::core_context(app)?;
    let (iid, sp) = (instance_id.to_string(), source_path.to_string());
    tokio::task::spawn_blocking(move || {
        let svc = agora_game_minecraft::install_service::InstallService::new(ctx);
        svc.add_manual_artifact(&iid, &sp)
    })
    .await
    .map_err(|_| LauncherError::Generic {
        code: "ERR_MANIFEST_WRITE".into(),
        message: "Manual mod add task failed.".into(),
    })?
}

/// Add an item already in the shared content store to an instance, with no network.
pub async fn add_stored_content(
    app: &tauri::AppHandle,
    instance_id: &str,
    item_id: &str,
) -> LauncherResult<InstalledMod> {
    let ctx = crate::core_context(app)?;
    let (iid, item) = (instance_id.to_string(), item_id.to_string());
    tokio::task::spawn_blocking(move || {
        let svc = agora_game_minecraft::install_service::InstallService::new(ctx);
        svc.install_stored_item(&iid, &item)
    })
    .await
    .map_err(|_| LauncherError::Generic {
        code: "ERR_MANIFEST_WRITE".into(),
        message: "Add stored content task failed.".into(),
    })?
}

/// Names of the mods an export in `format` would leave a friend unable to
/// install. The logic lives in core, so the desktop and any other front end
/// give the same answer.
pub async fn export_sourceless_mods(
    app: &tauri::AppHandle,
    instance_id: &str,
    format: &str,
) -> LauncherResult<Vec<String>> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::export_service::sourceless_mods_of_instance(&ctx, instance_id, format)
        .await
}

/// Export pack via core ExportService, to the file the user chose in the save dialog.
pub async fn export_instance_pack(
    app: &tauri::AppHandle,
    instance_id: &str,
    format: &str,
    out_path: &Path,
) -> LauncherResult<String> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::export_service::export_pack_of_instance(
        &ctx,
        instance_id,
        format,
        out_path,
    )
    .await
}

pub use agora_game_minecraft::pack_file_import::PackImportOutcome;

/// Import a pack file via core (`.mrpack` or `.agora-pack.json`).
pub async fn import_instance_pack(
    app: &tauri::AppHandle,
    source_path: &str,
    reviewed_sha256: Option<&str>,
    name: Option<&str>,
    skip_unfetchable: bool,
    install_anyway: bool,
) -> LauncherResult<PackImportOutcome> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::pack_file_import::import_pack_file(
        &ctx,
        source_path,
        reviewed_sha256,
        name,
        skip_unfetchable,
        // Only after the user saw what stopped: an Agora pack's stopped entries
        // are retried one by one (retry_pack_import_entries); a .mrpack stops as a
        // whole and is imported again with this set.
        install_anyway,
        &|instance_id: &str| crate::instances::create_progress_sink(app, instance_id),
    )
    .await
}

/// Try pack entries again on an existing instance (after the user turned
/// Modrinth on, or allowed it for this import). Entries already installed are
/// not downloaded again. `install_anyway` is the user's answer to a stop on a
/// file that differs from the hash the modpack lists.
pub async fn retry_pack_import_entries(
    app: &tauri::AppHandle,
    instance_id: &str,
    entries: Vec<agora_game_minecraft::agora_pack_import::AgoraPackEntry>,
    allow_modrinth_once: bool,
    install_anyway: bool,
) -> LauncherResult<agora_game_minecraft::agora_pack_import::PackImportReport> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::agora_pack_import::retry_agora_pack_entries(
        &ctx,
        instance_id,
        entries,
        allow_modrinth_once,
        install_anyway,
    )
    .await
}

/// What importing a pack file would do, for the review step. Core owns it.
pub fn plan_pack_import(
    app: &tauri::AppHandle,
    source_path: &str,
) -> LauncherResult<agora_game_minecraft::agora_pack_import::PackImportPlan> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::pack_file_import::plan_pack_file(&ctx, source_path)
}

/// Drops the staged copy of a pack whose review was cancelled.
pub fn discard_pack_review(app: &tauri::AppHandle, sha256: &str) -> LauncherResult<()> {
    let ctx = crate::core_context(app)?;
    agora_game_minecraft::import_service::ImportService::new(ctx).discard_reviewed_copy(sha256);
    Ok(())
}

/// The folder exports are offered in by default. Created first so the save dialog can open there.
pub(crate) fn exports_folder(app: &tauri::AppHandle) -> LauncherResult<std::path::PathBuf> {
    let dir = crate::core_context(app)?.paths.root().join("exports");
    std::fs::create_dir_all(&dir).map_err(|_| LauncherError::InstanceCreateFailed)?;
    Ok(dir)
}

pub(crate) struct TauriCoreProgressSink {
    pub(crate) app: tauri::AppHandle,
    pub(crate) event_name: &'static str,
}

impl agora_core::event_sink::ProgressSink for TauriCoreProgressSink {
    fn report(&self, event: agora_core::event_sink::ProgressEvent) {
        use tauri::Emitter;
        let _ = self.app.emit(self.event_name, event);
    }
}

pub(crate) struct InstallProgressEmitter {
    pub(crate) app: tauri::AppHandle,
}

impl agora_game_minecraft::install_pipeline::ProgressReporter for InstallProgressEmitter {
    fn report(&self, event: agora_game_minecraft::install_pipeline::ProgressEvent) {
        use tauri::Emitter;
        let _ = self.app.emit("install:progress", event);
    }
}

/// Drop guard that removes install-activity markers even on panic.
/// Uses `try_lock()` on the tokio mutex so it is safe to drop during unwind.
pub(crate) struct InstallActivityGuard {
    pub(crate) state: std::sync::Arc<tokio::sync::Mutex<crate::state::AppState>>,
    pub(crate) ctx: agora_core::ctx::Ctx,
    pub(crate) instance_id: String,
    pub(crate) plan_id: String,
}

impl InstallActivityGuard {
    pub(crate) fn disarm(self) {
        // Arm is consumed — drop runs empty.
        std::mem::forget(self);
    }
}

impl Drop for InstallActivityGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.try_lock() {
            guard.active_install_instances.remove(&self.instance_id);
        }
        self.ctx.operation_manager.remove_plan(&self.plan_id);
    }
}

/// One-active-install exclusion for install apply (SOL-2 §18.6 /
/// MASTER_SPEC §23.3 / SAFETY_BOUNDARIES §6).
///
/// MUST be called while holding the application state lock so two applies
/// cannot both register. "Is the instance busy with a game?" is *not* answered
/// here: the core `InstanceGuard` every mutating service takes answers it once,
/// for both adapters, and refuses a running game with a named error before the
/// lock wait.
pub(crate) fn ensure_install_apply_allowed(
    shared: &crate::state::AppState,
    instance_id: &str,
) -> LauncherResult<()> {
    if shared.active_install_instances.contains(instance_id) {
        return Err(LauncherError::Generic {
            code: "ERR_INSTALL_ACTIVE".into(),
            message: "Another install transaction is already active for this instance.".into(),
        });
    }
    Ok(())
}

/// Target-aware launch admission (SOL-2 §19.3): a launch must never start
/// while the target instance has an active install transaction. Evaluated
/// under the same state lock that reserves/begins the launch, so an install
/// cannot slip in between a preflight read and the reservation/start marker.
pub(crate) fn ensure_launch_admitted(
    shared: &crate::state::AppState,
    instance_id: &str,
) -> LauncherResult<()> {
    if shared.active_install_instances.contains(instance_id) {
        return Err(LauncherError::Generic {
            code: "ERR_LAUNCH_INSTALL_ACTIVE".into(),
            message: "This instance is being installed — wait for the install to finish before launching.".into(),
        });
    }
    Ok(())
}

pub mod commands {
    use super::{
        ensure_install_apply_allowed, exports_folder, InstallActivityGuard, InstallProgressEmitter,
        TauriCoreProgressSink,
    };
    use crate::error::{LauncherError, LauncherResult};
    use crate::instances::load_manifest;
    use crate::mod_install::{self, check_not_locked};
    use crate::paths;
    use crate::state::LauncherState;
    use agora_game_minecraft::installed_content::{InstalledContentMetadata, InstalledContentRow};
    use std::sync::Arc;

    /// Extract a pack override zip into an instance directory with full sanitization.
    ///
    /// Implements §7.2: directory whitelist, zip-bomb limits, banned extensions,
    /// and Zip Slip protection.
    ///
    /// `without_unwritable_names` is the caller's explicit answer to a refusal it was shown: an entry
    /// whose name a disk cannot hold (a Windows reserved name, a trailing dot or space, a case
    /// collision) stops the extraction by default, and the refusal names each one. With this set, the
    /// usable entries are written and the rest come back in `left_out`, so the screen can list them.
    #[tauri::command]
    pub async fn extract_overrides(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        zip_path: String,
        instance_id: String,
        without_unwritable_names: Option<bool>,
    ) -> LauncherResult<crate::override_sanitizer::ExtractionResult> {
        let zip = std::path::PathBuf::from(zip_path);
        let dest = crate::paths::instance_dir(&app, &instance_id)
            .map_err(|_| LauncherError::InstanceCreateFailed)?;
        let names = if without_unwritable_names.unwrap_or(false) {
            agora_game_api::NamePolicy::WithoutThem
        } else {
            agora_game_api::NamePolicy::Refuse
        };
        tokio::task::spawn_blocking(move || {
            crate::override_sanitizer::extract_overrides_with_inputs(
                &zip,
                &dest,
                crate::override_sanitizer::OverridePolicy::Standard,
                names,
            )
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_OVERRIDE_FAILED".to_string(),
            message: "Extraction task failed.".to_string(),
        })?
    }

    /// Quick compatibility check: does this mod have at least one release
    /// matching the given MC version + loader?  Used by the browse page to
    /// show a compatibility indicator without fetching the full version list.
    #[tauri::command]
    pub async fn check_mod_compat(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        item_id: String,
    ) -> LauncherResult<String> {
        mod_install::check_mod_compat(&app, &instance_id, &item_id).await
    }

    /// Batch compatibility from the signed registry metadata. This avoids one
    /// network-backed compatibility request per Browse card while keeping the
    /// compatibility decision in Rust rather than duplicating it in React.
    #[tauri::command]
    pub async fn batch_check_compat(
        app: tauri::AppHandle,
        instance_id: String,
        item_ids: Vec<String>,
    ) -> LauncherResult<std::collections::BTreeMap<String, String>> {
        let sanitized = paths::sanitize_id(&instance_id);
        if sanitized.is_empty() || sanitized != instance_id {
            return Err(LauncherError::Generic {
                code: "ERR_INVALID_INSTANCE".into(),
                message: "The instance ID is invalid.".into(),
            });
        }
        let manifest_path = paths::instance_manifest_path(&app, &sanitized)
            .map_err(|_| LauncherError::LocalStateFailed)?;
        let manifest = agora_core::helpers::read_manifest(&manifest_path)
            .map_err(|_| LauncherError::LocalStateFailed)?;
        let ctx = crate::core_context(&app)?;
        let svc = agora_core::registry::RegistryService::new(ctx);
        svc.batch_compat_lookup(&item_ids, &manifest.minecraft_version, &manifest.loader)
    }

    /// Disable a mod by renaming `mods/<filename>` to `mods/<filename>.disabled`.
    #[tauri::command]
    pub async fn disable_instance_mod(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        filename: String,
    ) -> LauncherResult<()> {
        check_not_locked(&app, &instance_id)?;
        tokio::task::spawn_blocking(move || {
            mod_install::disable_instance_mod(&app, &instance_id, &filename)
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Re-enable a disabled mod by renaming `mods/<filename>.disabled` back.
    #[tauri::command]
    pub async fn enable_instance_mod(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        filename: String,
    ) -> LauncherResult<()> {
        check_not_locked(&app, &instance_id)?;
        tokio::task::spawn_blocking(move || {
            mod_install::enable_instance_mod(&app, &instance_id, &filename)
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Add a stored content item to a Minecraft instance, with no network access.
    #[tauri::command]
    pub async fn minecraft_add_stored_content(
        app: tauri::AppHandle,
        instance_id: String,
        item_id: String,
    ) -> LauncherResult<crate::models::InstalledMod> {
        mod_install::add_stored_content(&app, &instance_id, &item_id).await
    }

    /// Choose which worlds a data pack is synced into (`worlds: None` = all worlds)
    /// and sync now. Allowed on locked instances: it is a preference, not content.
    #[tauri::command]
    pub async fn set_datapack_worlds(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        filename: String,
        worlds: Option<Vec<String>>,
    ) -> LauncherResult<agora_game_minecraft::datapack_sync::DatapackSyncReport> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::datapack_sync::set_world_scope(
                &ctx,
                &instance_id,
                &filename,
                worlds,
            )
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Existing worlds of an instance (folders under `saves/` with a `level.dat`).
    #[tauri::command]
    pub async fn list_instance_worlds(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<Vec<String>> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            let id = agora_core::paths::sanitize_id(&instance_id);
            Ok(agora_game_minecraft::datapack_sync::list_worlds(
                &ctx.paths.instance_dir(&id)?,
            ))
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Copy the instance's enabled data packs into its worlds now (for worlds
    /// created since the last sync).
    #[tauri::command]
    pub async fn sync_instance_datapacks(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<agora_game_minecraft::datapack_sync::DatapackSyncReport> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::datapack_sync::sync_instance(&ctx, &instance_id)
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Detect importable Prism, CurseForge, and Modrinth launcher instances.
    #[tauri::command]
    pub async fn discover_launcher_imports(
        app: tauri::AppHandle,
        custom_root: Option<String>,
    ) -> LauncherResult<agora_game_minecraft::launcher_import_service::LauncherImportDiscovery>
    {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::launcher_import_service::LauncherImportService::new(ctx)
                .discover(custom_root.map(std::path::PathBuf::from))
        })
        .await
        .map_err(|error| LauncherError::Generic {
            code: "ERR_IMPORT_DISCOVERY".into(),
            message: error.to_string(),
        })
    }

    /// Build a read-only, provenance-aware launcher import plan.
    #[tauri::command]
    pub async fn plan_launcher_imports(
        app: tauri::AppHandle,
        selections: Vec<agora_game_minecraft::launcher_import_service::ImportSelection>,
    ) -> LauncherResult<agora_game_minecraft::launcher_import_service::LauncherImportPlan> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_game_minecraft::launcher_import_service::LauncherImportService::new(ctx)
                .plan(selections)
        })
        .await
        .map_err(|error| LauncherError::Generic {
            code: "ERR_IMPORT_PLAN".into(),
            message: error.to_string(),
        })?
    }

    /// Execute a reviewed launcher import plan. Items commit independently.
    #[tauri::command]
    pub async fn execute_launcher_imports(
        app: tauri::AppHandle,
        plan: agora_game_minecraft::launcher_import_service::LauncherImportPlan,
    ) -> LauncherResult<agora_game_minecraft::launcher_import_service::LauncherImportBatchResult>
    {
        // The wizard listens for "launcher-import-progress"; without a sink the copy runs
        // silently for minutes behind one spinner. Its own event name, so the wizard never has to
        // tell its events from another operation's by their words.
        let ctx = crate::core_context(&app)?.with_progress_sink(std::sync::Arc::new(
            TauriCoreProgressSink {
                app,
                event_name: "launcher-import-progress",
            },
        ));
        agora_game_minecraft::launcher_import_service::LauncherImportService::new(ctx)
            .execute(plan)
            .await
    }

    /// Export an instance as a shareable pack file (§6.5c). The user picks where the
    /// file goes in a save dialog; `None` means they cancelled.
    #[tauri::command]
    pub async fn export_instance_pack(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        format: String,
    ) -> LauncherResult<Option<String>> {
        let file_name =
            agora_game_minecraft::export_service::default_export_file_name(&instance_id, &format)?;
        let (filter_name, extension) = if format == "json" {
            ("Agora pack", "json")
        } else {
            ("Modrinth pack", "mrpack")
        };
        let exports_dir = exports_folder(&app)?;
        let picked = rfd::AsyncFileDialog::new()
            .set_title("Export pack")
            .set_directory(&exports_dir)
            .set_file_name(&file_name)
            .add_filter(filter_name, &[extension])
            .save_file()
            .await;
        let Some(handle) = picked else {
            return Ok(None);
        };
        mod_install::export_instance_pack(&app, &instance_id, &format, handle.path())
            .await
            .map(Some)
    }

    /// Mods an export in `format` could not carry to a friend (no catalog or
    /// Modrinth source, and the format does not bundle files). The UI names them
    /// before the save dialog opens.
    #[tauri::command]
    pub async fn export_sourceless_mods(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        format: String,
    ) -> LauncherResult<Vec<String>> {
        mod_install::export_sourceless_mods(&app, &instance_id, &format).await
    }

    /// Import an instance from a pack file (.mrpack or .agora-pack.json).
    /// `reviewed_sha256` is the fingerprint the review step recorded; a pack file
    /// whose bytes no longer match it is refused. `name` is the instance name the
    /// user chose in the review. `skip_unfetchable` is the user's "Import anyway":
    /// files with no way to be fetched are left out instead of stopping the import.
    /// `install_anyway` (a `.mrpack`) imports files that fail the hashes the pack
    /// lists, after the user was shown which ones stopped the import.
    #[tauri::command]
    pub async fn import_instance_pack(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        source_path: String,
        reviewed_sha256: Option<String>,
        name: Option<String>,
        skip_unfetchable: bool,
        install_anyway: bool,
    ) -> LauncherResult<mod_install::PackImportOutcome> {
        mod_install::import_instance_pack(
            &app,
            &source_path,
            reviewed_sha256.as_deref(),
            name.as_deref(),
            skip_unfetchable,
            install_anyway,
        )
        .await
    }

    /// What importing a pack file (`.agora-pack.json` or `.mrpack`) would do,
    /// shown before anything is written. Reads the file and settings only.
    #[tauri::command]
    pub async fn plan_pack_import(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        source_path: String,
    ) -> LauncherResult<agora_game_minecraft::agora_pack_import::PackImportPlan> {
        mod_install::plan_pack_import(&app, &source_path)
    }

    /// Remove the copy a `.mrpack` review staged, when the user cancels it.
    #[tauri::command]
    pub async fn discard_pack_review(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        sha256: String,
    ) -> LauncherResult<()> {
        mod_install::discard_pack_review(&app, &sha256)
    }

    /// Retry the entries of an Agora pack import that needed an action (Modrinth
    /// off, say) on the instance it created. Entries already installed are skipped.
    /// `allow_modrinth_once` lets just these entries use Modrinth without turning
    /// the Modrinth setting on. `install_anyway` installs the given entries although
    /// they differ from the hash the modpack lists (the user was shown the stop).
    #[tauri::command]
    pub async fn retry_pack_import_entries(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        entries: Vec<agora_game_minecraft::agora_pack_import::AgoraPackEntry>,
        allow_modrinth_once: bool,
        install_anyway: bool,
    ) -> LauncherResult<agora_game_minecraft::agora_pack_import::PackImportReport> {
        mod_install::retry_pack_import_entries(
            &app,
            &instance_id,
            entries,
            allow_modrinth_once,
            install_anyway,
        )
        .await
    }

    /// Return one locally enriched inventory snapshot for an instance.
    ///
    /// Registry data is optional: manifest and filesystem rows remain usable when
    /// the cached registry is absent or stale.
    #[tauri::command]
    pub async fn list_instance_content(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        content_type: Option<String>,
    ) -> LauncherResult<Vec<InstalledContentRow>> {
        tokio::task::spawn_blocking(move || {
            let sanitized = paths::sanitize_id(&instance_id);
            let manifest = load_manifest(&app, &sanitized)?;
            let instance_dir = paths::instance_dir(&app, &sanitized)
                .map_err(|_| LauncherError::InstanceCreateFailed)?;
            let ctx = crate::core_context(&app)?;
            let content_objects = ctx.paths.content_objects_dir();
            let registry = agora_core::registry::RegistryService::new(ctx);
            Ok(
                agora_game_minecraft::installed_content::list_installed_content(
                    &instance_dir,
                    &manifest,
                    content_type.as_deref(),
                    Some(&registry),
                    Some(&content_objects),
                ),
            )
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Map a content-store failure onto the command error the frontend understands, keeping a running
    /// or locked instance distinct from a damaged store.
    fn content_store_error(error: agora_core::content_store::ContentError) -> LauncherError {
        use agora_core::content_store::ContentError;
        let message = error.to_string();
        let code = match &error {
            ContentError::InstanceBusy(_) => "ERR_INSTANCE_BUSY",
            ContentError::InvalidSetting(_) => "ERR_INVALID_SETTING",
            ContentError::Io(_) => "ERR_CONTENT_STORE_IO",
            _ => "ERR_CONTENT_STORE",
        };
        LauncherError::Generic {
            code: code.into(),
            message,
        }
    }

    /// The "Share mod files between instances" setting. A malformed stored value is an error, never a
    /// default: the user must not silently get sharing they did not ask for, or lose it.
    #[tauri::command]
    pub async fn get_content_sharing(
        app: tauri::AppHandle,
    ) -> LauncherResult<agora_core::content_store::PlacementMode> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            agora_core::content_store::placement_mode(&ctx).map_err(content_store_error)
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_CONTENT_SETTING_TASK".into(),
            message: "Reading the sharing setting failed.".into(),
        })?
    }

    /// What converting every instance to `share` would change, without changing anything.
    #[tauri::command]
    pub async fn preview_content_sharing_conversion(
        app: tauri::AppHandle,
        share: bool,
    ) -> LauncherResult<agora_core::content_store::convert::BulkPreview> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            let mode = if share {
                agora_core::content_store::PlacementMode::Link
            } else {
                agora_core::content_store::PlacementMode::Copy
            };
            agora_core::content_store::convert::preview_all(&ctx, mode).map_err(content_store_error)
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_CONTENT_PREVIEW_TASK".into(),
            message: "Previewing the conversion failed.".into(),
        })?
    }

    /// Store the sharing choice and, when `convert` is set, also convert existing instances. The
    /// conversion is the user's explicit choice, never automatic.
    #[tauri::command]
    pub async fn set_content_sharing(
        app: tauri::AppHandle,
        share: bool,
        convert: bool,
    ) -> LauncherResult<Option<agora_core::content_store::convert::BulkConversion>> {
        let ctx = crate::core_context(&app)?;
        tokio::task::spawn_blocking(move || {
            let mode = if share {
                agora_core::content_store::PlacementMode::Link
            } else {
                agora_core::content_store::PlacementMode::Copy
            };
            agora_core::content_store::set_placement_mode(&ctx, mode)
                .map_err(content_store_error)?;
            if !convert {
                return Ok(None);
            }
            agora_core::content_store::convert::convert_all(&ctx, mode)
                .map(Some)
                .map_err(content_store_error)
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_CONTENT_CONVERT_TASK".into(),
            message: "Changing the sharing setting failed.".into(),
        })?
    }

    /// Enrich an already-loaded inventory with author metadata. This is a single
    /// backend operation so the frontend never performs one Modrinth request per
    /// installed row.
    #[tauri::command]
    pub async fn enrich_instance_content(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<Vec<InstalledContentMetadata>> {
        let sanitized = paths::sanitize_id(&instance_id);
        let inventory_app = app.clone();
        let rows = tokio::task::spawn_blocking(move || {
            let manifest = load_manifest(&inventory_app, &sanitized)?;
            let instance_dir = paths::instance_dir(&inventory_app, &sanitized)
                .map_err(|_| LauncherError::InstanceCreateFailed)?;
            let ctx = crate::core_context(&inventory_app)?;
            let content_objects = ctx.paths.content_objects_dir();
            let registry = agora_core::registry::RegistryService::new(ctx);
            Ok::<Vec<InstalledContentRow>, LauncherError>(
                agora_game_minecraft::installed_content::list_installed_content(
                    &instance_dir,
                    &manifest,
                    None,
                    Some(&registry),
                    Some(&content_objects),
                ),
            )
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)??;

        let ctx = crate::core_context(&app)?;
        let cache_keys = rows.iter().map(|row| row.key.clone()).collect::<Vec<_>>();
        let cached =
            agora_game_minecraft::modrinth::load_cached_project_metadata(&ctx, &cache_keys)
                .unwrap_or_default();
        let mut project_ids = std::collections::HashSet::new();
        for row in &rows {
            let Some(project_id) = row.modrinth_id.as_ref() else {
                continue;
            };
            let cache_valid = cached
                .get(&row.key)
                .map(|entry| entry.project_id == *project_id)
                .unwrap_or(false);
            if !cache_valid {
                project_ids.insert(project_id.clone());
            }
        }
        let fetched = agora_game_minecraft::modrinth::ModrinthService::new(ctx.clone())
            .fetch_project_metadata(&project_ids.into_iter().collect::<Vec<_>>())
            .await
            .unwrap_or_default();
        let cache_entries = rows
            .iter()
            .filter_map(|row| {
                let project_id = row.modrinth_id.as_ref()?;
                let metadata = fetched.get(project_id)?.clone();
                Some((row.key.clone(), project_id.clone(), metadata))
            })
            .collect::<Vec<_>>();
        let _ = agora_game_minecraft::modrinth::store_cached_project_metadata(&ctx, &cache_entries);

        Ok(rows
            .into_iter()
            .map(|row| {
                let cache_key = row.key.clone();
                InstalledContentMetadata {
                    key: cache_key.clone(),
                    display_name: agora_game_minecraft::installed_content::enriched_display_name(
                        &row.metadata_status,
                        row.modrinth_id.as_ref().and_then(|id| {
                            cached
                                .get(&cache_key)
                                .filter(|entry| entry.project_id == *id)
                                .map(|entry| entry.title.clone())
                                .or_else(|| fetched.get(id).map(|item| item.title.clone()))
                        }),
                    ),
                    icon_url: row.modrinth_id.as_ref().and_then(|id| {
                        cached
                            .get(&cache_key)
                            .filter(|entry| entry.project_id == *id)
                            .and_then(|entry| entry.icon_url.clone())
                            .or_else(|| fetched.get(id).and_then(|item| item.icon_url.clone()))
                    }),
                    author: row.author.or_else(|| {
                        row.modrinth_id.as_ref().and_then(|id| {
                            cached
                                .get(&cache_key)
                                .filter(|entry| entry.project_id == *id)
                                .and_then(|entry| entry.author.clone())
                                .or_else(|| fetched.get(id).and_then(|item| item.author.clone()))
                        })
                    }),
                }
            })
            .collect())
    }

    // ---------------------------------------------------------------------------
    // User-defined mod groups
    // ---------------------------------------------------------------------------

    fn group_error(message: String) -> LauncherError {
        LauncherError::Generic {
            code: "ERR_MOD_GROUP".into(),
            message,
        }
    }

    /// Read an instance's user-defined groups, dropping names whose content is gone.
    #[tauri::command]
    pub async fn get_mod_groups(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
    ) -> LauncherResult<std::collections::BTreeMap<String, Vec<String>>> {
        tokio::task::spawn_blocking(move || {
            let manifest = load_manifest(&app, &instance_id)?;
            let mut groups = agora_core::mod_groups::read_groups(&manifest);
            let installed: Vec<String> = manifest
                .mods
                .iter()
                .chain(manifest.resourcepacks.iter())
                .chain(manifest.shaders.iter())
                .chain(manifest.datapacks.iter())
                .chain(manifest.worlds.iter())
                .map(|entry| entry.filename.clone())
                .collect();
            agora_core::mod_groups::prune_missing(&mut groups, &installed);
            Ok(groups)
        })
        .await
        .map_err(|_| LauncherError::LocalStateFailed)?
    }

    /// Assign content to a group, or clear the assignment when `group` is null.
    #[tauri::command]
    pub async fn set_mod_group(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        filenames: Vec<String>,
        group: Option<String>,
    ) -> LauncherResult<std::collections::BTreeMap<String, Vec<String>>> {
        mutate_mod_groups(app, instance_id, move |manifest| {
            agora_core::mod_groups::assign(manifest, &filenames, group.as_deref())
        })
        .await
    }

    #[tauri::command]
    pub async fn rename_mod_group(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        from: String,
        to: String,
    ) -> LauncherResult<std::collections::BTreeMap<String, Vec<String>>> {
        mutate_mod_groups(app, instance_id, move |manifest| {
            agora_core::mod_groups::rename(manifest, &from, &to)
        })
        .await
    }

    #[tauri::command]
    pub async fn delete_mod_group(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        group: String,
    ) -> LauncherResult<std::collections::BTreeMap<String, Vec<String>>> {
        mutate_mod_groups(app, instance_id, move |manifest| {
            Ok(agora_core::mod_groups::delete(manifest, &group))
        })
        .await
    }

    /// Read-modify-write the manifest under the instance lock.
    ///
    /// Grouping only ever touches `user_preferences`, but it still goes through the
    /// shared loader and the atomic writer so it cannot race a content operation
    /// or drop a manifest heal.
    async fn mutate_mod_groups<F>(
        app: tauri::AppHandle,
        instance_id: String,
        mutate: F,
    ) -> LauncherResult<std::collections::BTreeMap<String, Vec<String>>>
    where
        F: FnOnce(
                &mut agora_core::models::InstanceManifest,
            ) -> Result<std::collections::BTreeMap<String, Vec<String>>, String>
            + Send
            + 'static,
    {
        let ctx = crate::core_context(&app)?;
        let sanitized = paths::sanitize_id(&instance_id);
        let manifest_path = ctx.paths.instance_manifest(&sanitized)?;
        let lock_manager = ctx.lock_manager.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = lock_manager.acquire(
                agora_core::lock_manager::LockResource::Instance(sanitized.clone()),
                "mod-groups",
            )?;
            let mut manifest = agora_core::helpers::read_manifest(&manifest_path)?;
            let groups = mutate(&mut manifest).map_err(group_error)?;
            agora_core::helpers::atomic_write_manifest(&manifest_path, &manifest)?;
            Ok::<_, LauncherError>(groups)
        })
        .await
        .map_err(|e| group_error(format!("Mod group task failed: {e}")))?
    }

    #[tauri::command]
    pub async fn import_instance(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        source_path: String,
        symlink_saves: bool,
        name: Option<String>,
    ) -> LauncherResult<agora_game_minecraft::import::ImportResult> {
        let ctx = crate::core_context(&app)?;
        let source = std::path::PathBuf::from(&source_path);
        let extension = source
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase);
        let import_source = match extension.as_deref() {
            Some("mrpack") => agora_game_minecraft::import_service::ImportSource::mrpack(source),
            Some("zip") => agora_game_minecraft::import_service::ImportSource::PrismZip(source),
            _ => agora_game_minecraft::import_service::ImportSource::Directory(source),
        };
        let request = agora_game_minecraft::import_service::ImportRequest {
            source: import_source,
            symlink_saves,
        };
        let svc = agora_game_minecraft::import_service::ImportService::new(ctx);
        let sink = std::sync::Arc::new(TauriCoreProgressSink {
            app,
            event_name: "operation-progress",
        });
        svc.run_import_named(
            request,
            name,
            sink,
            agora_core::event_sink::CancellationToken::new(),
        )
        .await
    }

    /// Name an import would get, whether it is taken, and a free suggestion.
    #[tauri::command]
    pub async fn preview_import_name(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        source_path: String,
    ) -> LauncherResult<agora_game_minecraft::import_service::ImportNamePreview> {
        let ctx = crate::core_context(&app)?;
        agora_game_minecraft::import_service::ImportService::new(ctx)
            .preview_import_name(std::path::Path::new(&source_path))
    }

    /// The same name check for packs that have no file to inspect (Technic and
    /// provider packs): is `name` taken, and what free name would be suggested.
    #[tauri::command]
    pub async fn preview_pack_instance_name(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        name: String,
    ) -> LauncherResult<agora_game_minecraft::import_service::ImportNamePreview> {
        let ctx = crate::core_context(&app)?;
        agora_game_minecraft::import_service::ImportService::new(ctx).preview_name(&name)
    }

    #[tauri::command]
    pub fn cancel_operation(app: tauri::AppHandle, operation_id: String) -> LauncherResult<bool> {
        let ctx = crate::core_context(&app)?;
        Ok(ctx
            .operation_manager
            .cancel(&agora_core::event_sink::OperationId::new(operation_id)))
    }

    #[tauri::command]
    pub fn detect_launchers(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
    ) -> LauncherResult<Vec<agora_game_minecraft::import::DetectedLauncher>> {
        let ctx = crate::core_context(&app)?;
        Ok(agora_game_minecraft::import_service::ImportService::new(ctx).auto_detect_launchers())
    }

    /// Export an instance as a server environment — filters client-only mods,
    /// downloads server loader, writes start scripts.
    #[tauri::command]
    pub async fn export_server_environment(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        instance_id: String,
        dest_path: String,
        world: Option<String>,
        allow_unverified_loader: Option<bool>,
    ) -> LauncherResult<agora_game_minecraft::server_export::ExportResult> {
        let sanitized = paths::sanitize_id(&instance_id);
        let dest = std::path::PathBuf::from(&dest_path);
        std::fs::create_dir_all(&dest).ok();
        let ctx = crate::core_context(&app)?;
        agora_game_minecraft::server_export::export_ready_server(
            &ctx,
            &sanitized,
            &dest,
            world.as_deref(),
            allow_unverified_loader.unwrap_or(false),
        )
        .await
        .map_err(|e| LauncherError::Generic {
            code: "ERR_EXPORT".into(),
            message: e.to_string(),
        })
    }

    /// Install a pack (Tier 1 or Tier 2) from a JSON manifest.
    ///
    /// Delegates to core-owned [`agora_game_minecraft::import_service::ImportService`].
    #[tauri::command]
    pub async fn install_pack(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        manifest_json: String,
        instance_id: String,
    ) -> LauncherResult<agora_game_minecraft::pack_install::PackInstallResult> {
        let ctx = crate::core_context(&app)?;
        let import_source = agora_game_minecraft::import_service::ImportSource::PackManifest {
            manifest_json,
            target_instance_id: instance_id,
        };
        let request = agora_game_minecraft::import_service::ImportRequest {
            source: import_source,
            symlink_saves: false,
        };
        let svc = agora_game_minecraft::import_service::ImportService::new(ctx);
        svc.install_pack(request).await
    }

    /// Download a Modrinth .mrpack from a URL and import it as a new locked instance.
    /// Returns the new instance ID.
    #[tauri::command]
    pub async fn import_modrinth_pack_by_url(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        download_url: String,
        pack_icon_url: Option<String>,
    ) -> LauncherResult<String> {
        let ctx = crate::core_context(&app)?;
        let sink = std::sync::Arc::new(TauriCoreProgressSink {
            app: app.clone(),
            event_name: "pack-install-progress",
        });
        let instance_id = agora_game_minecraft::import_service::ImportService::new(ctx.clone())
            .run_mrpack_url_with_sink(
                &download_url,
                sink,
                agora_core::event_sink::CancellationToken::new(),
            )
            .await?
            .instance_id;
        if pack_icon_url
            .as_deref()
            .is_some_and(|url| url.starts_with("https://"))
        {
            agora_game_minecraft::instance_service::InstanceService::new(ctx.clone())
                .set_pack_icon_url(&instance_id, pack_icon_url.as_deref())?;
        }
        // Keep downloaded packs protected by the normal lock transition. The
        // lifecycle service synchronizes the DB row and manifest together.
        crate::instances::lock_instance(&app, &instance_id).await?;
        Ok(instance_id)
    }

    // ---------------------------------------------------------------------------
    // C1-C4: install pipeline facade commands
    // ---------------------------------------------------------------------------

    /// Resolve an InstallIntent into a ResolvedInstallPlan (read-only, no mutation).
    ///
    /// Uses the core-owned InstallService which handles curated, Modrinth,
    /// manual, batch, and remove planning through the Resolver.
    #[tauri::command]
    pub async fn resolve_install_plan(
        app: tauri::AppHandle,
        intent: agora_game_minecraft::install_pipeline::InstallIntent,
    ) -> LauncherResult<agora_game_minecraft::install_pipeline::ResolvedInstallPlan> {
        let ctx = crate::core_context(&app)?;
        let service = agora_game_minecraft::install_service::InstallService::new(ctx.clone())
            .with_providers(crate::providers::registry(&app)?);
        let reporter = InstallProgressEmitter { app };
        let target_instance = intent.target_instance.clone();
        let action_debug = format!("{:?}", intent.action);
        let plan = match service.resolve(intent, &reporter).await {
            Ok(plan) => plan,
            Err(error) => {
                crate::auth::log_line(&format!(
                    "[install-resolve] target={target_instance} action={action_debug} error={error}"
                ));
                return Err(error);
            }
        };
        ctx.operation_manager.insert_plan(
            plan.fingerprint.clone(),
            &plan.intent.target_instance.clone(),
            plan.clone(),
        );
        Ok(plan)
    }

    /// Apply a fully-resolved install plan (staged, atomic, verified).
    #[tauri::command]
    pub async fn apply_install_plan(
        app: tauri::AppHandle,
        state: tauri::State<'_, LauncherState>,
        plan_id: String,
    ) -> LauncherResult<agora_game_minecraft::install_pipeline::InstallOutcome> {
        let ctx = crate::core_context(&app)?;

        // Retrieve the plan from the core operation manager.
        let plan = ctx
            .operation_manager
            .get_plan::<agora_game_minecraft::install_pipeline::ResolvedInstallPlan>(&plan_id)
            .ok_or_else(|| LauncherError::Generic {
                code: "ERR_PLAN_NOT_FOUND".into(),
                message: "This install plan is no longer available. Resolve it again.".into(),
            })?;
        let instance_id = paths::sanitize_id(&plan.intent.target_instance);
        if instance_id != plan.intent.target_instance || instance_id.is_empty() {
            return Err(LauncherError::Generic {
                code: "ERR_INVALID_INSTANCE".into(),
                message: "The plan targets an invalid instance ID.".into(),
            });
        }
        // Get the shared cancellation token from the stored plan.
        let cancel = ctx
            .operation_manager
            .token_for_plan(&plan_id)
            .ok_or_else(|| LauncherError::Generic {
                code: "ERR_PLAN_NOT_FOUND".into(),
                message: "This install plan is no longer available. Resolve it again.".into(),
            })?;
        let service = agora_game_minecraft::install_service::InstallService::new(ctx.clone());
        let instance_dir = service.load_instance(&instance_id)?.instance_dir;
        {
            let mut shared = state.lock().await;
            // Atomic exclusion (SOL-2 §18.6): reject an install while the target
            // instance is running or a launch is being prepared, and enforce
            // one-active-install. All checks share the state lock with the
            // registration below, so a launch cannot race between them.
            ensure_install_apply_allowed(&shared, &instance_id)?;
            shared.active_install_instances.insert(instance_id.clone());
        }

        let reporter = InstallProgressEmitter { app: app.clone() };
        // Register a panic-safe guard that always cleans up install markers.
        let guard = InstallActivityGuard {
            state: Arc::clone(&state),
            ctx,
            instance_id: instance_id.clone(),
            plan_id: plan_id.clone(),
        };
        let outcome = service.execute(&plan, &reporter, &cancel).await;
        // Manual cleanup on the normal path — the guard handles the panic path.
        {
            let mut shared = state.lock().await;
            shared.active_install_instances.remove(&instance_id);
        }
        guard.disarm();
        crate::snapshots::log_snapshot_retention(&instance_dir, "after install");
        Ok(outcome)
    }

    /// Cancel a running install.
    #[tauri::command]
    pub async fn cancel_install(app: tauri::AppHandle, plan_id: String) -> LauncherResult<()> {
        let ctx = crate::core_context(&app)?;

        if ctx.operation_manager.cancel_plan(&plan_id) {
            return Ok(());
        }
        Err(LauncherError::Generic {
            code: "ERR_INSTALL_NOT_ACTIVE".into(),
            message: "No active or pending install plan matches this identifier.".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{ensure_install_apply_allowed, ensure_launch_admitted};
    use crate::state::LauncherState;

    /// The desktop no longer answers "is this instance busy?" itself: a running
    /// process or launch marker is the core guard's business, and the adapter's
    /// remaining check is the one-active-install invariant.
    #[test]
    fn install_apply_leaves_running_and_launch_busy_to_the_core_guard() {
        let state = LauncherState::default();
        {
            let mut shared = state.blocking_lock();
            shared.running_processes.insert(
                1,
                crate::state::RunningProcess {
                    instance_id: "inst-a".into(),
                    pid: 42,
                    session_id: 1,
                },
            );
            shared.launch_reservations.insert("inst-a".into());
            shared.active_launches.insert("inst-a".into());
        }
        let shared = state.blocking_lock();
        assert!(ensure_install_apply_allowed(&shared, "inst-a").is_ok());
    }

    #[test]
    fn install_apply_rejects_competing_install_and_recovers_after_completion() {
        let state = LauncherState::default();
        {
            let mut shared = state.blocking_lock();
            shared.active_install_instances.insert("inst-a".into());
        }
        {
            let shared = state.blocking_lock();
            let err = ensure_install_apply_allowed(&shared, "inst-a").unwrap_err();
            assert_eq!(err.code(), "ERR_INSTALL_ACTIVE");
            // Post-rejection state: the marker is left untouched (the apply
            // never registered the competing transaction).
            assert!(shared.active_install_instances.contains("inst-a"));
        }
        // Cancellation/completion removes the marker; apply is allowed again.
        {
            let mut shared = state.blocking_lock();
            shared.active_install_instances.remove("inst-a");
        }
        let shared = state.blocking_lock();
        assert!(ensure_install_apply_allowed(&shared, "inst-a").is_ok());
        assert!(!shared.active_install_instances.contains("inst-a"));
    }

    // SOL-2 §19.3: launch admission is the inverse of install admission. A
    // launch must never start while the target has an active install, and an
    // install must never apply while the target has an active/reserved launch.

    #[test]
    fn launch_admission_rejects_active_install_for_target() {
        let state = LauncherState::default();
        {
            let mut shared = state.blocking_lock();
            shared.active_install_instances.insert("inst-a".into());
        }
        let shared = state.blocking_lock();
        let err = ensure_launch_admitted(&shared, "inst-a").unwrap_err();
        assert_eq!(err.code(), "ERR_LAUNCH_INSTALL_ACTIVE");
        // A different instance is not blocked by the target check.
        assert!(ensure_launch_admitted(&shared, "inst-b").is_ok());
    }

    #[test]
    fn launch_admission_catches_install_registered_between_preflight_and_reservation() {
        // Direct/recovery preflight runs, then an install registers, then the
        // reservation-block admission check must reject (the race Sol called out).
        let state = LauncherState::default();
        {
            let mut shared = state.blocking_lock();
            // Preflight sees neither a process nor a reservation...
            assert!(ensure_launch_admitted(&shared, "inst-a").is_ok());
            // ...an install registers in the gap...
            shared.active_install_instances.insert("inst-a".into());
        }
        {
            let shared = state.blocking_lock();
            // ...the reservation-block check (the final transition) rejects.
            let err = ensure_launch_admitted(&shared, "inst-a").unwrap_err();
            assert_eq!(err.code(), "ERR_LAUNCH_INSTALL_ACTIVE");
        }
    }

    #[test]
    fn mutual_exclusion_both_directions_with_cleanup_then_retry() {
        // Install registers first: launch is rejected, then install cleanup
        // permits a launch.
        let state = LauncherState::default();
        {
            let mut shared = state.blocking_lock();
            shared.active_install_instances.insert("inst-a".into());
        }
        {
            let shared = state.blocking_lock();
            assert_eq!(
                ensure_launch_admitted(&shared, "inst-a")
                    .unwrap_err()
                    .code(),
                "ERR_LAUNCH_INSTALL_ACTIVE"
            );
        }
        {
            let mut shared = state.blocking_lock();
            shared.active_install_instances.remove("inst-a");
            shared.active_launches.insert("inst-a".into());
        }
        {
            let shared = state.blocking_lock();
            // The launch marker no longer answers "busy" for install apply; the
            // core guard answers it for the whole delegated session.
            assert!(ensure_install_apply_allowed(&shared, "inst-a").is_ok());
            // Launch is permitted once the install is gone.
            assert!(ensure_launch_admitted(&shared, "inst-a").is_ok());
        }
        {
            let mut shared = state.blocking_lock();
            shared.active_launches.remove("inst-a");
        }
        let shared = state.blocking_lock();
        assert!(ensure_launch_admitted(&shared, "inst-a").is_ok());
        assert!(ensure_install_apply_allowed(&shared, "inst-a").is_ok());
    }
}
