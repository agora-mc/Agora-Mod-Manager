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

/// The fixture above, with a context that trusts one key and a cached catalog signed by it. The
/// catalog carries the `provider_pack` entry pinned to the plan the source serves now, built
/// thirty days ago, and expiring `expires_in_days` from now (negative: already expired).
fn signed_catalog_fixture(expires_in_days: i64) -> (TempDir, Ctx, PathBuf) {
    let (root, seeded, dir) = fixture();
    drop(seeded);
    let key = ed25519_dalek::SigningKey::from_bytes(&[97; 32]);
    let ctx = crate::testing_context(root.path().to_path_buf()).with_registry_trust(
        agora_core::registry_bundle::RegistryTrust::with_key(hex::encode(
            key.verifying_key().to_bytes(),
        )),
    );
    catalog_with_provider_pack(&ctx, &install::plan_digest(&served_plan()));
    write_signed_bundle(&ctx, &key, expires_in_days);
    (root, ctx, dir)
}

/// Sign the catalog the fixture wrote and leave the bundle where the app looks for it, so the open
/// path sees a signed catalog with a signed expiry rather than an unsigned test fixture.
fn write_signed_bundle(ctx: &Ctx, key: &ed25519_dalek::SigningKey, expires_in_days: i64) {
    use agora_core::registry_bundle::{self, CatalogHeader};
    use ed25519_dalek::Signer;
    use sha2::{Digest, Sha256};

    let payload = fs::read(ctx.paths.registry_db()).unwrap();
    let now = chrono::Utc::now();
    let stamp = |days: i64| (now + chrono::Duration::days(days)).to_rfc3339();
    let header = CatalogHeader {
        format: registry_bundle::BUNDLE_FORMAT,
        key_id: registry_bundle::key_id_for_public_key(&hex::encode(
            key.verifying_key().to_bytes(),
        )),
        schema_version: 10,
        tag: "registry-fixture".into(),
        built_at: stamp(-30),
        issued_at: stamp(-30),
        expires_at: stamp(expires_in_days),
        db_len: payload.len() as u64,
        db_sha256: hex::encode(Sha256::digest(&payload)),
        certificates: Vec::new(),
        revocations: Vec::new(),
    };
    let header_bytes = registry_bundle::header_bytes(&header);
    let signature = key
        .sign(&registry_bundle::header_signing_bytes(&header_bytes))
        .to_bytes();
    let bundle = registry_bundle::encode_bundle(&header_bytes, &signature, &payload);
    let path = agora_core::paths::registry_bundle_path(ctx.paths.root()).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bundle).unwrap();
}

/// Creating an instance from a `provider_pack` entry downloads what the catalog names, so the
/// catalog must still be inside its signed expiry. A cached catalog that expired is readable —
/// browsing still works — but it cannot authorize an install.
#[tokio::test]
async fn an_expired_catalog_cannot_authorize_creating_an_instance_from_a_provider_pack() {
    let (_root, ctx, _dir) = signed_catalog_fixture(-1);

    let error = refused(
        install::install_catalog_pack(&ctx, &registry(), "cozy", false, None, false).await,
        "the catalog expired",
    );
    assert_eq!(code(&error), "ERR_REGISTRY_STALE", "{error:?}");
    assert!(error.to_string().contains("expired"), "{error}");
}

/// Merging a `provider_pack` entry into an instance (`pack add --catalog`) downloads the same
/// software, so it takes the same expiry check.
#[tokio::test]
async fn an_expired_catalog_cannot_authorize_merging_a_provider_pack() {
    let (_root, ctx, _dir) = signed_catalog_fixture(-1);

    let error = refused(
        PackService::new(ctx.clone())
            .plan_catalog_add(
                "inst",
                &registry(),
                "cozy",
                CatalogSelection::Latest,
                false,
                false,
            )
            .await,
        "the catalog expired",
    );
    assert_eq!(code(&error), "ERR_REGISTRY_STALE", "{error:?}");
}

/// The negative control for both: the same catalog, one day from now, still authorizes the install
/// and the install goes on to fetch the files.
#[tokio::test]
async fn a_catalog_inside_its_expiry_still_authorizes_a_provider_pack_install() {
    let (_root, ctx, _dir) = signed_catalog_fixture(1);

    reached_the_download(
        install::install_catalog_pack(&ctx, &registry(), "cozy", false, None, false).await,
    );
}
