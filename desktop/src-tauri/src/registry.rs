//! Re-exports of `agora_core::registry` functions/types for
//! backward-compatible `crate::registry::*` resolution in callers.

pub use agora_core::registry::{
    browse_items, get_all_mod_aliases, get_curated_annotation, get_item_by_id, get_known_conflicts,
    get_manifest_dependencies, list_categories, list_mod_reviews, pack_mods_for_pack,
    resolve_alias, row_to_item, CategoryInfo, CuratedAnnotation, KnownConflict, ManifestDeps,
    ModReview, PackModRow, RegistryItem, SortOption, REGISTRY_ITEM_COLUMNS,
};

pub mod commands {
    use crate::error::{LauncherError, LauncherResult};
    use crate::registry::{
        CategoryInfo, CuratedAnnotation, ModReview, PackModRow, RegistryItem, SortOption,
    };
    use crate::state::LauncherState;

    /// How many Technic packs to pull per browse query.
    ///
    /// Kept small on purpose: Technic's search returns only names, so each hit costs
    /// an extra detail round-trip to get its install/rating counts and tier.
    /// Curated download strategies the user has enabled (Axis A: curated content,
    /// opt-out per source). A missing setting defaults to ON so curated content
    /// never silently vanishes. Separate from live third-party browsing settings.
    fn curated_strategies_from_settings(app: &tauri::AppHandle) -> Vec<String> {
        crate::core_context(app)
            .map(|ctx| agora_game_minecraft::providers::browse::enabled_curated_strategies(&ctx))
            .unwrap_or_else(|_| {
                agora_core::registry::CURATED_DOWNLOAD_STRATEGIES
                    .iter()
                    .map(|strategy| strategy.to_string())
                    .collect()
            })
    }

    /// Browse registry items with typed filters (replaces raw-SQL queryRegistry).
    ///
    /// Curated-source visibility is driven by the per-source settings
    /// (`curated_source_<strategy>_enabled`, default on); live third-party
    /// browsing is gated separately.
    #[allow(clippy::too_many_arguments)]
    #[tauri::command]
    pub async fn browse_items(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        content_type: Option<String>,
        category: Option<String>,
        sort: Option<SortOption>,
        mc_version: Option<String>,
        loader: Option<String>,
        limit: Option<i64>,
    ) -> LauncherResult<Vec<RegistryItem>> {
        let curated_strategies = curated_strategies_from_settings(&app);
        tokio::task::spawn_blocking(move || {
            let ctx = crate::core_context(&app)?;
            let svc = agora_core::registry::RegistryService::new(ctx);
            svc.browse_items(
                content_type.as_deref(),
                category.as_deref(),
                &sort.unwrap_or_default(),
                &curated_strategies,
                mc_version.as_deref(),
                loader.as_deref(),
                None,
                false,
                limit.unwrap_or(100),
            )
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_REGISTRY_QUERY".to_string(),
            message: "Registry query task failed.".to_string(),
        })?
    }

    /// "For You" recommendations: boost uninstalled mods whose categories overlap
    /// with the user's installed mods (§6.2). Delegates to core
    /// [`RegistryService::for_you_items`] for all business logic.
    #[allow(clippy::too_many_arguments)]
    #[tauri::command]
    pub async fn for_you_items(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        mc_version: Option<String>,
        loader: Option<String>,
        limit: Option<i64>,
        modrinth_categories: Option<Vec<String>>,
        query: Option<String>,
    ) -> LauncherResult<Vec<RegistryItem>> {
        let limit = limit.unwrap_or(50).clamp(1, 500);
        let curated_strategies = curated_strategies_from_settings(&app);
        tokio::task::spawn_blocking(move || {
            let ctx = crate::core_context(&app)?;
            let svc = agora_core::registry::RegistryService::new(ctx);
            svc.for_you_items(
                &curated_strategies,
                mc_version.as_deref(),
                loader.as_deref(),
                limit,
                modrinth_categories.as_deref(),
                query.as_deref(),
            )
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_REGISTRY_QUERY".to_string(),
            message: "Registry query task failed.".to_string(),
        })?
    }

    /// Look up a curated annotation for a registry item by its registry id.
    #[tauri::command]
    pub async fn get_curated_annotation(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        item_id: String,
    ) -> LauncherResult<Option<CuratedAnnotation>> {
        tokio::task::spawn_blocking(move || {
            let ctx = crate::core_context(&app)?;
            let svc = agora_core::registry::RegistryService::new(ctx);
            svc.get_curated_annotation(&item_id)
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_REGISTRY_QUERY".to_string(),
            message: "Registry query task failed.".to_string(),
        })?
    }

    /// Fetch a single registry item by ID.
    #[tauri::command]
    pub async fn get_registry_item(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        item_id: String,
    ) -> LauncherResult<Option<RegistryItem>> {
        tokio::task::spawn_blocking(move || {
            let ctx = crate::core_context(&app)?;
            let svc = agora_core::registry::RegistryService::new(ctx);
            svc.get_item_by_id(&item_id)
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_REGISTRY_QUERY".to_string(),
            message: "Registry query task failed.".to_string(),
        })?
    }

    /// List all categories from the registry.
    #[tauri::command]
    pub async fn list_categories(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
    ) -> LauncherResult<Vec<CategoryInfo>> {
        tokio::task::spawn_blocking(move || {
            let ctx = crate::core_context(&app)?;
            let svc = agora_core::registry::RegistryService::new(ctx);
            svc.list_categories()
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_REGISTRY_QUERY".to_string(),
            message: "Registry query task failed.".to_string(),
        })?
    }

    /// List all mods in a pack.
    #[tauri::command]
    pub async fn list_pack_mods(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        pack_id: String,
    ) -> LauncherResult<Vec<PackModRow>> {
        tokio::task::spawn_blocking(move || {
            let ctx = crate::core_context(&app)?;
            let svc = agora_core::registry::RegistryService::new(ctx);
            svc.pack_mods_for_pack(&pack_id)
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_REGISTRY_QUERY".to_string(),
            message: "Pack mods query task failed.".to_string(),
        })?
    }

    /// A curated pack's locked releases, newest first.
    #[tauri::command]
    pub async fn list_pack_versions(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        pack_id: String,
    ) -> LauncherResult<Vec<agora_core::registry::PackVersionRow>> {
        tokio::task::spawn_blocking(move || {
            let ctx = crate::core_context(&app)?;
            agora_game_minecraft::curated_pack::CuratedPackService::new(ctx).versions(&pack_id)
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_REGISTRY_QUERY".to_string(),
            message: "Pack versions query task failed.".to_string(),
        })?
    }

    /// Resolve a curated pack (a locked release or the flexible recipe) into the
    /// mods to install, plus any that were dropped or that block the install.
    /// Read-only: the returned plan feeds a normal batch-install review.
    #[tauri::command]
    pub async fn plan_curated_pack(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        pack_id: String,
        selection: agora_game_minecraft::curated_pack::CuratedPackSelection,
    ) -> LauncherResult<agora_game_minecraft::curated_pack::CuratedPackPlan> {
        let ctx = crate::core_context(&app)?;
        agora_game_minecraft::curated_pack::CuratedPackService::new(ctx)
            .plan(&pack_id, &selection)
            .await
    }

    /// Load parsed curator reviews for a single registry item.
    #[tauri::command]
    pub async fn list_mod_reviews(
        app: tauri::AppHandle,
        _state: tauri::State<'_, LauncherState>,
        item_id: String,
    ) -> LauncherResult<Vec<ModReview>> {
        tokio::task::spawn_blocking(move || {
            let ctx = crate::core_context(&app)?;
            let svc = agora_core::registry::RegistryService::new(ctx);
            svc.list_mod_reviews(item_id)
        })
        .await
        .map_err(|_| LauncherError::Generic {
            code: "ERR_REGISTRY_QUERY".to_string(),
            message: "Mod reviews query task failed.".to_string(),
        })?
    }

    /// An image linked from community-written About text, as a `data:` URL.
    /// Core fetches it from any public host and confirms from its bytes that it is
    /// an image before the page can display it; see `agora_core::community_image`.
    #[tauri::command]
    pub async fn fetch_community_image(
        app: tauri::AppHandle,
        url: String,
    ) -> LauncherResult<String> {
        let ctx = crate::core_context(&app)?;
        let image = agora_core::community_image::fetch(&ctx, &url).await?;
        Ok(image.to_data_url())
    }
}
