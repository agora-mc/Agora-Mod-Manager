//! The offline library: every stored item with its saved description, and which instances use it.
//!
//! Every command here is a thin adapter over `agora_core::library`. The listing reads no network;
//! the icon commands save a shown icon's bytes so it can be shown again offline.

use serde::Serialize;

use agora_core::content_store::ContentError;
use agora_core::library as core_library;

use super::error::{GamesError, CORE_FAILED, TASK_FAILED};

/// One instance that has a library item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryInstanceRow {
    pub instance_id: String,
    pub name: String,
    pub game_id: String,
}

/// One row of the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryRow {
    pub item_id: String,
    pub name: String,
    /// `None` means no description was saved. It is never filled with invented text.
    pub description: Option<String>,
    pub version: Option<String>,
    pub game_id: Option<String>,
    /// Every game the item is tied to; empty means "not tied to a game".
    pub game_ids: Vec<String>,
    pub page_url: Option<String>,
    /// The saved icon's object hash. Its bytes are fetched only by `games_library_icon`, when the
    /// row that needs it renders.
    pub icon_sha256: Option<String>,
    pub source_kind: String,
    pub source_label: String,
    /// The catalog strategy behind the item, when it came from a catalog entry. `manual_link`
    /// means Agora cannot check the page for new versions.
    pub catalog_strategy: Option<String>,
    pub instances: Vec<LibraryInstanceRow>,
    pub file_count: usize,
    pub total_size: u64,
    pub added_at_unix_ms: i64,
    pub plugin_files: Vec<String>,
    pub has_installer: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DamagedLibraryRow {
    pub item_id: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryListing {
    pub items: Vec<LibraryRow>,
    pub damaged: Vec<DamagedLibraryRow>,
    pub warnings: Vec<String>,
}

/// An instance the library can add an item to, with the game it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryInstanceOption {
    pub instance_id: String,
    pub name: String,
    pub game_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryInstanceOptions {
    pub instances: Vec<LibraryInstanceOption>,
    pub warnings: Vec<String>,
}

/// One item no instance uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnusedItemRow {
    pub item_id: String,
    pub name: String,
    pub total_size: u64,
    pub game_id: Option<String>,
    pub game_ids: Vec<String>,
}

/// Items no instance uses, with their total size and any manifest that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnusedListing {
    pub items: Vec<UnusedItemRow>,
    pub total_size: u64,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryIconCached {
    pub saved: bool,
    /// How many stored items were given the icon (one for an item, possibly several for a
    /// catalog entry).
    pub matched: usize,
    pub icon_data_url: Option<String>,
}

/// What "Fill in missing details" did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryFillReport {
    pub considered: usize,
    pub updated: usize,
    pub skipped: Vec<LibraryFillSkip>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryFillSkip {
    pub item_id: String,
    pub name: String,
    pub reason: String,
}

fn library_error(error: ContentError) -> GamesError {
    GamesError::new(CORE_FAILED, error.to_string())
}

/// Fill missing descriptions, names, versions, page links and icons from the provider. Uses the
/// same batched lookup as a pack import; Modrinth's Privacy switch and Lockdown Mode still apply.
#[tauri::command]
pub async fn games_library_fill_details(
    app: tauri::AppHandle,
) -> Result<LibraryFillReport, GamesError> {
    tokio::task::spawn_blocking(move || -> Result<LibraryFillReport, GamesError> {
        let ctx = crate::core_context(&app)?;
        let source =
            agora_game_minecraft::metadata_source::ModrinthMetadataSource::new(ctx.clone());
        let report = core_library::fill_missing_details(&ctx, &source).map_err(library_error)?;
        Ok(LibraryFillReport {
            considered: report.considered,
            updated: report.updated,
            skipped: report
                .skipped
                .into_iter()
                .map(|skip| LibraryFillSkip {
                    item_id: skip.item_id,
                    name: skip.name,
                    reason: skip.reason,
                })
                .collect(),
            warnings: report.warnings,
        })
    })
    .await
    .map_err(|_| GamesError::new(TASK_FAILED, "Filling in details did not finish."))?
}

/// Every item in the content store with its saved metadata and the instances that use it. Makes no
/// network request, and carries no image bytes: the row asks for its icon by hash.
#[tauri::command]
pub async fn games_library_list(app: tauri::AppHandle) -> Result<LibraryListing, GamesError> {
    tokio::task::spawn_blocking(move || -> Result<LibraryListing, GamesError> {
        let ctx = crate::core_context(&app)?;
        let listing = core_library::list(&ctx).map_err(library_error)?;
        let items = listing
            .items
            .into_iter()
            .map(|item| LibraryRow {
                item_id: item.item_id,
                name: item.name,
                description: item.description,
                version: item.version,
                game_id: item.game_id,
                game_ids: item.game_ids,
                page_url: item.page_url,
                icon_sha256: item.icon_sha256,
                source_kind: item.source_kind.to_string(),
                source_label: item.source_label,
                catalog_strategy: item.catalog_strategy,
                instances: item
                    .instances
                    .into_iter()
                    .map(|instance| LibraryInstanceRow {
                        instance_id: instance.instance_id,
                        name: instance.name,
                        game_id: instance.game_id,
                    })
                    .collect(),
                file_count: item.file_count,
                total_size: item.total_size,
                added_at_unix_ms: item.added_at_unix_ms,
                plugin_files: item.plugin_files,
                has_installer: item.has_installer,
            })
            .collect();
        Ok(LibraryListing {
            items,
            damaged: listing
                .damaged
                .into_iter()
                .map(|record| DamagedLibraryRow {
                    item_id: record.item_id,
                    message: record.error,
                })
                .collect(),
            warnings: listing.warnings,
        })
    })
    .await
    .map_err(|_| GamesError::new(TASK_FAILED, "Reading the library did not finish."))?
}

/// Every item no instance uses, so the Library can offer to free the space. Removal still goes
/// through `games_content_remove`, which refuses an item an instance uses or a store with an
/// unreadable instance manifest.
#[tauri::command]
pub async fn games_library_unused(app: tauri::AppHandle) -> Result<UnusedListing, GamesError> {
    tokio::task::spawn_blocking(move || -> Result<UnusedListing, GamesError> {
        let ctx = crate::core_context(&app)?;
        let listing = core_library::list_unused(&ctx).map_err(library_error)?;
        Ok(UnusedListing {
            items: listing
                .items
                .into_iter()
                .map(|item| UnusedItemRow {
                    item_id: item.item_id,
                    name: item.name,
                    total_size: item.total_size,
                    game_id: item.game_id,
                    game_ids: item.game_ids,
                })
                .collect(),
            total_size: listing.total_size,
            warnings: listing.warnings,
        })
    })
    .await
    .map_err(|_| GamesError::new(TASK_FAILED, "Reading the unused items did not finish."))?
}

/// One saved icon's bytes as a `data:` URL. Only the store's objects are read, the hash is
/// validated, and the read is size-capped. A damaged or missing object is an error, not a blank
/// icon that hides the problem.
#[tauri::command]
pub async fn games_library_icon(
    app: tauri::AppHandle,
    sha256: String,
) -> Result<Option<String>, GamesError> {
    let sha256 = sha256.trim().to_string();
    if sha256.is_empty() {
        return Err(GamesError::new("invalid_input", "An icon hash is needed."));
    }
    tokio::task::spawn_blocking(move || -> Result<Option<String>, GamesError> {
        let ctx = crate::core_context(&app)?;
        let icon = core_library::read_icon_by_hash(&ctx, &sha256).map_err(library_error)?;
        Ok(icon.map(|icon| icon.to_data_url()))
    })
    .await
    .map_err(|_| GamesError::new(TASK_FAILED, "Reading the icon did not finish."))?
}

/// Every instance of every game, so the Add-to-instance picker can offer the ones of the item's
/// game. A source that cannot be read is a warning, not a shorter list the user cannot explain.
#[tauri::command]
pub async fn games_library_instances(
    app: tauri::AppHandle,
) -> Result<LibraryInstanceOptions, GamesError> {
    tokio::task::spawn_blocking(move || -> Result<LibraryInstanceOptions, GamesError> {
        let ctx = crate::core_context(&app)?;
        let (instances, warnings) = agora_core::game_instance::list_all(&ctx);
        Ok(LibraryInstanceOptions {
            instances: instances
                .into_iter()
                .map(|instance| LibraryInstanceOption {
                    instance_id: instance.instance_id,
                    name: instance.name,
                    game_id: instance.game.as_str().to_string(),
                })
                .collect(),
            warnings,
        })
    })
    .await
    .map_err(|_| GamesError::new(TASK_FAILED, "Reading the instances did not finish."))?
}

/// Save an icon shown from `url`. Give `item_id` for one item, or `catalog_id` to save it on every
/// item that came from that catalog entry. A download or image failure is `saved: false`, never an
/// error for the page.
#[tauri::command]
pub async fn games_library_cache_icon(
    app: tauri::AppHandle,
    item_id: Option<String>,
    catalog_id: Option<String>,
    url: String,
) -> Result<LibraryIconCached, GamesError> {
    let item_id = item_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty());
    let catalog_id = catalog_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty());
    let url = url.trim().to_string();
    if url.is_empty() || (item_id.is_none() && catalog_id.is_none()) {
        return Err(GamesError::new(
            "invalid_input",
            "An icon needs a URL and an item or catalog entry.",
        ));
    }

    let ctx = crate::core_context(&app)?;
    if let Some(item_id) = item_id {
        let saved = core_library::fetch_icon(&ctx, &item_id, &url)
            .await
            .map_err(library_error)?;
        let icon_data_url = core_library::read_icon(&ctx, &item_id)
            .ok()
            .flatten()
            .map(|icon| icon.to_data_url());
        return Ok(LibraryIconCached {
            saved,
            matched: usize::from(saved),
            icon_data_url,
        });
    }

    let catalog_id = catalog_id.expect("checked above");
    let matched = core_library::fetch_icon_for_catalog(&ctx, &catalog_id, &url)
        .await
        .map_err(library_error)?;
    Ok(LibraryIconCached {
        saved: matched > 0,
        matched,
        icon_data_url: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The listing the Library page parses (desktop/src/features/library/api.ts) is pinned by one
    /// fixture both sides read: this test serializes a real reply and compares it with the file,
    /// and the TypeScript test feeds the same file to the page's parser. A field one side adds
    /// without the other fails one of the two (the page once required `catalogStrategy`, which
    /// this command never sent, so every non-empty library failed to load).
    #[test]
    fn the_library_listing_replies_in_the_shape_the_page_parses() {
        let listing = LibraryListing {
            items: vec![LibraryRow {
                item_id: "skyui".into(),
                name: "SkyUI".into(),
                description: None,
                version: Some("5.2".into()),
                game_id: Some("skyrim-se".into()),
                game_ids: vec!["skyrim-se".into()],
                page_url: None,
                icon_sha256: None,
                source_kind: "catalog".into(),
                source_label: "Catalog entry: SkyUI".into(),
                catalog_strategy: Some("manual_link".into()),
                instances: vec![LibraryInstanceRow {
                    instance_id: "sky1".into(),
                    name: "Skyrim One".into(),
                    game_id: "skyrim-se".into(),
                }],
                file_count: 3,
                total_size: 1024,
                added_at_unix_ms: 1_764_806_400_000,
                plugin_files: vec!["SkyUI_SE.esp".into()],
                has_installer: false,
            }],
            damaged: vec![DamagedLibraryRow {
                item_id: "broken".into(),
                message: "the record could not be read".into(),
            }],
            warnings: vec!["an instance manifest could not be read".into()],
        };
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../src/features/library/fixtures/library-listing.json");
        let fixture: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{} could not be read: {error}", path.display())),
        )
        .expect("the fixture is JSON");
        assert_eq!(
            serde_json::to_value(listing).expect("the reply serializes"),
            fixture
        );
    }
}
