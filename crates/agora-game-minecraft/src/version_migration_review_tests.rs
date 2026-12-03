use super::*;
use crate::loader_manifests::{LoaderCatalog, LoaderEntry, LoaderReleaseChannel};
use crate::migration_report::{NoopSuccessorLookup, SupportInfo};
use agora_core::{
    db as core_db, helpers as core_helpers,
    models::{InstanceRow, CURRENT_MANIFEST_VERSION},
};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Mutex;

const SOURCE_MC: &str = "1.21.1";
const TARGET_MC: &str = "1.21.4";
const SOURCE_LV: &str = "0.18.6";

fn test_ctx() -> (Ctx, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "agora-vm-review-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let ctx = crate::testing_context(root.clone());
    core_db::init_local_state_db(&ctx.paths.local_state_db()).unwrap();
    (ctx, root)
}

fn fabric_jar(id: &str, version: &str) -> Vec<u8> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("fabric.mod.json", options).unwrap();
        write!(
            zip,
            "{{\"schemaVersion\":1,\"id\":\"{id}\",\"version\":\"{version}\",\"depends\":{{}}}}"
        )
        .unwrap();
        zip.finish().unwrap();
    }
    buffer.into_inner()
}

fn sha512_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha512::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn build_info(filename: &str, version_number: &str, bytes: &[u8]) -> TargetBuildInfo {
    TargetBuildInfo {
        version_id: format!("vid-{filename}-{version_number}"),
        version_number: version_number.to_string(),
        filename: filename.to_string(),
        download_url: format!("https://cdn.modrinth.test/data/{filename}"),
        sha1: None,
        sha512: Some(sha512_hex(bytes)),
        size: Some(bytes.len() as u64),
        is_prerelease: false,
    }
}

struct ReviewChecker {
    answers: BTreeMap<String, SupportInfo>,
}

impl ReviewChecker {
    fn new() -> Self {
        Self {
            answers: BTreeMap::new(),
        }
    }

    fn with_build(mut self, project_id: &str, build: TargetBuildInfo) -> Self {
        self.answers.insert(
            project_id.to_string(),
            SupportInfo {
                has_target_build: true,
                last_updated: None,
                target_build: Some(build),
            },
        );
        self
    }
}

#[async_trait]
impl ModrinthChecker for ReviewChecker {
    async fn check_target_support(
        &self,
        project_id: &str,
        _target_version: &str,
        _loader: &str,
        _content_type: &str,
    ) -> Result<SupportInfo, LauncherError> {
        self.answers
            .get(project_id)
            .cloned()
            .ok_or_else(|| LauncherError::Generic {
                code: "ERR_NOT_MOCKED".into(),
                message: format!("no mock for {project_id}"),
            })
    }
}

struct OkProvisioner {
    calls: Mutex<Vec<(String, String, String)>>,
}

impl OkProvisioner {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl LoaderProvisioner for OkProvisioner {
    async fn ensure_loader(
        &self,
        loader: &str,
        minecraft_version: &str,
        loader_version: &str,
    ) -> Result<(), LauncherError> {
        self.calls.lock().unwrap().push((
            loader.to_string(),
            minecraft_version.to_string(),
            loader_version.to_string(),
        ));
        Ok(())
    }
}

struct MapFetcher {
    files: BTreeMap<String, Vec<u8>>,
}

impl MapFetcher {
    fn new() -> Self {
        Self {
            files: BTreeMap::new(),
        }
    }

    fn with(mut self, build: &TargetBuildInfo, bytes: Vec<u8>) -> Self {
        self.files.insert(build.download_url.clone(), bytes);
        self
    }
}

#[async_trait]
impl ArtifactFetcher for MapFetcher {
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, LauncherError> {
        self.files
            .get(url)
            .cloned()
            .ok_or_else(|| LauncherError::Generic {
                code: "ERR_FETCH_UNMOCKED".into(),
                message: format!("no fetch mock for {url}"),
            })
    }
}

struct SeedSpec<'a> {
    filename: &'a str,
    modrinth_id: Option<&'a str>,
    content_type: &'a str,
    version: Option<&'a str>,
    pinned: bool,
    bytes: Vec<u8>,
}

fn seed(ctx: &Ctx, instance_id: &str, loader: &str, loader_version: &str, items: &[SeedSpec<'_>]) {
    let dir = ctx.paths.instance_dir(instance_id).unwrap();
    std::fs::create_dir_all(dir.join("mods")).unwrap();
    let mut manifest = InstanceManifest {
        manifest_version: CURRENT_MANIFEST_VERSION,
        game_data: Default::default(),
        pack_origin: None,
        instance_id: instance_id.into(),
        name: "Review".into(),
        created_from_pack: None,
        minecraft_version: SOURCE_MC.into(),
        loader: loader.into(),
        loader_version: loader_version.into(),
        is_locked: false,
        mods: Vec::new(),
        resourcepacks: Vec::new(),
        shaders: Vec::new(),
        datapacks: Vec::new(),
        worlds: Vec::new(),
        user_preferences: serde_json::json!({}),
    };
    for item in items {
        let subdir = content_subdir(item.content_type);
        std::fs::create_dir_all(dir.join(subdir)).unwrap();
        std::fs::write(dir.join(subdir).join(item.filename), &item.bytes).unwrap();
        let entry = InstalledMod {
            provider: None,
            update_pinned: item.pinned,
            pack_managed: false,
            installed_as_dependency: false,
            filename: item.filename.to_string(),
            registry_id: None,
            modrinth_id: item.modrinth_id.map(str::to_string),
            source: "modrinth_raw".into(),
            source_url: None,
            version: item.version.map(str::to_string),
            sha256: crate::hash::sha256_hex(&item.bytes),
            hash_verified: true,
            installed_at: chrono::Utc::now().to_rfc3339(),
            java_packages: Vec::new(),
            mod_jar_id: None,
            depends_on: Vec::new(),
            optional_deps: Vec::new(),
            incompatible_deps: Vec::new(),
            provided_mod_ids: Vec::new(),
            enabled: true,
            content_type: item.content_type.into(),
            content_item_id: None,
            object_sha256: None,
        };
        content_entries_mut(&mut manifest, item.content_type).push(entry);
    }
    let row = InstanceRow {
        instance_id: instance_id.into(),
        name: "Review".into(),
        minecraft_version: SOURCE_MC.into(),
        loader: manifest.loader.clone(),
        loader_version: manifest.loader_version.clone(),
        is_modpack: false,
        is_locked: false,
        last_launched_at: None,
        jvm_memory_mb: 4096,
        jvm_memory_mode: "auto".into(),
        jvm_gc: "auto".into(),
        jvm_custom_args: String::new(),
        jvm_always_pre_touch: false,
        created_at: chrono::Utc::now().to_rfc3339(),
        java_path: None,
        java_incompatible_override: false,
        icon_path: None,
        launch_mode_override: "auto".into(),
        import_source: None,
        total_play_ms: 0,
    };
    std::fs::write(
        ctx.paths.instance_manifest(instance_id).unwrap(),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let conn = core_db::local_state_connection(&ctx.paths.local_state_db()).unwrap();
    core_db::upsert_instance(&conn, crate::GAME_ID, &row).unwrap();
}

fn read_manifest(ctx: &Ctx, instance_id: &str) -> InstanceManifest {
    core_helpers::read_manifest(&ctx.paths.instance_manifest(instance_id).unwrap()).unwrap()
}

struct CatalogOverrideReset;
impl Drop for CatalogOverrideReset {
    fn drop(&mut self) {
        let _ = LoaderCatalog::replace_active(None);
    }
}

#[tokio::test]
async fn exact_migration_must_not_delete_pinned_player_mod_not_in_swaps() {
    let (ctx, root) = test_ctx();
    let old_a = fabric_jar("moda", "1.0");
    let custom_a = fabric_jar("moda_custom", "1.0-custom");
    seed(
        &ctx,
        "keep-pinned",
        "fabric",
        SOURCE_LV,
        &[
            SeedSpec {
                filename: "moda-1.0.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                version: Some("1.0"),
                pinned: false,
                bytes: old_a,
            },
            SeedSpec {
                filename: "player-custom-moda.jar",
                modrinth_id: Some("proj-a"),
                content_type: "mod",
                version: Some("1.0-custom"),
                pinned: true,
                bytes: custom_a.clone(),
            },
        ],
    );

    let new_a = fabric_jar("moda", "2.0");
    let build_a = build_info("moda-2.0.jar", "2.0", &new_a);
    let checker = ReviewChecker::new().with_build("proj-a", build_a.clone());
    let target = ExactMigrationTarget {
        minecraft: TARGET_MC.into(),
        loader: "fabric".into(),
        loader_version: "0.18.1".into(),
    };
    let plan = plan_exact_migration(&ctx, "keep-pinned", &target, &checker, &NoopSuccessorLookup)
        .await
        .expect("plan should succeed with pinned blocker");
    assert_eq!(plan.swaps.len(), 1);
    assert_eq!(plan.swaps[0].old_filename, "moda-1.0.jar");
    assert!(plan
        .blockers
        .iter()
        .any(|b| b.filename.as_deref() == Some("player-custom-moda.jar")));

    let provisioner = OkProvisioner::new();
    let fetcher = MapFetcher::new().with(&build_a, new_a);
    let outcome = execute_migration(&ctx, &plan, &provisioner, &fetcher, true, true).await;
    assert!(
        matches!(outcome, MigrationOutcome::Migrated { .. }),
        "expected Migrated, got {outcome:?}"
    );

    let manifest = read_manifest(&ctx, "keep-pinned");
    assert!(
        manifest
            .mods
            .iter()
            .any(|m| m.filename == "player-custom-moda.jar"),
        "pinned player mod not in plan.swaps was silently deleted from manifest: {:?}",
        manifest
            .mods
            .iter()
            .map(|m| &m.filename)
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn plan_with_duplicate_filename_across_buckets_must_not_swap_wrong_content_type() {
    let (ctx, root) = test_ctx();
    seed(
        &ctx,
        "dup-name-buckets",
        "fabric",
        SOURCE_LV,
        &[
            SeedSpec {
                filename: "shared.zip",
                modrinth_id: Some("proj-mod"),
                content_type: "mod",
                version: Some("1.0"),
                pinned: true,
                bytes: b"pinned-mod".to_vec(),
            },
            SeedSpec {
                filename: "shared.zip",
                modrinth_id: Some("proj-dp"),
                content_type: "datapack",
                version: Some("1.0"),
                pinned: false,
                bytes: b"old-dp".to_vec(),
            },
        ],
    );
    let new_dp = b"new-dp".to_vec();
    let build_mod = build_info("shared-mod-2.0.jar", "2.0", &fabric_jar("shared", "2.0"));
    let build_dp = build_info("shared-dp-2.0.zip", "2.0", &new_dp);
    let checker = ReviewChecker::new()
        .with_build("proj-mod", build_mod)
        .with_build("proj-dp", build_dp);
    let target = ExactMigrationTarget {
        minecraft: TARGET_MC.into(),
        loader: "fabric".into(),
        loader_version: "0.18.1".into(),
    };

    let plan = plan_exact_migration(
        &ctx,
        "dup-name-buckets",
        &target,
        &checker,
        &NoopSuccessorLookup,
    )
    .await
    .expect("plan should succeed");

    assert!(
        plan.swaps
            .iter()
            .any(|s| s.content_type == "datapack" && s.old_filename == "shared.zip"),
        "unpinned datapack sharing filename with pinned mod must still be planned for swap, got {:?}",
        plan.swaps
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn already_at_target_build_must_not_skip_player_replaced_jar_with_differing_bytes() {
    let (ctx, root) = test_ctx();
    let player_replaced_bytes = fabric_jar("moda", "1.0-tampered-by-player");
    seed(
        &ctx,
        "replaced-jar",
        "fabric",
        SOURCE_LV,
        &[SeedSpec {
            filename: "moda-1.0.jar",
            modrinth_id: Some("proj-a"),
            content_type: "mod",
            version: Some("1.0"),
            pinned: false,
            bytes: player_replaced_bytes,
        }],
    );

    let upstream_bytes = fabric_jar("moda", "1.0");
    let target_build = build_info("moda-1.0.jar", "1.0", &upstream_bytes);
    let checker = ReviewChecker::new().with_build("proj-a", target_build);
    let target = ExactMigrationTarget {
        minecraft: SOURCE_MC.into(),
        loader: "fabric".into(),
        loader_version: "0.19.0".into(),
    };

    let plan = plan_exact_migration(
        &ctx,
        "replaced-jar",
        &target,
        &checker,
        &NoopSuccessorLookup,
    )
    .await
    .expect("plan should succeed");

    assert_eq!(
        plan.swaps.len(),
        1,
        "player-replaced jar with same filename/version but different hash must not be skipped as already at target build"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn plan_is_stale_must_catch_catalog_entry_metadata_change() {
    let _reset = CatalogOverrideReset;
    let mut initial = LoaderCatalog::embedded();
    initial
        .loaders
        .entry("quilt".to_string())
        .or_default()
        .push(LoaderEntry {
            mc_version: TARGET_MC.into(),
            loader_version: "0.26.0-review".into(),
            source_url:
                "https://meta.quiltmc.org/v3/versions/loader/1.21.4/0.26.0-review/profile/json"
                    .into(),
            sha256: String::new(),
            file_name: "quilt-loader-0.26.0-review-1.21.4.json".into(),
            file_type: "profile_json".into(),
            version_json_sha256: Some("11".repeat(32)),
            installer_spec: None,
            provided_versions: BTreeMap::new(),
            release_channel: LoaderReleaseChannel::Stable,
            recommendation_rank: None,
        });
    LoaderCatalog::replace_active(Some(initial.clone())).unwrap();

    let (ctx, root) = test_ctx();
    seed(&ctx, "cat-stale", "quilt", "0.25.0", &[]);
    let checker = ReviewChecker::new();
    let target = ExactMigrationTarget {
        minecraft: TARGET_MC.into(),
        loader: "quilt".into(),
        loader_version: "0.26.0-review".into(),
    };
    let plan = plan_exact_migration(&ctx, "cat-stale", &target, &checker, &NoopSuccessorLookup)
        .await
        .expect("plan should succeed against initial catalog");

    // Mutate the signed catalog entry metadata (same loader_version, different artifact metadata).
    let mut updated = initial;
    for entry in updated.loaders.get_mut("quilt").unwrap() {
        if entry.mc_version == TARGET_MC && entry.loader_version == "0.26.0-review" {
            entry.source_url = "https://meta.quiltmc.org/v3/versions/loader/1.21.4/0.26.0-review-rebuilt/profile/json".into();
            entry.version_json_sha256 = Some("22".repeat(32));
        }
    }
    LoaderCatalog::replace_active(Some(updated)).unwrap();

    let manifest = read_manifest(&ctx, "cat-stale");
    assert!(
        plan_is_stale(&plan, &manifest).is_some(),
        "plan_is_stale must detect catalog artifact metadata change for the target loader tuple"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn plan_is_stale_must_catch_manifest_pin_hash_lock_change_and_tampered_blockers() {
    let (ctx, root) = test_ctx();
    let old_a = fabric_jar("moda", "1.0");
    seed(
        &ctx,
        "manifest-stale",
        "fabric",
        SOURCE_LV,
        &[SeedSpec {
            filename: "moda-1.0.jar",
            modrinth_id: Some("proj-a"),
            content_type: "mod",
            version: Some("1.0"),
            pinned: false,
            bytes: old_a,
        }],
    );
    let new_a = fabric_jar("moda", "2.0");
    let build_a = build_info("moda-2.0.jar", "2.0", &new_a);
    let checker = ReviewChecker::new().with_build("proj-a", build_a);
    let target = ExactMigrationTarget {
        minecraft: TARGET_MC.into(),
        loader: "fabric".into(),
        loader_version: "0.18.1".into(),
    };
    let mut plan = plan_exact_migration(
        &ctx,
        "manifest-stale",
        &target,
        &checker,
        &NoopSuccessorLookup,
    )
    .await
    .unwrap();

    // 1) Mutating manifest entry metadata (pin / sha256 / lock) must be flagged by plan_is_stale.
    let mut mutated_manifest = read_manifest(&ctx, "manifest-stale");
    mutated_manifest.mods[0].update_pinned = true;
    mutated_manifest.mods[0].sha256 = "ff".repeat(32);
    assert!(
        plan_is_stale(&plan, &mutated_manifest).is_some(),
        "plan_is_stale must reject manifest when mod pin/hash changed after planning"
    );

    // 2) Clearing plan.blockers after planning must invalidate fingerprint / be rejected at execution.
    plan.blockers.push(RejectionReason {
        code: "ERR_MIGRATION_PINNED".into(),
        message: "pinned".into(),
        filename: Some("moda-1.0.jar".into()),
    });
    plan.fingerprint = plan_fingerprint(&plan);
    plan.blockers.clear();
    let provisioner = OkProvisioner::new();
    let fetcher = MapFetcher::new();
    let outcome = execute_migration(&ctx, &plan, &provisioner, &fetcher, true, false).await;
    assert!(
        !matches!(outcome, MigrationOutcome::Migrated { .. }),
        "clearing plan.blockers must not bypass accept_blockers: false; got {outcome:?}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn loaders_match_must_not_treat_empty_loader_as_vanilla_or_conflate_forge_neoforge() {
    assert!(!loaders_match("neoforge", "forge"));
    assert!(!loaders_match("forge", "neoforge"));
    // Legacy manifests store "" for vanilla (`models.rs`, `health.rs`, etc.),
    // so manifest-side `loaders_match` keeps "" matching "vanilla".
    assert!(loaders_match("vanilla", ""));
    assert!(loaders_match("", "vanilla"));

    // Exact-target callers must still say "vanilla" explicitly: an empty target loader is refused
    // even when the instance manifest uses legacy "".
    let (ctx, root) = test_ctx();
    seed(&ctx, "legacy-empty-vanilla", "", "", &[]);
    let err = plan_exact_migration(
        &ctx,
        "legacy-empty-vanilla",
        &ExactMigrationTarget {
            minecraft: TARGET_MC.into(),
            loader: String::new(),
            loader_version: String::new(),
        },
        &ReviewChecker::new(),
        &NoopSuccessorLookup,
    )
    .await
    .unwrap_err();
    assert!(
        err.reasons
            .iter()
            .any(|r| r.code == "ERR_MIGRATION_NO_LOADER"),
        "empty exact-target loader must be refused: {err:?}"
    );
    assert!(
        resolve_target_loader_version("", TARGET_MC, Some("")).is_err(),
        "empty exact-target loader must not resolve as vanilla success"
    );

    // Also verify `plan_is_stale` rejects an Exact plan whose target loader is empty.
    let mut plan = plan_exact_migration(
        &ctx,
        "legacy-empty-vanilla",
        &ExactMigrationTarget {
            minecraft: TARGET_MC.into(),
            loader: "vanilla".into(),
            loader_version: String::new(),
        },
        &ReviewChecker::new(),
        &NoopSuccessorLookup,
    )
    .await
    .unwrap();
    plan.target = MigrationTarget::Exact {
        minecraft: TARGET_MC.into(),
        loader: String::new(),
        loader_version: String::new(),
    };
    plan.fingerprint = plan_fingerprint(&plan);
    let manifest = read_manifest(&ctx, "legacy-empty-vanilla");
    assert!(
        plan_is_stale(&plan, &manifest).is_some(),
        "exact plan with empty target loader must be refused as stale"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn exact_migration_with_case_or_whitespace_loader_must_resolve_catalog() {
    let (ctx, root) = test_ctx();
    seed(&ctx, "case-loader", "Fabric", SOURCE_LV, &[]);
    let checker = ReviewChecker::new();
    let target = ExactMigrationTarget {
        minecraft: TARGET_MC.into(),
        loader: "fabric".into(),
        loader_version: "0.18.1".into(),
    };
    let result =
        plan_exact_migration(&ctx, "case-loader", &target, &checker, &NoopSuccessorLookup).await;
    assert!(
        result.is_ok(),
        "loaders_match('Fabric', 'fabric') matched, so catalog lookup must also normalize loader case/whitespace; got {:?}",
        result.err()
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn vanilla_migration_must_not_retain_or_receive_loader_version() {
    let (ctx, root) = test_ctx();
    seed(&ctx, "vanilla-stray-lv", "vanilla", "0.18.6", &[]);
    let checker = ReviewChecker::new();
    let target = ExactMigrationTarget {
        minecraft: TARGET_MC.into(),
        loader: "vanilla".into(),
        loader_version: String::new(),
    };
    let outcome = migrate_instance_exact(
        &ctx,
        "vanilla-stray-lv",
        &target,
        &MigrationServices {
            checker: &checker,
            successors: &NoopSuccessorLookup,
            provisioner: &OkProvisioner::new(),
            fetcher: &MapFetcher::new(),
            skip_health_scan: true,
        },
        false,
    )
    .await;
    let MigrationOutcome::Migrated { loader_version, .. } = outcome else {
        panic!("expected Migrated, got {outcome:?}");
    };
    assert!(loader_version.is_none());
    let manifest = read_manifest(&ctx, "vanilla-stray-lv");
    assert!(
        manifest.loader_version.is_empty(),
        "vanilla instance must not retain stray loader_version '{}'",
        manifest.loader_version
    );

    // Also: a vanilla plan carrying target_loader_version = Some(...) must be caught as stale.
    let mut bad_plan = plan_migration(
        &ctx,
        "vanilla-stray-lv",
        "1.21.5",
        &checker,
        &NoopSuccessorLookup,
    )
    .await
    .unwrap();
    bad_plan.target_loader_version = Some("0.18.1".into());
    bad_plan.fingerprint = plan_fingerprint(&bad_plan);
    let current = read_manifest(&ctx, "vanilla-stray-lv");
    assert!(
        plan_is_stale(&bad_plan, &current).is_some(),
        "vanilla plan with non-empty target_loader_version must be rejected"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn is_exact_noop_and_already_at_target_build_must_not_read_empty_inputs_as_match() {
    let mut manifest = InstanceManifest {
        manifest_version: CURRENT_MANIFEST_VERSION,
        game_data: Default::default(),
        pack_origin: None,
        instance_id: "empty-check".into(),
        name: "Empty".into(),
        created_from_pack: None,
        minecraft_version: SOURCE_MC.into(),
        loader: "fabric".into(),
        loader_version: String::new(),
        is_locked: false,
        mods: Vec::new(),
        resourcepacks: Vec::new(),
        shaders: Vec::new(),
        datapacks: Vec::new(),
        worlds: Vec::new(),
        user_preferences: serde_json::json!({}),
    };
    assert!(
        !is_exact_noop(&manifest, SOURCE_MC, ""),
        "non-vanilla instance with empty loader_version must not be considered a noop"
    );

    manifest.minecraft_version = String::new();
    manifest.loader = "vanilla".into();
    assert!(
        !is_exact_noop(&manifest, "", ""),
        "empty minecraft_version must not match empty target_mc as noop"
    );

    let mut old = crate::migration_report::test_mod("a.jar", Some("p"), None, "modrinth");
    old.version = Some(String::new());
    let mut target = build_info("a.jar", "", b"bytes");
    target.version_number = String::new();
    assert!(
        !is_already_at_target_build("", "", &old, &target),
        "empty source/target MC and empty version strings must not count as already at target build"
    );
}
