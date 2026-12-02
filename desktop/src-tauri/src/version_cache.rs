use crate::models::ModVersionCandidate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::sync::RwLock;

pub const VERSION_PAGE_SIZE: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModVersionPage {
    pub items: Vec<ModVersionCandidate>,
    pub has_more: bool,
    pub total: usize,
}

#[derive(Debug, Clone)]
pub struct VersionListEntry {
    pub item_id: String,
    pub mc_version: String,
    pub loader: String,
    pub source_identifier: String,
    pub download_strategy: String,
    pub versions: Vec<ModVersionCandidate>,
    pub total_pages: u32,
    pub pages_fetched: BTreeSet<u32>,
}

#[derive(Debug, Default)]
pub struct VersionCacheInner {
    pub entry: Option<VersionListEntry>,
}

pub type SharedVersionCache = Arc<RwLock<VersionCacheInner>>;

pub fn new_cache() -> SharedVersionCache {
    Arc::new(RwLock::new(VersionCacheInner::default()))
}

/// Replace the cache entry with a fresh set of versions (first load).
#[allow(clippy::too_many_arguments)]
pub async fn load_versions(
    cache: &SharedVersionCache,
    item_id: &str,
    mc_version: &str,
    loader: &str,
    source_identifier: &str,
    download_strategy: &str,
    versions: Vec<ModVersionCandidate>,
    total_pages: u32,
    pages_fetched: BTreeSet<u32>,
) {
    let mut c = cache.write().await;
    c.entry = Some(VersionListEntry {
        item_id: item_id.to_string(),
        mc_version: mc_version.to_string(),
        loader: loader.to_string(),
        source_identifier: source_identifier.to_string(),
        download_strategy: download_strategy.to_string(),
        versions,
        total_pages,
        pages_fetched,
    });
}

/// Append more candidates (from additional GitHub pages) into an existing
/// cache entry and re-sort by compatibility.  Returns the new total.
pub async fn extend_versions(
    cache: &SharedVersionCache,
    item_id: &str,
    mc_version: &str,
    loader: &str,
    mut more: Vec<ModVersionCandidate>,
    page_numbers: &[u32],
) -> Option<usize> {
    let mut c = cache.write().await;
    if let Some(ref mut entry) = c.entry {
        if entry.item_id == item_id && entry.mc_version == mc_version && entry.loader == loader {
            entry.versions.append(&mut more);
            // Re-sort: tier → channel (stable first unless date-only) → date
            entry.versions.sort_by(|a, b| {
                let tier = |v: &ModVersionCandidate| -> u8 {
                    match v.version_compat.as_str() {
                        "compatible" => 0,
                        "major_match" => 1,
                        _ => 2,
                    }
                };
                let ta = tier(a);
                let tb = tier(b);
                let tier_ord = ta.cmp(&tb);
                if tier_ord != std::cmp::Ordering::Equal {
                    return tier_ord;
                }
                // Preserve is_prerelease ordering (stable first) for default mode.
                // version_sort_by_date is checked at the resolver level for initial
                // loads; here we keep stable-first as the deterministic re-sort.
                let ca = if a.is_prerelease { 1 } else { 0 };
                let cb = if b.is_prerelease { 1 } else { 0 };
                let chan_ord = ca.cmp(&cb);
                if chan_ord != std::cmp::Ordering::Equal {
                    return chan_ord;
                }
                b.release_date
                    .as_deref()
                    .unwrap_or("")
                    .cmp(a.release_date.as_deref().unwrap_or(""))
            });
            for &p in page_numbers {
                entry.pages_fetched.insert(p);
            }
            return Some(entry.versions.len());
        }
    }
    None
}

pub async fn get_page(
    cache: &SharedVersionCache,
    item_id: &str,
    mc_version: &str,
    loader: &str,
    page: usize,
) -> Option<ModVersionPage> {
    let c = cache.read().await;
    if let Some(ref entry) = c.entry {
        if entry.item_id == item_id && entry.mc_version == mc_version && entry.loader == loader {
            let total = entry.versions.len();
            let start = page * VERSION_PAGE_SIZE;
            let end = std::cmp::min(start + VERSION_PAGE_SIZE, total);
            let items = if start < total {
                entry.versions[start..end].to_vec()
            } else {
                Vec::new()
            };
            let all_fetched = entry.pages_fetched.len() as u32 >= entry.total_pages;
            let has_more = if all_fetched {
                end < total
            } else {
                // There are still unfetched GitHub pages — we may have more data
                true
            };
            return Some(ModVersionPage {
                items,
                has_more,
                total,
            });
        }
    }
    None
}

/// Return a clone of the cache entry metadata, or `None` if no entry or the
/// key doesn't match.
pub async fn get_entry(
    cache: &SharedVersionCache,
    item_id: &str,
    mc_version: &str,
    loader: &str,
) -> Option<VersionListEntry> {
    let c = cache.read().await;
    if let Some(ref entry) = c.entry {
        if entry.item_id == item_id && entry.mc_version == mc_version && entry.loader == loader {
            return Some(entry.clone());
        }
    }
    None
}

pub async fn invalidate(cache: &SharedVersionCache) {
    let mut c = cache.write().await;
    c.entry = None;
}

/// Global version list cache for paginated mod version resolution.
static VERSION_CACHE: std::sync::LazyLock<SharedVersionCache> = std::sync::LazyLock::new(new_cache);

/// List available mod versions for a registry item, resolving live data from
/// the upstream source (GitHub Releases or Modrinth).  Uses a bi-directional
/// initial fetch: page 1 (newest) first, then tail pages (oldest) when the
/// user's MC version isn't found on the first page, so older-version users
/// see compatible versions at the top without scrolling through hundreds of
/// newer releases.
///
/// The result is cached and the first page is returned immediately.  Remaining
/// pages are fetched lazily via `list_mod_versions_load_more`.
#[tauri::command]
pub async fn list_mod_versions(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: Option<String>,
    item_id: String,
) -> crate::error::LauncherResult<ModVersionPage> {
    // When no instance is provided (e.g. the Versions tab browsing without
    // an instance selected), use empty strings so all releases are fetched
    // without compatibility filtering.
    let (mc_ver, loader) = match &instance_id {
        Some(id) => {
            let inst = crate::mod_install::load_instance_info(&app, id)?;
            (inst.minecraft_version, inst.loader)
        }
        None => (String::new(), String::new()),
    };
    let item = crate::mod_install::load_registry_item(&app, &item_id)?;

    // A GitHub source gets the paginated release browser; everything else
    // resolves through the generic path, which walks the item's sources in
    // order.
    let listing = crate::mod_install::version_listing_source(&app, &item)?;
    let listing_strategy = listing
        .as_ref()
        .map(|source| source.strategy.as_str())
        .unwrap_or("");

    match listing_strategy {
        "github_release" => {
            let repo = listing
                .as_ref()
                .map(|source| source.identifier.clone())
                .unwrap_or_default();
            let (all_versions, total_pages, pages_fetched) =
                crate::mod_install::resolve_github_releases_initial(&app, &repo, &mc_ver, &loader)
                    .await?;
            let pages_set: BTreeSet<u32> = pages_fetched.into_iter().collect();
            let total = all_versions.len();
            load_versions(
                &VERSION_CACHE,
                &item_id,
                &mc_ver,
                &loader,
                &repo,
                listing_strategy,
                all_versions,
                total_pages,
                pages_set,
            )
            .await;
            let page = get_page(&VERSION_CACHE, &item_id, &mc_ver, &loader, 0)
                .await
                .unwrap_or_else(|| ModVersionPage {
                    items: Vec::new(),
                    has_more: false,
                    total,
                });
            Ok(page)
        }
        // Every other strategy returns its whole list in one shot (no
        // pagination). `mc_ver`/`loader` are empty when no instance is
        // selected, which asks each source for its unfiltered version list.
        _ => {
            let all_versions =
                crate::mod_install::list_mod_versions_for(&app, &item_id, &mc_ver, &loader).await?;
            let total = all_versions.len();
            let pages_set: BTreeSet<u32> = [1].into_iter().collect();
            // Record the source that actually produced the list, so a later
            // "load more" targets that source rather than the item's primary.
            let resolved = all_versions
                .first()
                .and_then(|candidate| {
                    Some((
                        candidate.source_identifier.clone()?,
                        candidate.source_strategy.clone()?,
                    ))
                })
                .unwrap_or_else(|| {
                    (
                        listing
                            .as_ref()
                            .map(|source| source.identifier.clone())
                            .unwrap_or_else(|| item.source_identifier.clone()),
                        listing_strategy.to_string(),
                    )
                });
            load_versions(
                &VERSION_CACHE,
                &item_id,
                &mc_ver,
                &loader,
                &resolved.0,
                &resolved.1,
                all_versions,
                1,
                pages_set,
            )
            .await;
            let page = get_page(&VERSION_CACHE, &item_id, &mc_ver, &loader, 0)
                .await
                .unwrap_or_else(|| ModVersionPage {
                    items: Vec::new(),
                    has_more: false,
                    total,
                });
            Ok(page)
        }
    }
}

/// Load the next page of mod versions from the cache.  If the cache doesn't
/// have enough data yet, it fetches the next batch of GitHub pages lazily
/// and extends the cache before returning.
#[tauri::command]
pub async fn list_mod_versions_load_more(
    app: tauri::AppHandle,
    _state: tauri::State<'_, crate::state::LauncherState>,
    instance_id: Option<String>,
    item_id: String,
    page: usize,
) -> crate::error::LauncherResult<ModVersionPage> {
    let (mc_ver, loader) = match &instance_id {
        Some(id) => {
            let inst = crate::mod_install::load_instance_info(&app, id)?;
            (inst.minecraft_version, inst.loader)
        }
        None => (String::new(), String::new()),
    };

    // Check if the cache already has enough data for this page.
    if let Some(page_data) = get_page(&VERSION_CACHE, &item_id, &mc_ver, &loader, page).await {
        let need_more = page_data.items.is_empty() && page_data.has_more;
        if !need_more {
            return Ok(page_data);
        }
    }

    // Cache miss or empty page — fetch more pages from whichever source built
    // this entry. The item's primary source is not necessarily that source.
    let entry = get_entry(&VERSION_CACHE, &item_id, &mc_ver, &loader).await;
    let (pages_fetched, total_pages, source_identifier) = match &entry {
        Some(e) => (
            e.pages_fetched.clone(),
            e.total_pages,
            e.source_identifier.clone(),
        ),
        None => {
            // Shouldn't happen if list_mod_versions was called first,
            // but guard against it.
            return Err(crate::error::LauncherError::Generic {
                code: "ERR_VERSION_CACHE_MISS".to_string(),
                message: "Version cache is empty. Call list_mod_versions first.".to_string(),
            });
        }
    };

    // Build the set of unfetched page numbers.
    let to_fetch: Vec<u32> = (2..=total_pages)
        .filter(|p| !pages_fetched.contains(p))
        .collect();

    if to_fetch.is_empty() {
        // All pages already fetched — nothing more to load.
        return get_page(&VERSION_CACHE, &item_id, &mc_ver, &loader, page)
            .await
            .ok_or_else(|| crate::error::LauncherError::Generic {
                code: "ERR_VERSION_CACHE_MISS".to_string(),
                message: "Cache entry vanished.".to_string(),
            });
    }

    // Fetch the next up-to-3 unfetched pages concurrently.
    let batch: Vec<u32> = to_fetch.into_iter().take(3).collect();

    let results = crate::mod_install::fetch_github_versions_batch(
        &app,
        &source_identifier,
        &mc_ver,
        &loader,
        &batch,
    )
    .await?;

    let page_nums: Vec<u32> = results.iter().map(|(p, _)| *p).collect();
    let mut all_more: Vec<ModVersionCandidate> = Vec::new();
    for (_p, cands) in results {
        all_more.extend(cands);
    }

    extend_versions(
        &VERSION_CACHE,
        &item_id,
        &mc_ver,
        &loader,
        all_more,
        &page_nums,
    )
    .await;

    // Now try again for the requested page.
    get_page(&VERSION_CACHE, &item_id, &mc_ver, &loader, page)
        .await
        .ok_or_else(|| crate::error::LauncherError::Generic {
            code: "ERR_VERSION_CACHE_MISS".to_string(),
            message: "Cache entry vanished after extend.".to_string(),
        })
}
