//! Merging a catalog entry whose source is `provider_pack` (§34.1 item 5): it goes through the
//! same curator check as creating an instance from it, never the ordinary provider path.

use super::*;
use crate::pack_service::CatalogSelection;
use crate::providers::install::{self, ProviderRegistry, ResolveRequest};
use agora_core::providers::{ContentProvider, ProviderDescriptor, ProviderOrigin, ProviderPage};
use agora_game_api::GameHost;
use agora_plugin_api::provider::{
    FileHashes, InstallPlan, PackFile, PackPlan, PlannedDownload, ProjectDetail, ProviderSort,
    SearchRequest, VersionsRequest, VersionsResponse,
};
use async_trait::async_trait;
use std::sync::Arc;

const PROVIDER: &str = "acme.packs/source";

struct OnePack;

fn served_plan() -> InstallPlan {
    InstallPlan::Pack(PackPlan {
        name: "Cozy".into(),
        version_id: "v1".into(),
        version_number: Some("1.0.0".into()),
        minecraft_version: "1.21".into(),
        loader: "fabric".into(),
        loader_version: "0.15.0".into(),
        files: vec![PackFile {
            path: "mods/cozy.jar".into(),
            download: PlannedDownload {
                url: "https://127.0.0.1/cozy.jar".into(),
                filename: "cozy.jar".into(),
                size: Some(4),
                hashes: FileHashes {
                    sha512: Some("a".repeat(128)),
                    ..Default::default()
                },
            },
        }],
        overrides: None,
    })
}

#[async_trait]
impl ContentProvider for OnePack {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: PROVIDER.into(),
            title: "Acme Packs".into(),
            description: None,
            origin: ProviderOrigin::Plugin {
                plugin_id: "acme.packs".into(),
            },
            content_types: vec!["pack".into()],
            filters: vec![],
            sorts: vec![ProviderSort::Relevance],
            paginates: false,
            ranking: Default::default(),
            download_hosts: vec!["127.0.0.1".into()],
            enabled: true,
            unavailable_reason: None,
        }
    }
    async fn search(&self, _: SearchRequest) -> LauncherResult<ProviderPage> {
        unimplemented!()
    }
    async fn project(&self, _: &str) -> LauncherResult<ProjectDetail> {
        unimplemented!()
    }
    async fn versions(&self, _: VersionsRequest) -> LauncherResult<VersionsResponse> {
        unimplemented!()
    }
    async fn resolve(&self, _: ResolveRequest) -> LauncherResult<InstallPlan> {
        Ok(served_plan())
    }
}

/// A catalog with one `provider_pack` entry pinned to `digest`.
fn catalog_with_provider_pack(ctx: &Ctx, digest: &str) {
    let db_path = ctx.paths.registry_db();
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_version (version INTEGER PRIMARY KEY);
         INSERT INTO schema_version VALUES (10);
         CREATE TABLE registry_items (
             id TEXT PRIMARY KEY, name TEXT, content_type TEXT, download_strategy TEXT,
             source_identifier TEXT, sha256 TEXT, upvotes INTEGER, downvotes INTEGER,
             net_score INTEGER, velocity REAL, status TEXT, is_immune INTEGER,
             immunity_reason TEXT, allow_comments INTEGER, icon_url TEXT,
             gallery_urls_json TEXT, date_added TEXT, compatible_versions_json TEXT,
             description TEXT, body_markdown TEXT, page_url TEXT, license_id TEXT,
             source_updated_at TEXT, modrinth_id TEXT, download_sources_json TEXT,
             pack_role TEXT
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO registry_items VALUES (
             'cozy', 'Cozy', 'pack', 'provider_pack', ?1, ?2, 0, 0, 0, 0.0, 'active',
             0, NULL, 1, NULL, NULL, '2026-01-01T00:00:00Z', '[]',
             NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL
         )",
        rusqlite::params![format!("{PROVIDER}:cozy@v1"), digest],
    )
    .unwrap();
}

fn registry() -> ProviderRegistry {
    ProviderRegistry::from_providers(vec![Arc::new(OnePack) as Arc<dyn ContentProvider>])
}

fn refused<T>(result: LauncherResult<T>, why: &str) -> LauncherError {
    match result {
        Ok(_) => panic!("expected a refusal: {why}"),
        Err(error) => error,
    }
}

/// The plan passed every check before the files are fetched (curator digest, source switch,
/// pack paths, hashes) and stopped at the download: tests install no network policy, so the
/// fetch is refused before any I/O. Another test may install one, hence any network-stage code.
fn reached_the_download<T>(outcome: LauncherResult<T>) {
    if let Err(error) = outcome {
        let code = code(&error);
        assert!(
            ["NETWORK", "DOWNLOAD", "HTTP", "FETCH"]
                .iter()
                .any(|stage| code.contains(stage)),
            "stopped before the download: {error:?}"
        );
    }
}

fn code(error: &LauncherError) -> String {
    match error {
        LauncherError::Generic { code, .. } => code.clone(),
        other => format!("{other:?}"),
    }
}

#[tokio::test]
async fn a_changed_provider_pack_is_refused_until_the_player_accepts_it() {
    let (_root, ctx, _dir) = fixture();
    catalog_with_provider_pack(&ctx, &"0".repeat(64));
    let service = PackService::new(ctx.clone());

    let refused = refused(
        service
            .plan_catalog_add(
                "inst",
                &registry(),
                "cozy",
                CatalogSelection::Latest,
                false,
                false,
            )
            .await,
        "the source serves something the curators did not review",
    );
    assert_eq!(code(&refused), "ERR_PROVIDER_PACK_CHANGED", "{refused:?}");

    // Accepted, it is no longer stopped by the curator check: it goes on to fetch the files.
    reached_the_download(
        service
            .plan_catalog_add(
                "inst",
                &registry(),
                "cozy",
                CatalogSelection::Latest,
                true,
                false,
            )
            .await,
    );
}

#[tokio::test]
async fn the_pinned_plan_passes_the_curator_check() {
    let (_root, ctx, _dir) = fixture();
    catalog_with_provider_pack(&ctx, &install::plan_digest(&served_plan()));
    let outcome = PackService::new(ctx.clone())
        .plan_catalog_add(
            "inst",
            &registry(),
            "cozy",
            CatalogSelection::Latest,
            false,
            false,
        )
        .await;
    reached_the_download(outcome);
}

#[tokio::test]
async fn a_provider_pack_follows_the_settings_switch_and_has_no_releases() {
    let (_root, ctx, _dir) = fixture();
    catalog_with_provider_pack(&ctx, &install::plan_digest(&served_plan()));
    let service = PackService::new(ctx.clone());

    let release = refused(
        service
            .plan_catalog_add(
                "inst",
                &registry(),
                "cozy",
                CatalogSelection::Release("1.0.0".into()),
                false,
                false,
            )
            .await,
        "a provider pack is pinned to one version",
    );
    assert!(release.to_string().contains("one version"), "{release}");

    ctx.set_setting(
        "curated_source_provider_pack_enabled",
        &serde_json::json!(false),
    )
    .unwrap();
    let off = refused(
        service
            .plan_catalog_add(
                "inst",
                &registry(),
                "cozy",
                CatalogSelection::Latest,
                false,
                false,
            )
            .await,
        "the source is switched off in Settings",
    );
    assert_eq!(code(&off), "ERR_SOURCE_DISABLED", "{off:?}");
}
