//! Thin Tauri adapter for `agora_core::providers`.
//!
//! Every decision — which providers exist, whether one may be used, whether a
//! plan is safe to install — is core's. This module only finds the process's
//! plugin service, builds the registry, and moves data across IPC.

use crate::error::LauncherResult;
use agora_core::providers::{
    self, ProjectDetail, ProviderDescriptor, ProviderRegistry, VersionsRequest, VersionsResponse,
};
use agora_game_minecraft::providers::install;
use tauri::AppHandle;

/// The plugin service, when the user has plugins switched on. Providers work
/// without it — the official ones need no plugin runtime at all.
fn plugin_service(app: &AppHandle) -> Option<agora_core::plugins::PluginService> {
    let service = crate::plugins::service(app).ok()?;
    service.plugin_code_allowed().then_some(service)
}

/// Every provider this session knows about: Agora's own and any a plugin
/// contributes.
pub fn registry(app: &AppHandle) -> LauncherResult<ProviderRegistry> {
    let ctx = crate::core_context(app)?;
    let plugins = plugin_service(app);
    if let Some(service) = &plugins {
        // Picks up plugins installed or toggled since the service was built.
        let _ = service.reload();
    }
    Ok(ProviderRegistry::new(&ctx, plugins.as_ref()))
}

fn project_of(item_id: &str) -> LauncherResult<(String, String)> {
    providers::parse_item_id(item_id)
        .map(|(provider, project)| (provider.to_string(), project.to_string()))
        .ok_or_else(|| crate::error::LauncherError::Generic {
            code: "ERR_PROVIDER_ITEM".into(),
            message: format!("`{item_id}` is not a content-provider item."),
        })
}

#[tauri::command]
pub async fn list_content_providers(app: AppHandle) -> LauncherResult<Vec<ProviderDescriptor>> {
    Ok(registry(&app)?.descriptors())
}

/// Categories every usable provider offers, for Browse's category picker.
#[tauri::command]
pub async fn list_provider_categories(
    app: AppHandle,
) -> LauncherResult<Vec<providers::ProviderCategories>> {
    Ok(providers::categories(&registry(&app)?).await)
}

#[tauri::command]
pub async fn set_content_provider_enabled(
    app: AppHandle,
    provider_id: String,
    enabled: bool,
) -> LauncherResult<Vec<ProviderDescriptor>> {
    let ctx = crate::core_context(&app)?;
    let plugins = plugin_service(&app);
    let registry = registry(&app)?;
    providers::set_enabled(&ctx, &registry, plugins.as_ref(), &provider_id, enabled)?;
    Ok(self::registry(&app)?.descriptors())
}

#[tauri::command]
pub async fn provider_project(app: AppHandle, item_id: String) -> LauncherResult<ProjectDetail> {
    let (provider_id, project_id) = project_of(&item_id)?;
    registry(&app)?
        .usable(&provider_id)?
        .project(&project_id)
        .await
}

#[tauri::command]
pub async fn provider_versions(
    app: AppHandle,
    item_id: String,
    minecraft_version: Option<String>,
    loader: Option<String>,
) -> LauncherResult<VersionsResponse> {
    let (provider_id, project_id) = project_of(&item_id)?;
    registry(&app)?
        .usable(&provider_id)?
        .versions(VersionsRequest {
            project_id,
            minecraft_version,
            loader,
        })
        .await
}

/// What installing would involve, before anything is downloaded.
#[tauri::command]
pub async fn provider_install_preview(
    app: AppHandle,
    item_id: String,
    version_id: Option<String>,
    minecraft_version: Option<String>,
    loader: Option<String>,
) -> LauncherResult<install::PlanPreview> {
    let ctx = crate::core_context(&app)?;
    install::preview(
        &ctx,
        &registry(&app)?,
        &item_id,
        version_id.as_deref(),
        minecraft_version.as_deref().unwrap_or_default(),
        loader.as_deref().unwrap_or_default(),
    )
    .await
}

/// Install a catalog entry that pins one version of a provider's pack.
/// `accept_changed` is the user's answer to `ERR_PROVIDER_PACK_CHANGED`;
/// `allow_unverified` is the answer to `ERR_LOW_SECURITY_DISABLED` for this
/// install.
#[tauri::command]
pub async fn install_catalog_provider_pack(
    app: AppHandle,
    item_id: String,
    accept_changed: bool,
    instance_name: Option<String>,
    allow_unverified: Option<bool>,
) -> LauncherResult<agora_game_minecraft::import::ImportResult> {
    let ctx = crate::core_context(&app)?;
    install::install_catalog_pack(
        &ctx,
        &registry(&app)?,
        &item_id,
        accept_changed,
        instance_name.as_deref(),
        allow_unverified.unwrap_or(false),
    )
    .await
}

/// Install a provider's modpack as a new instance.
#[tauri::command]
pub async fn provider_install_pack(
    app: AppHandle,
    item_id: String,
    version_id: Option<String>,
    instance_name: Option<String>,
    allow_unverified: Option<bool>,
) -> LauncherResult<agora_game_minecraft::import::ImportResult> {
    let ctx = crate::core_context(&app)?;
    install::install_pack(
        &ctx,
        &registry(&app)?,
        &item_id,
        version_id.as_deref(),
        instance_name.as_deref(),
        allow_unverified.unwrap_or(false),
    )
    .await
}

// ---------------------------------------------------------------------------
// Phase: Rust-backed browse cache (Modrinth + registry, paginated)
// ---------------------------------------------------------------------------

/// Search browse items — the curated catalog plus every usable content
/// provider, merged, ranked and cached in core. Returns the first page.
///
/// The orchestration lives in `agora_game_minecraft::providers::browse`; this command
/// only supplies the provider registry and the shared cache.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn browse_search(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::state::LauncherState>,
    query_key: String,
    query: Option<String>,
    content_type: Option<String>,
    category: Option<String>,
    sort: Option<String>,
    mc_version: Option<String>,
    loader: Option<String>,
    // Only Agora catalog packs marked as Kits (MASTER_SPEC §34.1 item 5).
    kits_only: Option<bool>,
    provider_filters: Option<
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, Vec<String>>>,
    >,
) -> LauncherResult<agora_game_minecraft::providers::browse::BrowseResult> {
    let ctx = crate::core_context(&app)?;
    let registry = registry(&app)?;
    let s = state.lock().await;
    agora_game_minecraft::providers::browse::search(
        &ctx,
        &registry,
        &s.browse_cache,
        agora_game_minecraft::providers::browse::BrowseRequest {
            query_key,
            query,
            content_type,
            category,
            sort,
            mc_version,
            loader,
            kits_only: kits_only.unwrap_or(false),
            provider_filters: provider_filters.unwrap_or_default(),
        },
    )
    .await
}

/// Load a specific page from the browse cache, asking providers for more
/// when the requested page is not yet cached.
#[tauri::command]
pub async fn browse_load_more(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::state::LauncherState>,
    query_key: String,
    // The 0-indexed page the frontend wants to display next.
    page_index: usize,
) -> LauncherResult<agora_game_minecraft::providers::browse::BrowseResult> {
    let ctx = crate::core_context(&app)?;
    let registry = registry(&app)?;
    let s = state.lock().await;
    agora_game_minecraft::providers::browse::load_more(
        &ctx,
        &registry,
        &s.browse_cache,
        &query_key,
        page_index,
    )
    .await
}

/// Get a specific page from the browse cache.
#[tauri::command]
pub async fn browse_page(
    state: tauri::State<'_, crate::state::LauncherState>,
    query_key: String,
    page: usize,
) -> LauncherResult<agora_game_minecraft::browse_cache::BrowsePage> {
    let s = state.lock().await;
    if s.browse_cache.read().await.query_key != query_key {
        return Err(crate::error::LauncherError::Generic {
            code: "ERR_BROWSE_STALE".into(),
            message: "Browse query changed before pagination completed.".into(),
        });
    }
    Ok(agora_game_minecraft::browse_cache::get_page(&s.browse_cache, page).await)
}
