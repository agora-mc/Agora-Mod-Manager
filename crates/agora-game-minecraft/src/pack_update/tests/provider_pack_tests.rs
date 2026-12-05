use super::service_tests::{fixture, fixture_with_base, read_state};
use super::*;
use crate::hash::{md5_hex, sha1_hex, sha512_hex};
use crate::import::{TechnicSolderMod, TechnicSolderPack};
use crate::pack_service::{PackService, ProviderRelease};
use crate::providers::install::{
    ContentProvider, ProviderDescriptor, ProviderOrigin, ProviderPage, ProviderRegistry,
    ResolveRequest,
};
use crate::providers::technic::plan_from_solder;
use agora_plugin_api::provider::{
    FileHashes, InstallPlan, PackArchivePlan, PlannedDownload, ProjectDetail, ProviderSort,
    SearchRequest, VersionsRequest, VersionsResponse,
};
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct FakeFetcher(BTreeMap<String, Vec<u8>>);

impl PackFileFetcher for FakeFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
        self.0
            .get(url)
            .cloned()
            .ok_or_else(|| format!("unexpected fetch URL: {url}"))
    }
}

struct FakeArchiveProvider {
    id: &'static str,
    title: &'static str,
    hosts: Vec<String>,
    plan: Mutex<InstallPlan>,
}

impl FakeArchiveProvider {
    fn modrinth(plan: InstallPlan) -> Arc<Self> {
        Arc::new(Self {
            id: "modrinth",
            title: "Modrinth",
            hosts: vec!["cdn.modrinth.com".into()],
            plan: Mutex::new(plan),
        })
    }

    fn technic(plan: InstallPlan) -> Arc<Self> {
        Arc::new(Self {
            id: "technic",
            title: "Technic",
            hosts: Vec::new(),
            plan: Mutex::new(plan),
        })
    }

    fn set_plan(&self, plan: InstallPlan) {
        *self.plan.lock().unwrap() = plan;
    }
}

#[async_trait]
impl ContentProvider for FakeArchiveProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: self.id.into(),
            title: self.title.into(),
            description: None,
            origin: ProviderOrigin::Official,
            content_types: vec!["pack".into()],
            filters: vec![],
            sorts: vec![ProviderSort::Relevance],
            paginates: false,
            ranking: Default::default(),
            download_hosts: self.hosts.clone(),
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
        Ok(self.plan.lock().unwrap().clone())
    }
}

fn mrpack_bytes(
    name: &str,
    files: Vec<(&str, &str, &str, &str)>,
    overrides: Vec<(&str, &[u8])>,
) -> Vec<u8> {
    let temp = TempDir::new().unwrap();
    fs::read(build_mrpack(temp.path(), name, files, overrides)).unwrap()
}

fn archive_plan(version_id: &str, version_number: &str, url: &str, bytes: &[u8]) -> InstallPlan {
    InstallPlan::PackArchive(PackArchivePlan {
        name: Some(format!("Pack {version_number}")),
        version_id: version_id.into(),
        version_number: Some(version_number.into()),
        format: "mrpack".into(),
        archive: PlannedDownload {
            url: url.into(),
            filename: format!("pack-{version_number}.mrpack"),
            size: Some(bytes.len() as u64),
            hashes: FileHashes {
                sha512: Some(sha512_hex(bytes)),
                sha1: Some(sha1_hex(bytes)),
                ..Default::default()
            },
        },
    })
}

fn registry_with(provider: Arc<dyn ContentProvider>) -> ProviderRegistry {
    ProviderRegistry::from_providers(vec![provider])
}

#[tokio::test]
async fn adding_modrinth_modpack_by_provider_plans_and_applies_with_provider_source() {
    let (_root, ctx, dir) = fixture_with_base();
    let jar_bytes = b"sodium jar v1";
    let jar_url = "https://cdn.modrinth.com/data/AANobbMI/versions/v1/sodium.jar";
    let pack_url = "https://cdn.modrinth.com/data/8Z8Pq6jV/versions/39RuHh5P/pack.mrpack";
    let mrpack = mrpack_bytes(
        "Fabulously Optimized",
        vec![(
            "mods/sodium.jar",
            &sha1_hex(jar_bytes),
            &sha512_hex(jar_bytes),
            r#"["https://cdn.modrinth.com/data/AANobbMI/versions/v1/sodium.jar"]"#,
        )],
        vec![("overrides/config/pack.toml", b"fo = 1")],
    );
    let fetcher = Arc::new(FakeFetcher(BTreeMap::from([
        (pack_url.into(), mrpack),
        (jar_url.into(), jar_bytes.to_vec()),
    ])));
    let provider = FakeArchiveProvider::modrinth(archive_plan(
        "39RuHh5P",
        "6.0.0",
        pack_url,
        fetcher.0.get(pack_url).unwrap(),
    ));
    let service = PackService::new(ctx).with_file_fetcher(fetcher);
    let review = service
        .plan_provider_add(
            "inst",
            &registry_with(provider),
            ProviderRelease {
                provider: "modrinth".into(),
                project: "8Z8Pq6jV".into(),
                version: Some("39RuHh5P".into()),
                allow_unverified: false,
            },
        )
        .await
        .expect("provider add plans");

    assert!(review.preview().applicable);
    let packs = review.incoming_packs();
    assert_eq!(packs[0].name, "Fabulously Optimized");
    assert_eq!(packs[0].version.as_deref(), Some("6.0.0"));
    service.apply(&review).expect("apply succeeds");

    assert_eq!(fs::read(dir.join("mods/sodium.jar")).unwrap(), jar_bytes);
    assert_eq!(fs::read(dir.join("config/pack.toml")).unwrap(), b"fo = 1");

    let state = read_state(&dir);
    assert_eq!(state.members.len(), 2);
    let added = &state.members[1];
    assert_eq!(added.role, pack_state::PackRole::Merged);
    assert_eq!(added.source.provider, "modrinth");
    assert_eq!(added.source.project.as_deref(), Some("8Z8Pq6jV"));
    assert_eq!(added.source.display_name, "Fabulously Optimized");
    assert_eq!(added.revision.version_id.as_deref(), Some("39RuHh5P"));
    assert_eq!(added.revision.version_number.as_deref(), Some("6.0.0"));
}

#[tokio::test]
async fn hash_mismatch_on_downloaded_provider_archive_is_refused_before_writing() {
    let (_root, ctx, dir) = fixture();
    let staging_root = ctx.paths.staging_root();
    let manifest_before = fs::read(dir.join("instance_manifest.json")).unwrap();
    let pack_url = "https://cdn.modrinth.com/data/8Z8Pq6jV/versions/39RuHh5P/pack.mrpack";
    let mrpack = mrpack_bytes(
        "Fabulously Optimized",
        vec![],
        vec![("overrides/config/pack.toml", b"bad = 1")],
    );
    let fetcher = Arc::new(FakeFetcher(BTreeMap::from([(
        pack_url.into(),
        mrpack.clone(),
    )])));
    let mut plan = archive_plan("39RuHh5P", "1.0.0", pack_url, &mrpack);
    if let InstallPlan::PackArchive(ref mut archive) = plan {
        archive.archive.hashes.sha512 = Some("0".repeat(128));
    }
    let provider = FakeArchiveProvider::modrinth(plan);
    let service = PackService::new(ctx).with_file_fetcher(fetcher);
    let error = service
        .plan_provider_add(
            "inst",
            &registry_with(provider),
            ProviderRelease {
                provider: "modrinth".into(),
                project: "8Z8Pq6jV".into(),
                version: None,
                allow_unverified: true,
            },
        )
        .await
        .err()
        .expect("hash mismatch must refuse");
    assert_eq!(error.code(), "ERR_HASH_MISMATCH", "{error:?}");
    assert!(!staging_root.exists() || fs::read_dir(staging_root).unwrap().next().is_none());
    assert_eq!(
        fs::read(dir.join("instance_manifest.json")).unwrap(),
        manifest_before
    );
    assert!(!dir.join("config/pack.toml").exists());
    assert!(read_state(&dir).members.is_empty());
}

#[test]
fn fresh_archive_import_keeps_community_provider_identity() {
    let (root, ctx, _) = fixture();
    let url = "https://files.example.org/releases/pack.mrpack";
    let bytes = mrpack_bytes(
        "Forest Pack",
        vec![],
        vec![("overrides/config/pack.toml", b"forest")],
    );
    let mut plan = archive_plan("release-7", "1.0.0", url, &bytes);
    if let InstallPlan::PackArchive(ref mut archive) = plan {
        archive.archive.hashes.sha512 = None;
    }
    let provider = FakeArchiveProvider {
        id: "community/forest",
        title: "Community Packs",
        hosts: vec!["cdn.example.org".into()],
        plan: Mutex::new(plan.clone()),
    };
    let pack = crate::providers::install::authorize_pack_import(
        &ctx,
        &registry_with(Arc::new(provider)),
        "community/forest",
        "forest",
        plan,
        true,
    )
    .unwrap();
    let fetcher = FakeFetcher(BTreeMap::from([(url.into(), bytes)]));
    let instances = root.path().join("fresh");
    let result = crate::import::import_provider_pack_using(
        &pack,
        &instances,
        None,
        None,
        |download, pack| fetcher.fetch_provider_pack_file(download, pack),
    )
    .unwrap();
    let dir = instances.join(result.instance_id);
    assert_eq!(fs::read(dir.join("config/pack.toml")).unwrap(), b"forest");
    let state = read_state(&dir);
    let base = state.base().unwrap();
    assert_eq!(base.source.provider, "community/forest");
    assert_eq!(base.source.project.as_deref(), Some("forest"));
    assert_eq!(base.revision.version_id.as_deref(), Some("release-7"));
    assert_eq!(result.warnings.len(), 2);
    assert!(result
        .warnings
        .iter()
        .any(|warning| warning.contains("not an HTTPS host this provider declared")));
    assert!(result
        .warnings
        .iter()
        .any(|warning| warning.contains("only an MD5 or SHA-1 digest")));
}

#[tokio::test]
async fn out_of_scope_provider_archive_requires_explicit_acceptance_before_fetch() {
    struct CountingFetcher {
        requests: AtomicUsize,
        archive: Vec<u8>,
    }

    impl PackFileFetcher for CountingFetcher {
        fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
            self.requests.fetch_add(1, Ordering::Relaxed);
            Ok(self.archive.clone())
        }
    }

    let (_root, ctx, _) = fixture();
    let url = "https://files.example.org/pack.mrpack";
    let archive = mrpack_bytes(
        "Community Pack",
        vec![],
        vec![("overrides/config/pack.toml", b"pack = 1")],
    );
    let provider = Arc::new(FakeArchiveProvider {
        id: "community/forest",
        title: "Community Packs",
        hosts: vec!["cdn.example.org".into()],
        plan: Mutex::new(archive_plan("v1", "1.0.0", url, &archive)),
    });
    let registry = registry_with(provider);
    let fetcher = Arc::new(CountingFetcher {
        requests: AtomicUsize::new(0),
        archive,
    });
    let service = PackService::new(ctx).with_file_fetcher(fetcher.clone());
    let mut release = ProviderRelease {
        provider: "community/forest".into(),
        project: "forest".into(),
        version: None,
        allow_unverified: false,
    };
    let refused = service
        .plan_provider_add("inst", &registry, release.clone())
        .await;
    assert_eq!(fetcher.requests.load(Ordering::Relaxed), 0);
    let error = refused.err().expect("archive fetch must be refused");
    assert_eq!(error.code(), "ERR_PROVIDER_ARCHIVE_HOST_UNDECLARED");
    let message = error.to_string();
    assert!(message.contains("files.example.org"));
    assert!(message.contains("Community Packs"));

    release.allow_unverified = true;
    let review = service
        .plan_provider_add("inst", &registry, release)
        .await
        .expect("explicit acceptance allows the archive fetch");
    assert_eq!(fetcher.requests.load(Ordering::Relaxed), 1);
    assert!(review
        .warnings()
        .iter()
        .any(|w| w.contains("files.example.org")));
}

#[tokio::test]
async fn same_version_provider_archive_changed_hash_warns_in_review() {
    let (_root, ctx, _) = fixture();
    let old_url = "https://cdn.modrinth.com/old.mrpack";
    let new_url = "https://cdn.modrinth.com/new.mrpack";
    let old = mrpack_bytes(
        "Pack",
        vec![],
        vec![("overrides/config/pack.toml", b"v = 1")],
    );
    let new = mrpack_bytes(
        "Pack",
        vec![],
        vec![("overrides/config/pack.toml", b"v = 2")],
    );
    let provider = FakeArchiveProvider::modrinth(archive_plan("v1", "1.0.0", old_url, &old));
    let changed = archive_plan("v1", "1.0.0", new_url, &new);
    let registry = registry_with(provider.clone());
    let service = PackService::new(ctx).with_file_fetcher(Arc::new(FakeFetcher(BTreeMap::from([
        (old_url.into(), old),
        (new_url.into(), new),
    ]))));
    let added = service
        .plan_provider_add(
            "inst",
            &registry,
            ProviderRelease {
                provider: "modrinth".into(),
                project: "pack".into(),
                version: None,
                allow_unverified: false,
            },
        )
        .await
        .unwrap();
    service.apply(&added).unwrap();
    provider.set_plan(changed);
    let updated = service
        .plan_source_update("inst", &registry, &[], false, None)
        .await
        .unwrap();
    assert!(!updated.preview().already_installed);
    assert!(updated
        .warnings()
        .iter()
        .any(|w| w.contains("changed this release without a new version")));
}

#[tokio::test]
async fn unverified_provider_archive_requires_allow_unverified_override() {
    let (_root, ctx, dir) = fixture();
    let pack_url = "https://cdn.modrinth.com/data/8Z8Pq6jV/versions/39RuHh5P/pack.mrpack";
    let mrpack = mrpack_bytes(
        "Unverified Pack",
        vec![],
        vec![("overrides/config/pack.toml", b"u = 1")],
    );
    let fetcher = Arc::new(FakeFetcher(BTreeMap::from([(
        pack_url.into(),
        mrpack.clone(),
    )])));
    let mut plan = archive_plan("39RuHh5P", "1.0.0", pack_url, &mrpack);
    if let InstallPlan::PackArchive(ref mut archive) = plan {
        archive.archive.hashes = FileHashes::default();
    }
    let provider = FakeArchiveProvider::modrinth(plan);
    let service = PackService::new(ctx).with_file_fetcher(fetcher);
    let registry = registry_with(provider);

    let refused = service
        .plan_provider_add(
            "inst",
            &registry,
            ProviderRelease {
                provider: "modrinth".into(),
                project: "8Z8Pq6jV".into(),
                version: None,
                allow_unverified: false,
            },
        )
        .await
        .err()
        .expect("unverified archive must refuse by default");
    assert_eq!(refused.code(), "ERR_LOW_SECURITY_DISABLED", "{refused:?}");

    let reviewed = service
        .plan_provider_add(
            "inst",
            &registry,
            ProviderRelease {
                provider: "modrinth".into(),
                project: "8Z8Pq6jV".into(),
                version: None,
                allow_unverified: true,
            },
        )
        .await
        .expect("allow_unverified permits");
    assert!(
        reviewed
            .warnings()
            .iter()
            .any(|w| w.contains("no published hash")),
        "{:?}",
        reviewed.warnings()
    );
    service.apply(&reviewed).unwrap();
    assert_eq!(fs::read(dir.join("config/pack.toml")).unwrap(), b"u = 1");
}

#[tokio::test]
async fn updating_modrinth_member_fetches_newer_release_and_same_release_says_already_installed() {
    let (_root, ctx, dir) = fixture();
    let jar_v1 = b"sodium jar v1";
    let jar_v2 = b"sodium jar v2";
    let jar_v1_url = "https://cdn.modrinth.com/data/AANobbMI/versions/v1/sodium.jar";
    let jar_v2_url = "https://cdn.modrinth.com/data/AANobbMI/versions/v2/sodium.jar";
    let pack_v1_url = "https://cdn.modrinth.com/data/8Z8Pq6jV/versions/v1/pack.mrpack";
    let pack_v2_url = "https://cdn.modrinth.com/data/8Z8Pq6jV/versions/v2/pack.mrpack";

    let mrpack_v1 = mrpack_bytes(
        "Fabulously Optimized",
        vec![(
            "mods/sodium.jar",
            &sha1_hex(jar_v1),
            &sha512_hex(jar_v1),
            r#"["https://cdn.modrinth.com/data/AANobbMI/versions/v1/sodium.jar"]"#,
        )],
        vec![("overrides/config/pack.toml", b"v = 1")],
    );
    let mrpack_v2 = mrpack_bytes(
        "Fabulously Optimized",
        vec![(
            "mods/sodium.jar",
            &sha1_hex(jar_v2),
            &sha512_hex(jar_v2),
            r#"["https://cdn.modrinth.com/data/AANobbMI/versions/v2/sodium.jar"]"#,
        )],
        vec![("overrides/config/pack.toml", b"v = 2")],
    );

    let fetcher = Arc::new(FakeFetcher(BTreeMap::from([
        (pack_v1_url.into(), mrpack_v1.clone()),
        (pack_v2_url.into(), mrpack_v2.clone()),
        (jar_v1_url.into(), jar_v1.to_vec()),
        (jar_v2_url.into(), jar_v2.to_vec()),
    ])));
    let provider =
        FakeArchiveProvider::modrinth(archive_plan("v1", "1.0.0", pack_v1_url, &mrpack_v1));
    let registry = registry_with(provider.clone());
    let service = PackService::new(ctx).with_file_fetcher(fetcher);

    let add_review = service
        .plan_provider_add(
            "inst",
            &registry,
            ProviderRelease {
                provider: "modrinth".into(),
                project: "8Z8Pq6jV".into(),
                version: None,
                allow_unverified: false,
            },
        )
        .await
        .expect("initial add");
    service.apply(&add_review).unwrap();
    let member_id = read_state(&dir).members[0].member_id.clone();

    let same_review = service
        .plan_source_update(
            "inst",
            &registry,
            std::slice::from_ref(&member_id),
            false,
            None,
        )
        .await
        .expect("same-release update check");
    assert!(
        same_review.preview().already_installed,
        "updating to the already-installed release must report already_installed"
    );
    service.apply(&same_review).unwrap();

    provider.set_plan(archive_plan("v2", "2.0.0", pack_v2_url, &mrpack_v2));
    let update_review = service
        .plan_source_update(
            "inst",
            &registry,
            std::slice::from_ref(&member_id),
            false,
            None,
        )
        .await
        .expect("newer-release update");
    assert!(!update_review.preview().already_installed);
    service.apply(&update_review).unwrap();

    assert_eq!(fs::read(dir.join("mods/sodium.jar")).unwrap(), jar_v2);
    assert_eq!(fs::read(dir.join("config/pack.toml")).unwrap(), b"v = 2");
    let updated = &read_state(&dir).members[0];
    assert_eq!(updated.member_id, member_id);
    assert_eq!(updated.source.provider, "modrinth");
    assert_eq!(updated.source.project.as_deref(), Some("8Z8Pq6jV"));
    assert_eq!(updated.revision.version_id.as_deref(), Some("v2"));
    assert_eq!(updated.revision.version_number.as_deref(), Some("2.0.0"));
}

#[tokio::test]
async fn real_network_fetcher_refuses_without_network_gate_and_does_no_io() {
    let (_root, ctx, _dir) = fixture();
    let pack_url = "https://cdn.modrinth.com/data/8Z8Pq6jV/versions/v1/pack.mrpack";
    let mrpack = mrpack_bytes(
        "Offline Pack",
        vec![],
        vec![("overrides/config/a.toml", b"a")],
    );
    let provider = FakeArchiveProvider::modrinth(archive_plan("v1", "1.0.0", pack_url, &mrpack));
    let service = PackService::new(ctx);
    let err = service
        .plan_provider_add(
            "inst",
            &registry_with(provider),
            ProviderRelease {
                provider: "modrinth".into(),
                project: "8Z8Pq6jV".into(),
                version: None,
                allow_unverified: false,
            },
        )
        .await
        .err()
        .expect("real network fetch must refuse when no network gate is installed");
    assert_eq!(err.code(), "ERR_NETWORK_GATE_MISSING", "{err:?}");
}

#[tokio::test]
async fn technic_solder_pack_via_add_provider_works_with_fake() {
    let (_root, ctx, dir) = fixture();
    let mod_bytes = b"buildcraft zip bytes";
    let mod_url = "http://mirror.example.net/mods/buildcraft-7.99.zip";
    let md5 = md5_hex(mod_bytes);
    let solder_plan = plan_from_solder(&TechnicSolderPack {
        display_name: "Tekkit".into(),
        minecraft_version: "1.21".into(),
        loader: "fabric".into(),
        loader_version: "0.15.0".into(),
        mods: vec![TechnicSolderMod {
            name: "buildcraft".into(),
            url: mod_url.into(),
            md5: Some(md5),
        }],
        slug: "tekkit".into(),
        solder_url: "http://solder.example.net".into(),
        build: "1.2.3".into(),
    })
    .unwrap();

    let fetcher = Arc::new(FakeFetcher(BTreeMap::from([(
        mod_url.into(),
        mod_bytes.to_vec(),
    )])));
    let provider = FakeArchiveProvider::technic(solder_plan);
    let registry = registry_with(provider);
    let service = PackService::new(ctx.clone()).with_file_fetcher(fetcher);

    let review = service
        .plan_provider_add(
            "inst",
            &registry,
            ProviderRelease {
                provider: "technic".into(),
                project: "tekkit".into(),
                version: None,
                allow_unverified: false,
            },
        )
        .await
        .expect("technic solder add plans");
    service.apply(&review).unwrap();
    assert_eq!(
        fs::read(dir.join("mods/buildcraft-7.99.zip")).unwrap(),
        mod_bytes
    );
    let member = &read_state(&dir).members[0];
    assert_eq!(member.source.provider, "technic");
    assert_eq!(member.source.project.as_deref(), Some("tekkit"));
    assert_eq!(member.source.display_name, "Tekkit");
    assert_eq!(member.revision.version_id.as_deref(), Some("1.2.3"));

    // With the real NetworkFetcher and no network gate, it also stops at ERR_NETWORK_GATE_MISSING.
    let gated = PackService::new(ctx)
        .plan_provider_add(
            "inst",
            &registry,
            ProviderRelease {
                provider: "technic".into(),
                project: "tekkit".into(),
                version: None,
                allow_unverified: false,
            },
        )
        .await
        .err()
        .expect("real network fetch must refuse when no network gate is installed");
    assert_eq!(gated.code(), "ERR_NETWORK_GATE_MISSING", "{gated:?}");
}
